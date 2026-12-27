//! 控制消息定义。
//!
//! 所有控制消息均为 JSON，字段名保持与设计文档一致；数据面不走序列化。

use serde::{Deserialize, Serialize};

/// 控制消息类型（帧头第 1 字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Hello = 1,
    HelloAck = 2,
    Ping = 3,
    Pong = 4,
    ConfigSync = 5,
    ConfigAck = 6,
    StatsSync = 7,
    GoAway = 8,
    Error = 9,
}

impl MsgType {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::Ping,
            4 => Self::Pong,
            5 => Self::ConfigSync,
            6 => Self::ConfigAck,
            7 => Self::StatsSync,
            8 => Self::GoAway,
            9 => Self::Error,
            _ => return None,
        })
    }
}

/// 错误码（`Error` 帧的 `code` 字段）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum ErrorCode {
    Internal = 1,
    Unauthorized = 2,
    ProtocolMismatch = 3,
    TunnelNotFound = 4,
    TargetUnreachable = 5,
    LimitExceeded = 6,
    ServerDraining = 7,
    PolicyDenied = 8,
}

impl From<ErrorCode> for u16 {
    fn from(code: ErrorCode) -> Self {
        code as u16
    }
}

impl TryFrom<u16> for ErrorCode {
    type Error = String;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Ok(match value {
            1 => Self::Internal,
            2 => Self::Unauthorized,
            3 => Self::ProtocolMismatch,
            4 => Self::TunnelNotFound,
            5 => Self::TargetUnreachable,
            6 => Self::LimitExceeded,
            7 => Self::ServerDraining,
            8 => Self::PolicyDenied,
            other => return Err(format!("未知错误码 {other}")),
        })
    }
}

/// 鉴权失败的具体原因，客户端据此打印可操作提示
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// 超过首次接入截止时间
    EnrollExpired,
    /// 凭据已到期
    TokenExpired,
    /// 客户端被停用
    Disabled,
    /// IP 不在白名单
    IpDenied,
    /// 承载不被该客户端允许
    CarrierDenied,
    /// 明文承载携带 token 被拒
    PlaintextDenied,
    /// 超出配额
    QuotaExceeded,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnrollExpired => "enroll_expired",
            Self::TokenExpired => "token_expired",
            Self::Disabled => "disabled",
            Self::IpDenied => "ip_denied",
            Self::CarrierDenied => "carrier_denied",
            Self::PlaintextDenied => "plaintext_denied",
            Self::QuotaExceeded => "quota_exceeded",
        }
    }
}

/// 每客户端每传输族会话上限的硬顶（两端共用；未设置时服务端默认值另按 CPU 核数封顶 8）
pub const MAX_SESSIONS_PER_FAMILY: u8 = 16;

/// `Hello`：客户端建立控制流后的首帧
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub proto_ver: u16,
    pub client_ver: String,
    pub carrier: String,
    pub token: String,
    /// 客户端显示名（来自接入码，仅用于展示）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 客户端主机名（与显示名区分，写入 clients.client_hostname）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// 槽位号（`0..上限-1`）：同一客户端在同一传输族内并行会话的编号；旧端缺省 0
    #[serde(default)]
    pub slot: u8,
}

/// `HelloAck`：鉴权通过后下发会话参数
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloAck {
    pub server_ver: String,
    pub heartbeat_secs: u64,
    pub config_revision: i64,
    pub max_streams: u32,
    pub carriers: Vec<String>,
    /// 每客户端每传输族生效的会话上限（`1..=16`）；缺省 0 专表「旧服务端，不认识槽位」
    #[serde(default)]
    pub max_sessions: u8,
}

/// 心跳（双向）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Ping {
    pub ts: i64,
}

/// 心跳应答（双向）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Pong {
    pub ts: i64,
}

/// 隧道定义（服务端下发）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelDef {
    pub id: i64,
    pub kind: String,
    pub target_host: String,
    pub target_port: u16,
    pub enabled: bool,
    /// PROXY protocol 注入模式：`none` / `v1` / `v2`
    ///
    /// 客户端在注入前会拿它与流头里的模式比对（最后一道闸，防止服务端被改坏后
    /// 向内网目标写入伪造来源地址）。
    #[serde(default = "default_proxy_proto")]
    pub proxy_proto: String,
}

fn default_proxy_proto() -> String {
    "none".to_string()
}

/// 下发给 客户端的策略视图
///
/// `target_allowlist` 与 `allowed_kinds` 为空数组表示不限制；客户端侧强制执行
/// （服务端被改坏或改错时，最终决定权仍留在客户端一侧，见设计文档 8.10）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicyView {
    #[serde(default)]
    pub target_allowlist: Vec<String>,
    #[serde(default)]
    pub max_streams: u32,
    /// 允许的隧道类型（空 = 不限）
    #[serde(default)]
    pub allowed_kinds: Vec<String>,
}

/// `ConfigSync`：全量配置快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigSync {
    pub revision: i64,
    pub tunnels: Vec<TunnelDef>,
    #[serde(default)]
    pub policy: PolicyView,
}

/// 单条隧道应用失败信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedTunnel {
    pub id: i64,
    pub code: String,
}

/// `ConfigAck`：客户端回报配置应用结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigAck {
    pub revision: i64,
    pub applied: usize,
    #[serde(default)]
    pub failed: Vec<FailedTunnel>,
}

/// 目标健康状态（`TunnelStats.health` 的取值，**线格式**）
///
/// 由客户端用**真实数据连接**被动判定：连目标成功即 up，连续失败即 down，
/// 没有任何证据（从未连过 / down 后长时间无新证据 / 客户端离线）一律 unknown。
/// 服务端不合成探测，只采信上报值，因此 up 与 down 都代表「真的试过」。
pub mod health {
    /// 没有可用证据
    pub const UNKNOWN: u8 = 0;
    /// 最近一次真实连接成功
    pub const UP: u8 = 1;
    /// 连续多次真实连接失败
    pub const DOWN: u8 = 2;

    /// 与 REST / UI / 指标一致的字符串
    pub fn as_str(value: u8) -> &'static str {
        match value {
            UP => "up",
            DOWN => "down",
            _ => "unknown",
        }
    }

    /// 是否为合法取值（未知类型不该被采信）
    pub fn is_valid(value: u8) -> bool {
        value <= DOWN
    }
}

/// `StatsSync`：客户端周期上报（M2 起使用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelStats {
    pub tunnel_id: i64,
    pub open_streams: u32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// 目标健康状态（[`health::UNKNOWN`] / [`health::UP`] / [`health::DOWN`]）
    ///
    /// 旧客户端不带该字段时按 unknown 处理：宁可显示「未知」，也不假装健康。
    #[serde(default)]
    pub health: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsSync {
    pub ts: i64,
    #[serde(default)]
    pub per_tunnel: Vec<TunnelStats>,
}

/// `GoAway`：服务端要求 客户端断开（维护/踢下线）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoAway {
    pub reason: String,
    pub retry_after_ms: u64,
}

/// `Error`：双向错误通知
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorMsg {
    pub code: ErrorCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel_id: Option<u32>,
}

// `ErrorCode` 在 JSON 中保持数字（设计文档 5.8）
impl Serialize for ErrorCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u16(u16::from(*self))
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = u16::deserialize(deserializer)?;
        Self::try_from(raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msg_type_roundtrip() {
        for value in 1..=9u8 {
            let ty = MsgType::from_u8(value).unwrap();
            assert_eq!(ty.as_u8(), value);
        }
        assert_eq!(MsgType::from_u8(0), None);
        assert_eq!(MsgType::from_u8(200), None);
    }

    #[test]
    fn error_code_is_numeric_in_json() {
        let msg = ErrorMsg {
            code: ErrorCode::Unauthorized,
            reason: Some(Reason::TokenExpired),
            message: "凭据已到期".into(),
            tunnel_id: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"code\":2"), "实际输出: {json}");
        assert!(
            json.contains("\"reason\":\"token_expired\""),
            "实际输出: {json}"
        );

        let back: ErrorMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back.code, ErrorCode::Unauthorized);
        assert_eq!(back.reason, Some(Reason::TokenExpired));
    }

    #[test]
    fn hello_roundtrip() {
        let hello = Hello {
            proto_ver: 1,
            client_ver: "0.1.0".into(),
            carrier: "tls".into(),
            token: "abc".into(),
            name: None,
            hostname: Some("devbox".into()),
            slot: 0,
        };
        let json = serde_json::to_string(&hello).unwrap();
        assert!(!json.contains("\"name\""), "None 字段不应序列化: {json}");
        let back: Hello = serde_json::from_str(&json).unwrap();
        assert_eq!(back.token, "abc");
        assert_eq!(back.hostname.as_deref(), Some("devbox"));
    }

    /// 健康状态随统计上报：字段缺失（旧上报）必须解析成 unknown 而不是报错
    #[test]
    fn stats_health_field_is_backward_tolerant() {
        let old = r#"{"ts":1,"per_tunnel":[{"tunnel_id":7,"open_streams":1,"bytes_in":2,"bytes_out":3}]}"#;
        let sync: StatsSync = serde_json::from_str(old).unwrap();
        assert_eq!(sync.per_tunnel[0].health, health::UNKNOWN);

        let sync = StatsSync {
            ts: 2,
            per_tunnel: vec![TunnelStats {
                tunnel_id: 7,
                open_streams: 0,
                bytes_in: 0,
                bytes_out: 0,
                health: health::DOWN,
            }],
        };
        let json = serde_json::to_string(&sync).unwrap();
        assert!(json.contains("\"health\":2"), "实际输出: {json}");
        let back: StatsSync = serde_json::from_str(&json).unwrap();
        assert_eq!(back.per_tunnel[0].health, health::DOWN);
    }

    /// 槽位字段缺省为 0（旧客户端不发 slot），新服务端上限=1 也显式写 1
    #[test]
    fn hello_slot_and_ack_max_sessions_default_compatibly() {
        let old_hello: Hello = serde_json::from_str(
            r#"{"proto_ver":1,"client_ver":"0.1.0","carrier":"tls","token":"t"}"#,
        )
        .unwrap();
        assert_eq!(old_hello.slot, 0);

        let hello = Hello {
            slot: 3,
            ..old_hello
        };
        let json = serde_json::to_string(&hello).unwrap();
        assert!(json.contains("\"slot\":3"), "{json}");
        let back: Hello = serde_json::from_str(&json).unwrap();
        assert_eq!(back.slot, 3);

        let old_ack: HelloAck = serde_json::from_str(
            r#"{"server_ver":"0.1.0","heartbeat_secs":15,"config_revision":0,"max_streams":8,"carriers":[]}"#,
        )
        .unwrap();
        assert_eq!(old_ack.max_sessions, 0, "旧服务端缺省必须是 0 哨兵");

        let ack = HelloAck {
            max_sessions: 2,
            ..old_ack
        };
        let json = serde_json::to_string(&ack).unwrap();
        assert!(json.contains("\"max_sessions\":2"), "{json}");
        let back: HelloAck = serde_json::from_str(&json).unwrap();
        assert_eq!(back.max_sessions, 2);
        assert_eq!(MAX_SESSIONS_PER_FAMILY, 16);
    }

    /// 旧端忽略未知字段：新端带新字段的消息旧端也能解析（additive 兼容）
    #[test]
    fn unknown_fields_are_tolerated_by_both_sides() {
        let hello: Hello = serde_json::from_str(
            r#"{"proto_ver":1,"client_ver":"v","carrier":"tls","token":"t","slot":1,"future":true}"#,
        )
        .unwrap();
        assert_eq!(hello.slot, 1);
        let ack: HelloAck = serde_json::from_str(
            r#"{"server_ver":"v","heartbeat_secs":15,"config_revision":1,"max_streams":8,"carriers":["wss"],"max_sessions":4,"future":1}"#,
        )
        .unwrap();
        assert_eq!(ack.max_sessions, 4);
    }

    #[test]
    fn limit_exceeded_code_stays_numeric() {
        let msg = ErrorMsg {
            code: ErrorCode::LimitExceeded,
            reason: None,
            message: "slot".into(),
            tunnel_id: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"code\":6"), "{json}");
        let back: ErrorMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back.code, ErrorCode::LimitExceeded);
    }

    #[test]
    fn health_values_are_bounded() {
        assert_eq!(health::as_str(health::UNKNOWN), "unknown");
        assert_eq!(health::as_str(health::UP), "up");
        assert_eq!(health::as_str(health::DOWN), "down");
        assert!(health::is_valid(health::DOWN));
        assert!(!health::is_valid(3));
    }
}
