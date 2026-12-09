//! 控制面：心跳与配置下发（Ready 阶段）。

use super::*;

/// Ready 阶段：定期心跳 + 处理配置下发
///
/// 这里的「断开」都归为 `Outcome::Disconnected`（而不是错误）：调用方据此区分
/// 「会话曾建立」与「建连/握手失败」，前者不应累加失败次数、也不该切换端点。
pub(super) async fn ready_loop(
    ctrl: &mut frl_transport::BoxStream,
    heartbeat_secs: u64,
    table: TunnelTable,
    connected_at: Instant,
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

    loop {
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
                let sync = StatsSync {
                    ts: now_ms(),
                    per_tunnel: table.snapshot().await,
                };
                if let Err(err) = frameio::write_msg(&mut writer, MsgType::StatsSync, &sync).await {
                    tracing::debug!(error = %err, "上报统计失败");
                    return Ok(Outcome::Disconnected { uptime: connected_at.elapsed() });
                }
                tracing::debug!(tunnels = sync.per_tunnel.len(), "已上报隧道统计");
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
                    Some(other) => tracing::debug!(?other, "忽略未处理消息"),
                    None => tracing::debug!(msg_type, "忽略未知消息类型"),
                }
            }
        }
    }
}
