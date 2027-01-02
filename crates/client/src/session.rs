//! 客户端会话：按 endpoint 建连 → Hello 握手 → 心跳维持 + 数据面转发。

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use frl_proto::msg::{
    CAP_COMMAND_V1, ConfigAck, ConfigSync, ErrorCode, ErrorMsg, Hello, HelloAck, MsgType, Ping,
    PolicyView, Pong, Reason, StatsSync, TunnelDef, TunnelStats,
};
use frl_proto::stream::{
    ProxyMode, STREAM_ADDR_MAX_LEN, STREAM_HEAD_LEN, StreamHead, StreamKind, UDP_FRAME_LEN,
    append_udp_frame, decode_udp_len,
};
use frl_proto::{DEAD_AFTER_SECS, HELLO_TIMEOUT_SECS, PROTO_VER, VERSION};
use frl_transport::{Mode, YamuxSession, frameio, tls};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{timeout, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::CONNECT_TIMEOUT;

/// 读取数据流流头的超时
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// QUIC 握手超时：UDP 受限时要快速失败，不能像 TCP 那样等满建连超时
const QUIC_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 统计上报间隔（`StatsSync`）：取自协议层，与服务端的「上报过期」阈值同源
const STATS_INTERVAL: Duration = Duration::from_secs(frl_proto::STATS_INTERVAL_SECS);

/// 接入码里的一个端点
#[derive(Debug, Clone)]
pub struct Target {
    pub carrier: String,
    pub addr: String,
    /// 升级路径（ws / wss / httpupgrade 使用）
    pub path: Option<String>,
}

/// 会话必需参数
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub token: String,
    /// 服务端证书 SPKI pin（脱离接入码调试时可省略）
    pub pin: Option<[u8; 32]>,
    pub name: Option<String>,
    /// 命令通道策略（`[commands]`，对本进程所有服务器生效）
    pub commands: crate::config::CommandsConfig,
    /// 命令执行默认工作目录（配置文件所在目录，非进程 cwd）
    pub work_dir: std::path::PathBuf,
}

/// 一次连接尝试的结果
#[derive(Debug)]
pub enum Outcome {
    /// 会话曾进入 Ready，之后因断开/超时结束；`uptime` 用于判断是否「稳定过」
    Disconnected { uptime: Duration },
    /// 鉴权被拒（需要长退避）
    Unauthorized {
        reason: Option<Reason>,
        message: String,
    },
    /// 其它可由服务端决定的重试提示（如 GoAway）
    RetryLater { after: Duration, reason: String },
    /// 协议版本不兼容：换网络、换端点、等到天亮都不会成功，只能换二进制
    Incompatible { message: String },
    /// 会话槽位超出服务端当前上限（上限调小后旧槽位重连）：只该槽位慢探测，
    /// 不换承载/地址、不进网络失败退避
    SlotLimited { message: String },
}

/// 建立一次会话并维持到断开
///
/// `slot` 是同一客户端在同一传输族内的会话槽位号（`0..上限-1`，旧服务端恒 0）。
///
/// `on_ready` 在 `HelloAck` 成功后、进入转发循环之前调用一次：参数是完整的 `HelloAck`
/// （`carriers` 用于停掉本接入点未启用的传输族，`max_sessions` 用于更新族级上限认知）。
pub async fn connect_once(
    config: &SessionConfig,
    target: &Target,
    slot: u8,
    on_ready: impl FnOnce(&HelloAck),
) -> Result<Outcome> {
    let session = dial_session(target, config.pin).await?;
    // 数据面要与会话循环共享同一个会话句柄（`Arc<dyn Session>`）

    let hello_timeout = Duration::from_secs(HELLO_TIMEOUT_SECS);
    let mut ctrl = timeout(hello_timeout, session.open_stream())
        .await
        .map_err(|_| anyhow!("打开控制流超时"))??;

    frameio::write_msg(
        &mut ctrl,
        MsgType::Hello,
        &Hello {
            proto_ver: PROTO_VER,
            client_ver: VERSION.to_string(),
            carrier: target.carrier.clone(),
            token: config.token.clone(),
            name: config.name.clone(),
            hostname: crate::hostname(),
            slot,
            // 客户端二进制支持即声明（是否真正执行由 [commands] enabled 在收到命令时决定）
            caps: vec![CAP_COMMAND_V1.to_string()],
        },
    )
    .await
    .context("发送 Hello 失败")?;

    let (msg_type, _flags, payload) = timeout(hello_timeout, frameio::read_frame_auto(&mut ctrl))
        .await
        .map_err(|_| anyhow!("等待 HelloAck 超时"))??;

    match MsgType::from_u8(msg_type) {
        Some(MsgType::HelloAck) => {}
        Some(MsgType::Error) => {
            let err: ErrorMsg = frameio::parse_msg(&payload)?;
            return Ok(reject(err));
        }
        _ => return Err(anyhow!("握手首帧类型异常（type={msg_type}）")),
    }

    let ack: HelloAck = frameio::parse_msg(&payload)?;
    tracing::info!(
        server = %ack.server_ver,
        slot,
        heartbeat_secs = ack.heartbeat_secs,
        max_streams = ack.max_streams,
        max_sessions = ack.max_sessions,
        carriers = ?ack.carriers,
        caps = ?ack.caps,
        "已接入服务端"
    );
    on_ready(&ack);

    // 数据面与控制面同时存在：控制面（心跳/配置）维持会话，数据面接受服务端开的流
    let (table, health_rx) = TunnelTable::new();
    let stop = CancellationToken::new();
    let mut data_task = tokio::spawn(data_plane(
        Arc::clone(&session),
        table.clone(),
        stop.clone(),
    ));

    let secure = matches!(
        target.carrier.as_str(),
        "tls" | "wss" | "httpupgrade" | "quic"
    );
    let outcome = ready_loop(
        &mut ctrl,
        ack.heartbeat_secs,
        table,
        Instant::now(),
        health_rx,
        CommandContext {
            config: config.commands.clone(),
            work_dir: config.work_dir.clone(),
            secure,
        },
    )
    .await;

    // 控制面已结束：必须停掉数据面，否则重连后旧任务仍占着这条会话
    stop.cancel();
    if timeout(Duration::from_secs(2), &mut data_task)
        .await
        .is_err()
    {
        tracing::warn!("数据面任务未在 2s 内退出，强制中止");
        data_task.abort();
    }
    session.close().await;
    outcome
}

/// 按接入方式建一条会话
///
/// 六个分支只在三处不同：底层怎么拨（裸 TCP / TLS / TLS + HTTP ALPN / QUIC）、要不要
/// 握手路径、要不要证书指纹。拨完除 QUIC 外一律套 yamux（[`yamux_over`]）。
async fn dial_session(
    target: &Target,
    pin: Option<[u8; 32]>,
) -> Result<Arc<dyn frl_transport::Session>> {
    let host = tls::host_of(&target.addr).to_string();
    let carrier = target.carrier.as_str();
    // 握手路径：接入码 v3 总是携带服务器级路径；裸 token 调试模式必须显式给 `--path`。
    // 历史固定路径 `/__frl/bridge` 本身就是指纹，早已不再使用，这里没有兜底。
    let path = || {
        target.path.as_deref().ok_or_else(|| {
            anyhow!("{carrier} 承载需要握手路径（接入码自带；裸 token 调试模式请显式给 --path）")
        })
    };
    let pin = || pin.ok_or_else(|| anyhow!("{carrier} 承载需要接入码中的证书指纹"));

    let session: Arc<dyn frl_transport::Session> = match carrier {
        "tls" => yamux_over(
            tls::dial(&target.addr, &host, pin()?, CONNECT_TIMEOUT)
                .await
                .context("TLS 建连失败")?,
        ),
        "tcp" => yamux_over(dial_tcp(&target.addr).await?),
        "ws" => {
            let stream = dial_tcp(&target.addr).await?;
            yamux_over(
                frl_transport::ws::client(stream, &host, path()?)
                    .await
                    .context("WebSocket 握手失败")?,
            )
        }
        "wss" => {
            // 接入点内 ws 族走 HTTP/1.1 ALPN，裸 tls 走 frl/1（ADR-014）
            let stream =
                tls::dial_with_alpn(&target.addr, &host, pin()?, tls::ALPN_HTTP, CONNECT_TIMEOUT)
                    .await
                    .context("TLS 建连失败")?;
            yamux_over(
                frl_transport::ws::client(stream, &host, path()?)
                    .await
                    .context("WebSocket 握手失败")?,
            )
        }
        "httpupgrade" => {
            let stream =
                tls::dial_with_alpn(&target.addr, &host, pin()?, tls::ALPN_HTTP, CONNECT_TIMEOUT)
                    .await
                    .context("TLS 建连失败")?;
            yamux_over(
                frl_transport::httpupgrade::client(stream, &host, path()?)
                    .await
                    .context("httpupgrade 握手失败")?,
            )
        }
        "quic" => Arc::new(
            frl_transport::quic::dial(pin()?, &target.addr, &host, QUIC_CONNECT_TIMEOUT)
                .await
                .context("QUIC 建连失败")?,
        ),
        other => bail!("不支持的承载: {other}"),
    };
    Ok(session)
}

/// 在已建立的字节通道上套一层 yamux 会话（客户端模式）
fn yamux_over<S>(stream: S) -> Arc<dyn frl_transport::Session>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    Arc::new(YamuxSession::new(
        stream,
        Mode::Client,
        frl_transport::yamux_session::default_config(),
    ))
}

/// 建立裸 TCP 连接（ws / tcp 承载复用）
async fn dial_tcp(addr: &str) -> Result<TcpStream> {
    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow!("连接超时"))?
        .with_context(|| format!("连接 {addr} 失败"))?;
    stream.set_nodelay(true).ok();
    Ok(stream)
}

fn reject(err: ErrorMsg) -> Outcome {
    match err.code {
        ErrorCode::Unauthorized => {
            let hint = match err.reason {
                Some(Reason::EnrollExpired) => "接入码已过首次接入截止时间，请重新签发",
                Some(Reason::TokenExpired) => "凭据已到期，请重新签发接入码",
                Some(Reason::Disabled) => "客户端已被停用，请联系服务端管理员",
                Some(Reason::IpDenied) => "当前公网 IP 不在白名单",
                Some(Reason::CarrierDenied) => "该客户端不允许使用当前承载",
                Some(Reason::PlaintextDenied) => {
                    "服务端禁止明文承载携带 token，请改用 tls/wss 承载"
                }
                Some(Reason::QuotaExceeded) => "超出配额限制",
                None => "token 无效",
            };
            Outcome::Unauthorized {
                reason: err.reason,
                message: format!("{hint}（服务端说明：{}）", err.message),
            }
        }
        ErrorCode::ProtocolMismatch => Outcome::Incompatible {
            message: err.message,
        },
        // 槽位超限：非致命，只该槽位 300s 慢探测；绝映射到 Incompatible（会停整地址）
        ErrorCode::LimitExceeded => Outcome::SlotLimited {
            message: err.message,
        },
        other => Outcome::RetryLater {
            after: Duration::from_secs(30),
            reason: format!("服务端拒绝（{other:?}）：{}", err.message),
        },
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

mod command;
mod control;
mod data;
mod table;

use command::*;
use control::*;
use data::*;
use table::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn error(code: ErrorCode, message: &str) -> ErrorMsg {
        ErrorMsg {
            code,
            reason: None,
            message: message.to_string(),
            tunnel_id: None,
        }
    }

    #[test]
    fn limit_exceeded_maps_to_slot_limited_not_incompatible() {
        let outcome = reject(error(ErrorCode::LimitExceeded, "slot 2 out of range"));
        match outcome {
            Outcome::SlotLimited { message } => assert!(message.contains("slot 2")),
            other => panic!("LimitExceeded 必须映射 SlotLimited，实际: {other:?}"),
        }
    }

    #[test]
    fn protocol_mismatch_still_maps_to_incompatible() {
        let outcome = reject(error(ErrorCode::ProtocolMismatch, "proto"));
        assert!(matches!(outcome, Outcome::Incompatible { .. }));
    }

    #[test]
    fn unauthorized_reasons_keep_their_mapping() {
        let mut err = error(ErrorCode::Unauthorized, "denied");
        err.reason = Some(Reason::TokenExpired);
        let outcome = reject(err);
        match outcome {
            Outcome::Unauthorized { reason, message } => {
                assert_eq!(reason, Some(Reason::TokenExpired));
                assert!(message.contains("凭据已到期"), "{message}");
            }
            other => panic!("应映射 Unauthorized，实际: {other:?}"),
        }
    }
}
