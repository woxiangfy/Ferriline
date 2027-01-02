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
    Command = 10,
    CommandAccepted = 11,
    CommandResult = 12,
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
            10 => Self::Command,
            11 => Self::CommandAccepted,
            12 => Self::CommandResult,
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

/// 能力名：命令通道 v1（支持 type 10/11/12）
pub const CAP_COMMAND_V1: &str = "command.v1";

/// 服务端当前支持的全部能力（顺序即 HelloAck.caps 的顺序）
pub const SUPPORTED_CAPS: [&str; 1] = [CAP_COMMAND_V1];

/// 能力协商：返回服务端支持集与客户端声明集的交集（未知能力名忽略）
pub fn negotiate_caps(client_caps: &[String]) -> Vec<String> {
    SUPPORTED_CAPS
        .iter()
        .filter(|cap| client_caps.iter().any(|declared| declared == **cap))
        .map(|cap| (*cap).to_string())
        .collect()
}

/// 能力列表里是否包含某项（精确匹配、区分大小写）
pub fn has_cap(caps: &[String], cap: &str) -> bool {
    caps.iter().any(|item| item == cap)
}

/// 命令参数约束（两端共用）
pub const MAX_ARGV_ITEMS: usize = 64;
/// 单个参数项上限（UTF-8 字节）
pub const MAX_ARGV_ITEM_BYTES: usize = 4096;
/// 全部参数项合计上限（UTF-8 字节）
pub const MAX_ARGV_TOTAL_BYTES: usize = 16 * 1024;
/// 命令超时缺省值（毫秒）
pub const DEFAULT_COMMAND_TIMEOUT_MS: u32 = 30_000;
/// 命令超时最小值（毫秒）
pub const MIN_COMMAND_TIMEOUT_MS: u32 = 1;
/// 命令超时最大值（毫秒）
pub const MAX_COMMAND_TIMEOUT_MS: u32 = 300_000;

/// 校验 argv（§2.1）：非空、1..=64 项、单项 ≤4 KiB、合计 ≤16 KiB、无 NUL、`argv[0]` 非空
pub fn validate_argv(argv: &[String]) -> Result<(), &'static str> {
    if argv.is_empty() {
        return Err("argv 不能为空");
    }
    if argv.len() > MAX_ARGV_ITEMS {
        return Err("argv 项数超过 64");
    }
    let mut total = 0usize;
    for (index, item) in argv.iter().enumerate() {
        if item.len() > MAX_ARGV_ITEM_BYTES {
            return Err("argv 单项超过 4 KiB");
        }
        if item.contains('\0') {
            return Err("argv 不得包含 NUL");
        }
        if index == 0 && item.is_empty() {
            return Err("argv[0] 不能为空");
        }
        total = total.saturating_add(item.len());
        if total > MAX_ARGV_TOTAL_BYTES {
            return Err("argv 合计超过 16 KiB");
        }
    }
    Ok(())
}

/// 生效超时：缺省 30000；显式值必须在 `1..=300000`
pub fn effective_command_timeout_ms(timeout_ms: Option<u32>) -> Result<u32, &'static str> {
    match timeout_ms {
        None => Ok(DEFAULT_COMMAND_TIMEOUT_MS),
        Some(value) if (MIN_COMMAND_TIMEOUT_MS..=MAX_COMMAND_TIMEOUT_MS).contains(&value) => {
            Ok(value)
        }
        Some(_) => Err("timeout_ms 必须在 1..=300000"),
    }
}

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
    /// 客户端声明支持的能力名（缺省 = 不支持；未知能力名忽略）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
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
    /// 协商后的能力名（服务端支持集 ∩ 客户端声明；缺省 = 不支持任何能力）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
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

/// `Command`：服务端向客户端提交一条命令（type 10）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Command {
    /// `command_logs.id`，全局唯一递增；客户端原样回传
    pub id: u64,
    /// argv 字符串数组，直接 exec 不经 shell
    pub argv: Vec<String>,
    /// 超时毫秒；缺省 30000，合法 `1..=300000`
    #[serde(default = "default_command_timeout_ms")]
    pub timeout_ms: u32,
    /// 服务端墙钟毫秒，仅展示/审计；客户端不据此计时
    pub issued_at: i64,
}

fn default_command_timeout_ms() -> u32 {
    DEFAULT_COMMAND_TIMEOUT_MS
}

/// `CommandAccepted`：客户端校验通过、决定开始执行（type 11）
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CommandAccepted {
    pub id: u64,
}

/// `CommandResult.status` 取值
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Ok,
    Failed,
    Rejected,
    Timeout,
}

impl CommandStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Timeout => "timeout",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "ok" => Self::Ok,
            "failed" => Self::Failed,
            "rejected" => Self::Rejected,
            "timeout" => Self::Timeout,
            _ => return None,
        })
    }
}

/// `rejected` 原因（`CommandResult.reason`）
pub mod reject_reason {
    pub const INSECURE: &str = "insecure";
    pub const DISABLED: &str = "disabled";
    pub const BUSY: &str = "busy";
    pub const INVALID_ARGS: &str = "invalid_args";
    pub const UNKNOWN_BUILTIN: &str = "unknown_builtin";
    pub const NOT_ALLOWED: &str = "not_allowed";

    pub const ALL: [&str; 6] = [
        INSECURE,
        DISABLED,
        BUSY,
        INVALID_ARGS,
        UNKNOWN_BUILTIN,
        NOT_ALLOWED,
    ];
}

/// `failed` 原因（`CommandResult.reason`）
pub mod fail_reason {
    pub const SPAWN_FAILED: &str = "spawn_failed";
    pub const WAIT_FAILED: &str = "wait_failed";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const PERMISSION_DENIED: &str = "permission_denied";
    pub const INTERNAL: &str = "internal";

    pub const ALL: [&str; 5] = [
        SPAWN_FAILED,
        WAIT_FAILED,
        UNSUPPORTED,
        PERMISSION_DENIED,
        INTERNAL,
    ];
}

/// `CommandResult`：命令终态（type 12）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    pub id: u64,
    pub status: CommandStatus,
    pub duration_ms: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_bytes: u64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl CommandResult {
    /// 构造一条 `rejected`（duration_ms = 0，无输出）
    pub fn rejected(id: u64, reason: &str) -> Self {
        Self {
            id,
            status: CommandStatus::Rejected,
            duration_ms: 0,
            stdout_bytes: 0,
            stderr_bytes: 0,
            reason: Some(reason.to_string()),
            exit_code: None,
            signal: None,
            stdout: None,
            stderr: None,
            truncated: false,
            omitted_bytes: 0,
        }
    }

    /// 校验状态 / 原因 / 字段组合是否合法（两端共用，防止越界枚举混入）
    pub fn validate(&self) -> Result<(), String> {
        match self.status {
            CommandStatus::Rejected => {
                let Some(reason) = self.reason.as_deref() else {
                    return Err("rejected 必须带 reason".to_string());
                };
                if !reject_reason::ALL.contains(&reason) {
                    return Err(format!("未知 rejected reason: {reason}"));
                }
                if self.duration_ms != 0 {
                    return Err("rejected 的 duration_ms 必须为 0".to_string());
                }
                if self.exit_code.is_some() || self.signal.is_some() {
                    return Err("rejected 不得带 exit_code / signal".to_string());
                }
                if self.stdout.is_some() || self.stderr.is_some() {
                    return Err("rejected 不得带输出".to_string());
                }
            }
            CommandStatus::Ok => {
                if self.reason.is_some() {
                    return Err("ok 不得带 reason".to_string());
                }
                if self.signal.is_some() {
                    return Err("ok 不得带 signal".to_string());
                }
                if self.exit_code.is_some_and(|code| code != 0) {
                    return Err("ok 的 exit_code 只能为 0".to_string());
                }
            }
            CommandStatus::Failed => {
                if let Some(reason) = self.reason.as_deref()
                    && !fail_reason::ALL.contains(&reason)
                {
                    return Err(format!("未知 failed reason: {reason}"));
                }
                if self.exit_code.is_some() && self.signal.is_some() {
                    return Err("exit_code 与 signal 不能同时出现".to_string());
                }
            }
            CommandStatus::Timeout => {
                if self.reason.is_some() {
                    return Err("timeout 不得带 reason".to_string());
                }
                if self.exit_code.is_some() || self.signal.is_some() {
                    return Err("timeout 不得带 exit_code / signal".to_string());
                }
            }
        }
        Ok(())
    }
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
        for value in 1..=12u8 {
            let ty = MsgType::from_u8(value).unwrap();
            assert_eq!(ty.as_u8(), value);
        }
        assert_eq!(MsgType::from_u8(0), None);
        assert_eq!(MsgType::from_u8(13), None);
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
            caps: Vec::new(),
        };
        let json = serde_json::to_string(&hello).unwrap();
        assert!(!json.contains("\"name\""), "None 字段不应序列化: {json}");
        assert!(!json.contains("\"caps\""), "空 caps 不应序列化: {json}");
        let back: Hello = serde_json::from_str(&json).unwrap();
        assert_eq!(back.token, "abc");
        assert_eq!(back.hostname.as_deref(), Some("devbox"));
        assert!(back.caps.is_empty());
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
            caps: vec![CAP_COMMAND_V1.to_string()],
            ..old_ack
        };
        let json = serde_json::to_string(&ack).unwrap();
        assert!(json.contains("\"max_sessions\":2"), "{json}");
        assert!(json.contains("\"caps\":[\"command.v1\"]"), "{json}");
        let back: HelloAck = serde_json::from_str(&json).unwrap();
        assert_eq!(back.max_sessions, 2);
        assert_eq!(back.caps, vec![CAP_COMMAND_V1.to_string()]);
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

    #[test]
    fn caps_negotiation_is_intersection_and_ignores_unknown() {
        assert!(negotiate_caps(&[]).is_empty());
        assert!(negotiate_caps(&["future.v9".to_string()]).is_empty());
        assert_eq!(
            negotiate_caps(&["command.v1".to_string(), "future.v9".to_string()]),
            vec![CAP_COMMAND_V1.to_string()]
        );
        assert!(has_cap(&[CAP_COMMAND_V1.to_string()], CAP_COMMAND_V1));
        assert!(!has_cap(&[], CAP_COMMAND_V1));
    }

    #[test]
    fn command_messages_roundtrip_and_defaults() {
        let cmd: Command =
            serde_json::from_str(r#"{"id":7,"argv":["/bin/echo","hi"],"issued_at":1700000000000}"#)
                .unwrap();
        assert_eq!(cmd.timeout_ms, DEFAULT_COMMAND_TIMEOUT_MS);
        let json = serde_json::to_string(&cmd).unwrap();
        let back: Command = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, 7);
        assert_eq!(back.argv, vec!["/bin/echo", "hi"]);
        assert_eq!(back.timeout_ms, 30_000);

        let accepted = CommandAccepted { id: 7 };
        let back: CommandAccepted =
            serde_json::from_str(&serde_json::to_string(&accepted).unwrap()).unwrap();
        assert_eq!(back.id, 7);

        let result = CommandResult {
            id: 7,
            status: CommandStatus::Ok,
            duration_ms: 12,
            stdout_bytes: 3,
            stderr_bytes: 0,
            reason: None,
            exit_code: Some(0),
            signal: None,
            stdout: Some("hi\n".to_string()),
            stderr: None,
            truncated: false,
            omitted_bytes: 0,
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("truncated"), "false 应省略: {json}");
        assert!(!json.contains("omitted_bytes"), "0 应省略: {json}");
        assert!(!json.contains("\"stderr\":"), "None 应省略: {json}");
        let back: CommandResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back, result);
        assert!(result.validate().is_ok());
    }

    #[test]
    fn command_result_validation_rejects_illegal_combinations() {
        let mut rejected = CommandResult::rejected(1, reject_reason::DISABLED);
        assert!(rejected.validate().is_ok());
        rejected.duration_ms = 1;
        assert!(rejected.validate().is_err());

        let mut rejected = CommandResult::rejected(1, "not_a_reason");
        rejected.reason = Some("not_a_reason".to_string());
        assert!(rejected.validate().is_err());

        let mut ok = CommandResult {
            id: 1,
            status: CommandStatus::Ok,
            duration_ms: 1,
            stdout_bytes: 0,
            stderr_bytes: 0,
            reason: None,
            exit_code: Some(0),
            signal: None,
            stdout: None,
            stderr: None,
            truncated: false,
            omitted_bytes: 0,
        };
        assert!(ok.validate().is_ok());
        ok.exit_code = Some(3);
        assert!(ok.validate().is_err());

        let timeout = CommandResult {
            status: CommandStatus::Timeout,
            exit_code: None,
            signal: None,
            ..ok.clone()
        };
        assert!(timeout.validate().is_ok());
    }

    #[test]
    fn argv_validation_covers_bounds_and_nul() {
        assert!(validate_argv(&[]).is_err());
        assert!(
            validate_argv(&["".to_string()]).is_err(),
            "argv[0] 不能为空"
        );
        assert!(validate_argv(&["echo".to_string(), String::new()]).is_ok());
        assert!(validate_argv(&["a".to_string(), "b\0c".to_string()]).is_err());
        let too_many = vec!["x".to_string(); MAX_ARGV_ITEMS + 1];
        assert!(validate_argv(&too_many).is_err());
        let too_long = vec!["x".repeat(MAX_ARGV_ITEM_BYTES + 1)];
        assert!(validate_argv(&too_long).is_err());
        let total: Vec<String> = (0..5).map(|_| "x".repeat(MAX_ARGV_ITEM_BYTES)).collect();
        assert!(validate_argv(&total).is_err());
        assert_eq!(effective_command_timeout_ms(None), Ok(30_000));
        assert_eq!(effective_command_timeout_ms(Some(1)), Ok(1));
        assert_eq!(effective_command_timeout_ms(Some(300_000)), Ok(300_000));
        assert!(effective_command_timeout_ms(Some(0)).is_err());
        assert!(effective_command_timeout_ms(Some(300_001)).is_err());
    }
}
