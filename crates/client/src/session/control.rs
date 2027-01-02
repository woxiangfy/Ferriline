//! 控制面：心跳与配置下发（Ready 阶段）。

use tokio::io::AsyncWrite;

use frl_proto::msg::{Command, CommandAccepted, CommandResult, fail_reason};

use super::command::{
    BuiltinKind, CancelOnDrop, CommandContext, Prepared, evaluate, failed_builtin, ok_result,
    reboot_request, restart_process, run_spawn_blocking,
};
use super::*;

/// 健康状态变化的去抖窗口：同一波变化合并成一次上报
const STATS_DEBOUNCE: Duration = Duration::from_millis(200);
/// 状态补发的最小间隔（周期上报之外的额外上报上限）
const STATS_MIN_GAP: Duration = Duration::from_secs(5);

/// Ready 阶段：定期心跳 + 处理配置下发 + 健康变化即时补发统计
///
/// 这里的「断开」都归为 `Outcome::Disconnected`（而不是错误）：调用方据此区分
/// 「会话曾建立」与「建连/握手失败」，前者不应累加失败次数、也不该切换端点。
pub(super) async fn ready_loop(
    ctrl: &mut frl_transport::BoxStream,
    heartbeat_secs: u64,
    table: TunnelTable,
    connected_at: Instant,
    mut health_rx: mpsc::Receiver<()>,
    command_ctx: CommandContext,
) -> Result<Outcome> {
    let dead_after = Duration::from_secs(DEAD_AFTER_SECS);
    let mut last_rx = Instant::now();
    let mut ticker = tokio::time::interval(Duration::from_secs(heartbeat_secs.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 首次 tick 会立刻触发，跳过一次避免刚握手就发空快照
    let mut stats_ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + STATS_INTERVAL, STATS_INTERVAL);
    stats_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (mut reader, mut writer) = tokio::io::split(ctrl);
    // 健康变化要「立即」让服务端看到（否则快速拒绝会白白多拒 30s），但大批隧道
    // 同时抖动时不能变成刷帧：200ms 内合并、两次补发至少间隔 5s。
    let mut last_stats_at = tokio::time::Instant::now();
    let mut health_due: Option<tokio::time::Instant> = None;
    let mut health_open = true;
    // 命令执行：最多一条在途（busy）；结果由独立任务回传，本循环只负责写帧
    let session_cancel = CancellationToken::new();
    let _cancel_on_exit = CancelOnDrop(session_cancel.clone());
    let (result_tx, mut result_rx) = mpsc::unbounded_channel::<CommandResult>();
    let mut busy = false;

    loop {
        let due = health_due;
        tokio::select! {
            _ = ticker.tick() => {
                let ping = Ping { ts: now_ms() };
                if let Err(err) = frameio::write_msg(&mut writer, MsgType::Ping, &ping).await {
                    tracing::warn!(error = %err, "发送心跳失败，连接已断开");
                    return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                }
                if last_rx.elapsed() > dead_after {
                    tracing::warn!(secs = DEAD_AFTER_SECS, "长时间未收到服务端消息，判定连接失效");
                    return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                }
            }
            _ = stats_ticker.tick() => {
                last_stats_at = tokio::time::Instant::now();
                if let Err(err) = report_stats(&mut writer, &table).await {
                    tracing::debug!(error = %err, "上报统计失败");
                    return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                }
            }
            _ = wait_until(due) => {
                health_due = None;
                last_stats_at = tokio::time::Instant::now();
                if let Err(err) = report_stats(&mut writer, &table).await {
                    tracing::debug!(error = %err, "上报统计失败");
                    return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                }
            }
            maybe = health_rx.recv(), if health_open => {
                if maybe.is_none() {
                    // 数据面已退出：不再有健康变化，靠周期上报即可
                    health_open = false;
                    continue;
                }
                let due = (tokio::time::Instant::now() + STATS_DEBOUNCE)
                    .max(last_stats_at + STATS_MIN_GAP);
                health_due = Some(health_due.map_or(due, |current| current.min(due)));
            }
            maybe = result_rx.recv(), if busy => {
                if let Some(result) = maybe {
                    busy = false;
                    tracing::debug!(
                        command_id = result.id,
                        status = result.status.as_str(),
                        "命令执行结束，回传终态"
                    );
                    frameio::write_msg(&mut writer, MsgType::CommandResult, &result).await?;
                }
            }
            frame = frameio::read_frame_auto(&mut reader) => {
                last_rx = Instant::now();
                let (msg_type, _flags, payload) = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::info!(error = %err, "控制流已断开");
                        return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                    }
                };
                match MsgType::from_u8(msg_type) {
                    Some(MsgType::Ping) => {
                        let ping: Ping = frameio::parse_msg(&payload)?;
                        frameio::write_msg(&mut writer, MsgType::Pong, &Pong { ts: ping.ts }).await?;
                    }
                    Some(MsgType::Pong) => {}
                    Some(MsgType::ConfigSync) => {
                        let sync: ConfigSync = frameio::parse_msg(&payload)?;
                        table.replace(&sync.tunnels).await;
                        table.set_policy(&sync.policy).await;
                        if !sync.policy.target_allowlist.is_empty() {
                            tracing::info!(
                                allowlist = ?sync.policy.target_allowlist,
                                "目标白名单已生效（越权目标会在建流时被拒绝）"
                            );
                        }
                        let ack = ConfigAck {
                            revision: sync.revision,
                            applied: sync.tunnels.len(),
                            failed: Vec::new(),
                        };
                        tracing::info!(
                            revision = sync.revision,
                            tunnels = sync.tunnels.len(),
                            "配置快照已应用"
                        );
                        frameio::write_msg(&mut writer, MsgType::ConfigAck, &ack).await?;
                    }
                    Some(MsgType::GoAway) => {
                        let go_away: frl_proto::msg::GoAway = frameio::parse_msg(&payload)?;
                        tracing::warn!(reason = %go_away.reason, "服务端要求断开");
                        return Ok(Outcome::RetryLater {
                            after: Duration::from_millis(go_away.retry_after_ms),
                            reason: go_away.reason,
                        });
                    }
                    Some(MsgType::Error) => {
                        let err: ErrorMsg = frameio::parse_msg(&payload)?;
                        tracing::warn!(code = ?err.code, "服务端返回错误: {}", err.message);
                    }
                    Some(MsgType::Command) => {
                        let command: Command = frameio::parse_msg(&payload)?;
                        match evaluate(&command_ctx, &command, busy) {
                            Prepared::Reject(reason) => {
                                let result = CommandResult::rejected(command.id, reason);
                                tracing::info!(
                                    command_id = command.id,
                                    reason,
                                    "命令被拒绝"
                                );
                                frameio::write_msg(&mut writer, MsgType::CommandResult, &result)
                                    .await?;
                            }
                            Prepared::Builtin(kind) => {
                                frameio::write_msg(
                                    &mut writer,
                                    MsgType::CommandAccepted,
                                    &CommandAccepted { id: command.id },
                                )
                                .await?;
                                let started = Instant::now();
                                match kind {
                                    BuiltinKind::Restart => {
                                        let result =
                                            ok_result(command.id, started.elapsed().as_millis() as u64);
                                        frameio::write_msg(
                                            &mut writer,
                                            MsgType::CommandResult,
                                            &result,
                                        )
                                        .await?;
                                        // 等写侧确认写出（有界）后再重启
                                        tokio::time::sleep(Duration::from_millis(100)).await;
                                        tracing::info!(command_id = command.id, "收到 @restart，重启客户端");
                                        if let Err(err) = restart_process() {
                                            tracing::warn!(error = %err, "重启失败，改为断开重连");
                                            return Ok(Outcome::Disconnected {
                                                uptime: connected_at.elapsed(),
                                            });
                                        }
                                        return Ok(Outcome::Disconnected {
                                            uptime: connected_at.elapsed(),
                                        });
                                    }
                                    BuiltinKind::Reboot => {
                                        let outcome = reboot_request();
                                        let result = match outcome {
                                            Ok(()) => {
                                                ok_result(command.id, started.elapsed().as_millis() as u64)
                                            }
                                            Err(reason) => failed_builtin(
                                                command.id,
                                                reason,
                                                started.elapsed().as_millis() as u64,
                                            ),
                                        };
                                        tracing::info!(
                                            command_id = command.id,
                                            ok = outcome.is_ok(),
                                            reason = result.reason.as_deref().unwrap_or(""),
                                            "处理 @reboot"
                                        );
                                        frameio::write_msg(
                                            &mut writer,
                                            MsgType::CommandResult,
                                            &result,
                                        )
                                        .await?;
                                    }
                                }
                            }
                            Prepared::Spawn(request) => {
                                busy = true;
                                frameio::write_msg(
                                    &mut writer,
                                    MsgType::CommandAccepted,
                                    &CommandAccepted { id: command.id },
                                )
                                .await?;
                                let id = request.id;
                                let tx = result_tx.clone();
                                let cancel = session_cancel.clone();
                                let work_dir = command_ctx.work_dir.clone();
                                tokio::spawn(async move {
                                    let result = tokio::task::spawn_blocking(move || {
                                        run_spawn_blocking(request, work_dir, cancel)
                                    })
                                    .await
                                    .unwrap_or_else(|err| {
                                        tracing::warn!(command_id = id, error = %err, "命令任务异常");
                                        failed_builtin(id, fail_reason::INTERNAL, 0)
                                    });
                                    let _ = tx.send(result);
                                });
                            }
                        }
                    }
                    Some(other) => tracing::debug!(?other, "忽略未处理消息"),
                    None => tracing::debug!(msg_type, "忽略未知消息类型"),
                }
            }
        }
    }
}

/// 上报一次全量统计快照（周期上报与健康补发共用）
async fn report_stats<W: AsyncWrite + Unpin>(writer: &mut W, table: &TunnelTable) -> Result<()> {
    let sync = StatsSync {
        ts: now_ms(),
        per_tunnel: table.snapshot().await,
    };
    frameio::write_msg(writer, MsgType::StatsSync, &sync).await?;
    tracing::debug!(
        tunnels = sync.per_tunnel.len(),
        health = ?sync
            .per_tunnel
            .iter()
            .map(|stat| (stat.tunnel_id, stat.health))
            .collect::<Vec<_>>(),
        "已上报隧道统计"
    );
    Ok(())
}

/// 等到 `due`；没有待发任务时永久挂起（让 `select!` 这一支永不就绪）
async fn wait_until(due: Option<tokio::time::Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}
