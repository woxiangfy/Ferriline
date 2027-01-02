//! 会话生命周期：控制流握手、配置下发、读循环与控制面收尾。
//!
//! 一条会话 = 一条承载连接上的 yamux 会话（QUIC 则为原生多流）。首条入站流是控制流，
//! 之后数据流由 `tunnel`/`udp` 在需要时打开——本模块只管控制流，不碰业务字节。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use frl_proto::msg::{
    Command, CommandAccepted, CommandResult, ConfigAck, ConfigSync, ErrorMsg, Hello, HelloAck,
    MsgType, Ping, PolicyView, Pong, Reason, StatsSync, negotiate_caps,
};
use frl_proto::{DEAD_AFTER_SECS, HEARTBEAT_SECS, HELLO_TIMEOUT_SECS, VERSION};
use frl_transport::frameio;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::BridgeCtx;
use super::auth::{AuthDeps, authorize};
use crate::store::{ClientRow, now_ms};

/// `Hello` 阶段超时（等待控制流 + 等待首帧）
const HELLO_TIMEOUT: Duration = Duration::from_secs(HELLO_TIMEOUT_SECS);
/// 客户端最后活跃时间的落库间隔
const TOUCH_INTERVAL: Duration = Duration::from_secs(60);
/// 在线会话重新校验（停用 / 凭据到期）的间隔，设计文档 8.6 要求 30s 内断开
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(30);
/// 拒绝接入后等 Error 帧落到 socket 的时间
///
/// `serve` 返回后 `YamuxSession` 会被 drop 并 abort driver；如果此时 Error 帧还躺在
/// 流的发送队列里没被 driver 取出写走，对端只会看到 EOF，无法区分「鉴权失败」与
/// 「网络抖动」，也就不会走长退避。
const REJECT_FLUSH_DELAY: Duration = Duration::from_millis(150);
/// RTT 探测的在途有效期：超过它就把上一次当作「丢了」，允许再发一个
///
/// 心跳间隔是 15s，正常情况下 RTT 远小于它；这个上限只是防止对端某个版本不回 `Pong`
/// 时探测被永久卡住（探测不参与判死，判死仍看 `DEAD_AFTER_SECS`）。
const RTT_PROBE_TTL: Duration = Duration::from_secs(30);

/// 会话级流程：控制流 → Hello → 鉴权 → HelloAck/ConfigSync → 会话循环
///
/// `secure` 是这条通道**实际**是否经过 TLS（由承载协商给出），不是方式名推出来的：
/// 明文 HTTP Upgrade 与加密 `httpupgrade` 同名，鉴权必须以此为准。
pub(super) async fn serve_session(
    ctx: Arc<BridgeCtx>,
    session: Arc<dyn frl_transport::Session>,
    peer: SocketAddr,
    carrier: String,
    secure: bool,
    promised: Arc<[String]>,
) -> Result<()> {
    // 首条入站流固定为控制流
    let mut ctrl = timeout(HELLO_TIMEOUT, session.accept_stream())
        .await
        .map_err(|_| anyhow!("等待控制流超时"))??;

    let (msg_type, _flags, payload) = timeout(HELLO_TIMEOUT, frameio::read_frame_auto(&mut ctrl))
        .await
        .map_err(|_| anyhow!("等待 Hello 超时"))??;

    if MsgType::from_u8(msg_type) != Some(MsgType::Hello) {
        return Err(anyhow!("首帧不是 Hello（type={msg_type}）"));
    }
    let hello: Hello = frameio::parse_msg(&payload)?;

    let auth = AuthDeps {
        store: &ctx.store,
        security: &ctx.security,
        allow_plaintext_token: ctx.allow_plaintext_token,
    };
    let (client, policy) = match authorize(auth, &hello, &carrier, secure, peer.ip()).await {
        Ok(ok) => ok,
        Err(reject) => {
            tracing::warn!(
                %peer,
                carrier = %carrier,
                reason = reject.reason.map(Reason::as_str).unwrap_or("-"),
                "鉴权失败: {}",
                reject.message
            );
            // 只有「凭据无效」计入 fail2ban。凭据过期/停用/策略拒绝/协议不兼容都不算：
            // 否则合法客户端及其 NAT 邻居会被封在 accept 阶段，连 Error 帧都收不到。
            if reject.count_failure {
                let settings = ctx.security.current().settings.clone();
                if ctx.security.abuse().record_failure(peer.ip(), &settings) {
                    tracing::warn!(
                        %peer,
                        block_secs = settings.block_secs,
                        "该 IP 失败次数达到阈值（fail2ban），已临时封禁"
                    );
                }
            }
            let _ = frameio::write_msg(
                &mut ctrl,
                MsgType::Error,
                &ErrorMsg {
                    code: reject.code,
                    reason: reject.reason,
                    message: reject.message,
                    tunnel_id: None,
                },
            )
            .await;
            tokio::time::sleep(REJECT_FLUSH_DELAY).await;
            return Ok(());
        }
    };

    // 每客户端每传输族会话上限：握手直读 DB（不缓存），改设置下一次握手即生效。
    // 读库失败按默认放行 slot 0，不能因为设置表临时读失败把合法客户端全拒在门外。
    let max_sessions = match ctx.store.max_sessions_per_client().await {
        Ok(limit) => limit,
        Err(err) => {
            tracing::warn!(error = %err, "读取会话上限设置失败，按默认值处理");
            crate::store::max_sessions_default()
        }
    };
    if let Some(err) = slot_limit_rejection(hello.slot, max_sessions) {
        // 拒绝点在 authorize 后、HelloAck 与一切在册副作用前：不建会话、不写在线/名册/
        // 健康、不计 fail2ban。慢探测会周期性触发，降为 debug 不刷 warn。
        // 绝不能用 ProtocolMismatch：上限调小后旧槽位重连会被客户端误判整地址不兼容。
        tracing::debug!(
            %peer,
            carrier = %carrier,
            slot = hello.slot,
            max_sessions,
            "会话槽位超出上限，拒绝握手"
        );
        let _ = frameio::write_msg(&mut ctrl, MsgType::Error, &err).await;
        tokio::time::sleep(REJECT_FLUSH_DELAY).await;
        return Ok(());
    }

    let loaded = ctx.security.current();
    let max_streams = policy.effective_max_streams(loaded.settings.max_streams_per_client);
    // 能力协商：服务端支持集 ∩ 客户端声明（旧客户端无 caps → 空，永不发 Command）
    let caps = negotiate_caps(&hello.caps);

    frameio::write_msg(
        &mut ctrl,
        MsgType::HelloAck,
        &HelloAck {
            server_ver: VERSION.to_string(),
            heartbeat_secs: HEARTBEAT_SECS,
            config_revision: 0,
            max_streams,
            // 只承诺这个端口真能服务的方式：客户端据此不再白试不支持的那些
            // 在这里（鉴权通过、会话真正建立）才落成 `Vec`，接入阶段只传共享切片
            carriers: promised.to_vec(),
            // 生效上限（1..=16）；旧客户端忽略它，新客户端据此决定槽位是否拨号
            max_sessions,
            caps: caps.clone(),
        },
    )
    .await?;

    // 下发该客户端的隧道与策略（M1 起是真实快照）
    let revision = ctx.store.config_revision().await?;
    let tunnel_defs = ctx.store.tunnel_defs(client.id).await?;
    frameio::write_msg(
        &mut ctrl,
        MsgType::ConfigSync,
        &ConfigSync {
            revision,
            tunnels: tunnel_defs,
            policy: PolicyView {
                target_allowlist: policy.target_allowlist.clone(),
                max_streams,
                allowed_kinds: policy.allowed_kinds.clone(),
            },
        },
    )
    .await?;

    ctx.store.mark_enrolled(client.id).await?;
    let peer_text = peer.to_string();
    ctx.store
        .set_online(
            client.id,
            true,
            Some(&carrier),
            Some(&hello.client_ver),
            hello.hostname.as_deref(),
            Some(&peer_text),
        )
        .await?;

    let (config_tx, config_rx) = mpsc::channel(8);
    let (command_tx, command_rx) = mpsc::channel(4);
    let (guard, kick) = ctx
        .registry
        .insert(
            &client,
            &carrier,
            hello.slot,
            &peer_text,
            Arc::clone(&session),
            config_tx,
            command_tx,
            max_streams,
            secure,
            caps,
        )
        .await;
    tracing::info!(
        client = %client.name,
        %peer,
        carrier = %carrier,
        slot = hello.slot,
        client= %hello.client_ver,
        "客户端已接入"
    );
    // 掉线期间客户端不会再产生真实连接，也就没有新的健康证据；客户端既然回来了，
    // 健康状态就该重新判，而不是让它先吃几秒「快速拒绝」
    ctx.tunnels.reset_health(client.id).await;

    let session_id = guard.session_id();
    // RTT 采样槽与注册表共用：控制面写，管理面从快照读
    let rtt = guard.rtt();
    let result = session_loop(
        &ctx, &client, ctrl, config_rx, command_rx, kick, session_id, rtt,
    )
    .await;

    // 返回 false 表示该客户端还有别的会话在线（ADR-014：tcp 族 + udp 族可以并行），
    // 这时不能写回离线——但仍要清掉**本会话**的统计子项，否则重连后的零值快照
    // 会一直挂在那里，和另一条会话的和越算越大
    let offline = guard.finish().await;
    ctx.stats.remove_session(client.id, session_id).await;
    // 优雅关闭最多等 2s：对端异常时 yamux 可能一直在等流关闭，
    // 超时后直接 drop（YamuxSession::Drop 会 abort driver 并关闭底层连接）
    let _ = timeout(Duration::from_secs(2), session.close()).await;
    if offline {
        ctx.store
            .set_online(client.id, false, None, None, None, None)
            .await?;
    }
    tracing::info!(client = %client.name, carrier = %carrier, "客户端会话已断开");
    result
}

/// 槽位越界判定：`slot >= 生效上限` 一律按超限拒绝（`slot` 为 u8，上限至少为 1）
///
/// 返回要回给客户端的 `LimitExceeded` 错误帧；`None` 表示放行。
fn slot_limit_rejection(slot: u8, max_sessions: u8) -> Option<ErrorMsg> {
    (slot >= max_sessions).then(|| ErrorMsg {
        code: frl_proto::msg::ErrorCode::LimitExceeded,
        reason: None,
        message: format!("每客户端每传输族会话上限为 {max_sessions}，槽位 {slot} 超出上限"),
        tunnel_id: None,
    })
}

/// 已接入会话的读循环：心跳应答 + 配置确认 + 配置热推送 + 命令下发 + 踢下线
#[allow(clippy::too_many_arguments)]
async fn session_loop(
    ctx: &BridgeCtx,
    client: &ClientRow,
    ctrl: frl_transport::BoxStream,
    mut config_rx: mpsc::Receiver<ConfigSync>,
    mut command_rx: mpsc::Receiver<Command>,
    kick: CancellationToken,
    session_id: u64,
    rtt: Arc<crate::registry::RttSample>,
) -> Result<()> {
    let dead_after = Duration::from_secs(DEAD_AFTER_SECS);
    let mut command_open = true;
    let mut last_touch = Instant::now();
    // 停用 / 凭据到期必须在 30s 内断开已建立的会话（设计文档 8.6）
    let mut revalidate = tokio::time::interval(REVALIDATE_INTERVAL);
    revalidate.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 读与写必须拆开：配置推送要在同一个 select 里写控制流
    let (mut reader, mut writer) = tokio::io::split(ctrl);

    // ---- RTT 探测：旁路在已有心跳上，客户端零改动 ----
    // 服务端发 `Ping`，对端本来就回 `Pong`，于是用**本地单调时钟**量一次往返。
    // `ts` 填「会话相对毫秒」而不是墙上时间：对端原样回显，两边时钟不同源也无所谓，
    // 系统时间被 NTP 调整也不影响差值。同一时刻最多一个在途，不需要给每个包建表。
    let started = Instant::now();
    let mut probe: Option<(i64, Instant)> = None;
    {
        // 会话刚建立就探一次：管理面不用等第一个心跳周期（15s）才有数
        let ts = started.elapsed().as_millis() as i64;
        if frameio::write_msg(&mut writer, MsgType::Ping, &Ping { ts })
            .await
            .is_ok()
        {
            probe = Some((ts, Instant::now()));
        }
    }

    loop {
        tokio::select! {
            _ = kick.cancelled() => {
                tracing::info!(client = %client.name, "管理面要求断开会话");
                return Ok(());
            }
            _ = ctx.cancel.cancelled() => {
                // 优雅退出：先告诉 客户端什么时候回来，再断开；否则 客户端会按指数退避慢慢等
                tracing::info!(client = %client.name, "服务端正在退出，通知 客户端稍后重连");
                let _ = frameio::write_msg(
                    &mut writer,
                    MsgType::GoAway,
                    &frl_proto::msg::GoAway {
                        reason: "服务端正在重启".to_string(),
                        retry_after_ms: 3_000,
                    },
                )
                .await;
                return Ok(());
            }
            _ = revalidate.tick() => {
                let Some(row) = ctx.store.client_by_id(client.id).await? else {
                    tracing::warn!(client = %client.name, "客户端已被删除，断开会话");
                    return Ok(());
                };
                let reason = if row.enabled == 0 {
                    Some("客户端已被停用")
                } else if row.token_expires_at.is_some_and(|deadline| now_ms() > deadline) {
                    Some("凭据已到期")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    tracing::warn!(client = %client.name, reason, "会话已失效，主动断开");
                    let _ = frameio::write_msg(
                        &mut writer,
                        MsgType::GoAway,
                        &frl_proto::msg::GoAway {
                            reason: reason.to_string(),
                            retry_after_ms: 60_000,
                        },
                    )
                    .await;
                    return Ok(());
                }
            }
            frame = timeout(dead_after, frameio::read_frame_auto(&mut reader)) => {
                let Ok(frame) = frame else {
                    tracing::info!(client = %client.name, "心跳超时，断开会话");
                    return Ok(());
                };
                let (msg_type, _flags, payload) = match frame {
                    Ok(frame) => frame,
                    Err(err) => {
                        tracing::debug!(client = %client.name, error = %err, "控制流读取失败");
                        return Ok(());
                    }
                };

                match MsgType::from_u8(msg_type) {
                    Some(MsgType::Ping) => {
                        let ping: Ping = frameio::parse_msg(&payload)?;
                        frameio::write_msg(&mut writer, MsgType::Pong, &Pong { ts: ping.ts }).await?;
                        // 回完对端的 Pong 顺手探一次：不新增定时器，探测频率自然跟着心跳走。
                        // 上一个还在途（RTT 超过心跳间隔的极端情况）就先不压新的。
                        let idle = probe
                            .as_ref()
                            .is_none_or(|(_, at)| at.elapsed() >= RTT_PROBE_TTL);
                        if idle {
                            let ts = started.elapsed().as_millis() as i64;
                            frameio::write_msg(&mut writer, MsgType::Ping, &Ping { ts }).await?;
                            probe = Some((ts, Instant::now()));
                        }
                    }
                    Some(MsgType::Pong) => {
                        let pong: Pong = frameio::parse_msg(&payload)?;
                        if let Some((sent, _)) = probe.take()
                            && pong.ts == sent
                        {
                            let elapsed = started.elapsed().as_millis() as i64 - sent;
                            // 只认自己刚发的那一个，且差值落在合理区间：迟到包、伪造包不算数
                            if (0..=60_000).contains(&elapsed) {
                                rtt.record(elapsed as u32, now_ms());
                                tracing::debug!(
                                    client = %client.name,
                                    rtt_ms = elapsed,
                                    "会话往返延迟"
                                );
                            }
                        }
                    }
                    Some(MsgType::ConfigAck) => {
                        let ack: ConfigAck = frameio::parse_msg(&payload)?;
                        if ack.failed.is_empty() {
                            tracing::debug!(
                                client = %client.name,
                                revision = ack.revision,
                                applied = ack.applied,
                                "配置已应用"
                            );
                        } else {
                            // 客户端侧应用失败：不改 state（state 只表示服务端是否在监听），
                            // 先记日志让运维在服务端日志里能看到具体隧道与原因
                            for failed in &ack.failed {
                                tracing::warn!(
                                    client = %client.name,
                                    revision = ack.revision,
                                    tunnel_id = failed.id,
                                    code = %failed.code,
                                    "客户端未能应用隧道配置"
                                );
                            }
                        }
                    }
                    Some(MsgType::StatsSync) => {
                        let stats: StatsSync = frameio::parse_msg(&payload)?;
                        // 健康随统计上报：先让 accept 闸门拿到最新结论，再进展示用的汇总。
                        // 顺序有意义——闸门读的是隧道运行态的聚合值，晚一步就多拒一次连接。
                        ctx.tunnels.apply_health(client.id, &stats.per_tunnel).await;
                        // 按会话归集：同一客户端的多条会话各报各的，查询时再求和
                        ctx.stats.report(client.id, session_id, stats).await;
                    }
                    Some(MsgType::Error) => {
                        let err: ErrorMsg = frameio::parse_msg(&payload)?;
                        tracing::warn!(client = %client.name, code = ?err.code, "客户端报告错误: {}", err.message);
                    }
                    Some(MsgType::CommandAccepted) => {
                        let accepted: CommandAccepted = frameio::parse_msg(&payload)?;
                        // 只投递事件，落库在独立任务里（不阻塞心跳与后续读帧）
                        let hub = ctx.commands.clone();
                        tokio::spawn(async move {
                            hub.on_accepted(session_id, accepted.id).await;
                        });
                    }
                    Some(MsgType::CommandResult) => {
                        let result: CommandResult = frameio::parse_msg(&payload)?;
                        let hub = ctx.commands.clone();
                        tokio::spawn(async move {
                            hub.on_result(session_id, result).await;
                        });
                    }
                    Some(other) => {
                        tracing::debug!(client = %client.name, ?other, "忽略未处理的控制消息");
                    }
                    None => {
                        tracing::debug!(client = %client.name, msg_type, "忽略未知消息类型");
                    }
                }

                if last_touch.elapsed() >= TOUCH_INTERVAL {
                    ctx.store.touch_client(client.id).await?;
                    last_touch = Instant::now();
                }
            }
            Some(sync) = config_rx.recv() => {
                if let Err(err) = frameio::write_msg(&mut writer, MsgType::ConfigSync, &sync).await {
                    tracing::debug!(client = %client.name, error = %err, "下发配置失败");
                    return Ok(());
                }
                tracing::debug!(
                    client = %client.name,
                    revision = sync.revision,
                    tunnels = sync.tunnels.len(),
                    "已推送配置快照"
                );
            }
            maybe = command_rx.recv(), if command_open => {
                match maybe {
                    Some(command) => {
                        if let Err(err) =
                            frameio::write_msg(&mut writer, MsgType::Command, &command).await
                        {
                            tracing::debug!(client = %client.name, error = %err, "下发命令失败");
                            return Ok(());
                        }
                        tracing::debug!(
                            client = %client.name,
                            command_id = command.id,
                            "已下发命令"
                        );
                    }
                    // 注册表槽已移除（会话正在收尾）：不再接收新命令
                    None => command_open = false,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 超限必须回 LimitExceeded（非致命），不能回 ProtocolMismatch 或 ProtocolMismatch 同义码
    #[test]
    fn slot_limit_rejection_uses_limit_exceeded_only_when_out_of_range() {
        assert!(slot_limit_rejection(0, 1).is_none(), "slot 0 永不超限");
        assert!(slot_limit_rejection(1, 2).is_none());
        assert!(slot_limit_rejection(15, 16).is_none());

        let rejected = slot_limit_rejection(1, 1).expect("slot 1 应超出上限 1");
        assert_eq!(rejected.code, frl_proto::msg::ErrorCode::LimitExceeded);
        assert_ne!(rejected.code, frl_proto::msg::ErrorCode::ProtocolMismatch);
        assert!(
            rejected.message.contains("上限为 1"),
            "{}",
            rejected.message
        );
        assert!(rejected.message.contains("槽位 1"), "{}", rejected.message);

        assert_eq!(
            slot_limit_rejection(2, 2).unwrap().code,
            frl_proto::msg::ErrorCode::LimitExceeded
        );
        assert_eq!(
            slot_limit_rejection(16, 16).unwrap().code,
            frl_proto::msg::ErrorCode::LimitExceeded
        );
    }
}
