//! 安全策略引擎（M6）。
//!
//! 三层模型（设计文档 8.2）：`preset` 基线 → `settings` 表的 `security` 键 →
//! `clients.policy_json`（单客户端覆盖，见 [`crate::client_policy`]）。
//!
//! 这里只负责「取值、合并、校验、运行时计数」，执行点分散在
//! `bridge`（握手/接入）、`tunnel`（accept/流配额）、`admin`（写入校验与审计）。
//!
//! fail2ban 与探测限流的状态机在子模块 [`abuse`]：它是「按 IP 累积的计数与封禁窗口」，
//! 与策略取值无关，单独成文件才不会让策略表被几百行滑动窗口逻辑埋掉。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::geo::CompiledRule;
use crate::store::Store;

mod abuse;

pub use abuse::AbuseGuard;

/// `settings` 表中存放策略的键
pub const SECURITY_KEY: &str = "security";

/// 策略覆盖字段清单：只列一次，生成 `SECURITY_KEYS` 与 `Patch` 的三个字段级方法
///
/// 15 个字段过去在 `SECURITY_KEYS`、`apply_to`、`merge_from`、`clear` 四处平行声明，
/// 加一个字段要改四处、漏一处就是静默失效（`apply_to` 漏了等于该覆盖永远不生效）。
/// `Patch` / `Settings` 两个结构体仍手写：它们带 serde 属性与逐字段注释，宏生成更难读；
/// 数值区间留在 `ranges()`，形状不同（只有数值字段有区间），不塞进这个宏。
macro_rules! security_overrides {
    ($($field:ident),+ $(,)?) => {
        /// `PATCH /api/security` 可接受的字段（未知字段直接 400）
        pub const SECURITY_KEYS: &[&str] = &["preset", $(stringify!($field)),+];

        impl Patch {
            /// 应用到基线（字段级覆盖）
            pub fn apply_to(&self, mut settings: Settings) -> Settings {
                $(if let Some(value) = self.$field.as_ref() {
                    settings.$field = value.clone();
                })+
                settings
            }

            /// 合并一份新提交的覆盖：`None` 表示沿用旧值
            ///
            /// 鉴权/策略校验必须针对「合并后的生效值」。抽成类型化合并而不是在 handler 里
            /// 走 JSON Value，是为了让合并结果可以被单测直接钉住。
            pub fn merge_from(&mut self, incoming: &Patch) {
                if let Some(value) = incoming.preset {
                    self.preset = Some(value);
                }
                $(if let Some(value) = incoming.$field.as_ref() {
                    self.$field = Some(value.clone());
                })+
            }

            /// 清除单个覆盖项，让它回落到预设基线
            ///
            /// 返回 `false` 表示这个键不可清除（未知键或 `preset` 本身）。
            /// 「恢复继承」必须能真的删掉覆盖值：只把值改成与当前基线相同，
            /// 会在下次切换预设时继续把旧值钉住，正是管理面最容易误判的地方。
            pub fn clear(&mut self, key: &str) -> bool {
                match key {
                    $(stringify!($field) => {
                        self.$field = None;
                        true
                    })+
                    _ => false,
                }
            }
        }
    };
}

/// 校验失败的字段（管理面据此返回 422 并指出字段）
#[derive(Debug, Clone)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

impl FieldError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for FieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// 安全预设
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Strict,
    Balanced,
    Compat,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Balanced => "balanced",
            Self::Compat => "compat",
        }
    }

    /// 预设基线（设计文档 8.4）
    pub fn baseline(self) -> Settings {
        match self {
            Self::Strict => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 1024,
                max_conns_global: 4096,
                max_conns_per_ip: 128,
                accept_rate_per_tunnel: 200,
                ip_allowlist_enabled: true,
                token_ttl_days: 30,
                token_grace_hours: 24,
                enroll_ttl_hours: 72,
                fail_window_secs: 60,
                fail_threshold: 3,
                block_secs: 600,
                decoy_response: Decoy::Nginx404,
                probe_rate_per_min: 60,
                // 来源国家名单的基线一律为空：预设是容量/限流口径，国家是来源口径
                allow_countries: String::new(),
                deny_countries: String::new(),
            },
            Self::Balanced => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 4096,
                max_conns_global: 4096,
                max_conns_per_ip: 128,
                accept_rate_per_tunnel: 200,
                ip_allowlist_enabled: false,
                token_ttl_days: 0,
                token_grace_hours: 24,
                enroll_ttl_hours: 0,
                fail_window_secs: 60,
                fail_threshold: 5,
                block_secs: 600,
                decoy_response: Decoy::Nginx404,
                probe_rate_per_min: 60,
                // 来源国家名单的基线一律为空：预设是容量/限流口径，国家是来源口径
                allow_countries: String::new(),
                deny_countries: String::new(),
            },
            Self::Compat => Settings {
                max_clients: 500,
                max_tunnels_per_client: 64,
                max_streams_per_client: 8192,
                max_conns_global: 8192,
                max_conns_per_ip: 256,
                accept_rate_per_tunnel: 0,
                ip_allowlist_enabled: false,
                token_ttl_days: 0,
                token_grace_hours: 24,
                enroll_ttl_hours: 0,
                fail_window_secs: 60,
                fail_threshold: 10,
                block_secs: 600,
                decoy_response: Decoy::Unauthorized,
                probe_rate_per_min: 0,
                allow_countries: String::new(),
                deny_countries: String::new(),
            },
        }
    }

    /// 该预设下是否只允许加密承载
    pub fn requires_secure_carrier(self) -> bool {
        matches!(self, Self::Strict)
    }

    /// 数据面 TLS 最低版本（05 册 §8.4）：strict / balanced 只收 TLS 1.3，compat 允许 1.2
    ///
    /// 由预设固定，不提供单独覆盖：收紧方向与 `requires_secure_carrier` 一致，
    /// 切换预设时由管理面重建接入点 TLS 接收器（新连接生效）。
    pub fn tls_min_version(self) -> frl_transport::tls::TlsMinVersion {
        match self {
            Self::Strict | Self::Balanced => frl_transport::tls::TlsMinVersion::Tls13,
            Self::Compat => frl_transport::tls::TlsMinVersion::Tls12,
        }
    }
}

/// 未通过鉴权时的伪装响应（设计文档 8.7）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decoy {
    /// 假的 nginx 404
    Nginx404,
    /// 直接断开
    Close,
    /// 401 Unauthorized
    Unauthorized,
}

impl Decoy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nginx404 => "nginx404",
            Self::Close => "close",
            Self::Unauthorized => "unauthorized",
        }
    }
}

/// 生效的安全参数（不含 TOML 才能改的两项）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Settings {
    pub max_clients: u32,
    pub max_tunnels_per_client: u32,
    pub max_streams_per_client: u32,
    pub max_conns_global: u32,
    pub max_conns_per_ip: u32,
    /// 每隧道每秒新建连接上限，0 = 不限
    pub accept_rate_per_tunnel: u32,
    /// true 时未配置 IP 白名单的客户端拒绝接入
    pub ip_allowlist_enabled: bool,
    /// 新建客户端未显式指定时的凭据有效期，0 = 不限
    pub token_ttl_days: u32,
    pub token_grace_hours: u32,
    /// 新建客户端未显式指定时的首次接入截止，0 = 不限
    pub enroll_ttl_hours: u32,
    pub fail_window_secs: u32,
    /// 0 = 关闭 fail2ban
    pub fail_threshold: u32,
    pub block_secs: u32,
    pub decoy_response: Decoy,
    /// 每个 IP 每分钟允许的探测（未完成鉴权的建连）次数，0 = 关闭
    pub probe_rate_per_min: u32,
    /// 全局允许来源国家（ISO 3166-1 两位码，逗号分隔）；空 = 不限
    ///
    /// 与隧道同名字段**逐字同构**，但语义是「下限」：合成规则 = deny 并集 + allow 交集，
    /// 隧道只能收窄、永远不能放宽（见 `docs/implementation-plan/13-global-geo-acl.md`）。
    pub allow_countries: String,
    /// 全局拒绝来源国家；空 = 不限。`deny` 优先于两侧的 allow
    pub deny_countries: String,
}

/// 局部覆盖（DB 存的就是它的 JSON；`None` 表示沿用基线）
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Patch {
    pub preset: Option<Preset>,
    pub max_clients: Option<u32>,
    pub max_tunnels_per_client: Option<u32>,
    pub max_streams_per_client: Option<u32>,
    pub max_conns_global: Option<u32>,
    pub max_conns_per_ip: Option<u32>,
    pub accept_rate_per_tunnel: Option<u32>,
    pub ip_allowlist_enabled: Option<bool>,
    pub token_ttl_days: Option<u32>,
    pub token_grace_hours: Option<u32>,
    pub enroll_ttl_hours: Option<u32>,
    pub fail_window_secs: Option<u32>,
    pub fail_threshold: Option<u32>,
    pub block_secs: Option<u32>,
    pub decoy_response: Option<Decoy>,
    pub probe_rate_per_min: Option<u32>,
    pub allow_countries: Option<String>,
    pub deny_countries: Option<String>,
}

security_overrides!(
    max_clients,
    max_tunnels_per_client,
    max_streams_per_client,
    max_conns_global,
    max_conns_per_ip,
    accept_rate_per_tunnel,
    ip_allowlist_enabled,
    token_ttl_days,
    token_grace_hours,
    enroll_ttl_hours,
    fail_window_secs,
    fail_threshold,
    block_secs,
    decoy_response,
    probe_rate_per_min,
    allow_countries,
    deny_countries,
);

/// 生效配置（含 TOML 项，供 UI 展示「哪些改不了」）
#[derive(Debug, Clone)]
pub struct Loaded {
    pub preset: Preset,
    pub settings: Settings,
    /// 显式覆盖项（`None` 表示该项继承预设基线）
    pub overrides: Patch,
    /// 只能在 TOML 改；这里只读
    pub allow_insecure: bool,
    /// 只能在 TOML 改；这里只读
    pub allow_plaintext_token: bool,
}

impl Loaded {
    /// `GET /api/security` 的响应体
    pub fn to_json(&self) -> serde_json::Value {
        // 只回非空覆盖项：16 个字段里通常只有一两个被改过，
        // 把 null 也发出去会让 UI 分不清「没改」和「显式清空」。
        let mut overrides = serde_json::to_value(&self.overrides).unwrap_or(Value::Null);
        if let Some(map) = overrides.as_object_mut() {
            map.retain(|key, value| key != "preset" && !value.is_null());
        }
        // 非空覆盖项的键名清单（additive）：SDUI 的「清除全部覆盖」动作要把它原样
        // 发回 `reset`——内核表达式读不出对象键名，服务端必须替它列好。
        let override_keys: Vec<&str> = overrides
            .as_object()
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        serde_json::json!({
            "preset": self.preset.as_str(),
            "effective": self.settings,
            "baseline": self.preset.baseline(),
            // 三档基线全给：管理面要能在切换前预览「切到 strict 后哪些值会变」
            "presets": {
                Preset::Strict.as_str(): Preset::Strict.baseline(),
                Preset::Balanced.as_str(): Preset::Balanced.baseline(),
                Preset::Compat.as_str(): Preset::Compat.baseline(),
            },
            "overrides": overrides,
            "override_keys": override_keys,
            "allow_insecure": self.allow_insecure,
            "allow_plaintext_token": self.allow_plaintext_token,
            "secure_carriers_only": self.preset.requires_secure_carrier(),
            "tls_min_version": self.preset.tls_min_version().as_str(),
            "readonly_from_toml": [
                "allow_insecure",
                "allow_plaintext_token",
            ],
        })
    }
}

/// 数值字段的取值范围（`PATCH` 与 DB 读取共用）
fn ranges(field: &'static str) -> (u32, u32) {
    match field {
        "max_clients" => (1, 100_000),
        "max_tunnels_per_client" => (1, 65_535),
        "max_streams_per_client" => (1, 65_535),
        "max_conns_global" => (1, 1_000_000),
        "max_conns_per_ip" => (1, 65_535),
        "accept_rate_per_tunnel" => (0, 100_000),
        "token_ttl_days" => (0, 3_650),
        "token_grace_hours" => (0, 720),
        "enroll_ttl_hours" => (0, 8_760),
        "fail_window_secs" => (1, 3_600),
        "fail_threshold" => (0, 1_000),
        "block_secs" => (1, 86_400),
        "probe_rate_per_min" => (0, 100_000),
        _ => (0, u32::MAX),
    }
}

/// 数值字段清单（`SECURITY_KEYS` 的子集）：SDUI 表单用 `input-text` 承载数值，
/// 提交的是字符串；这里的顺序与 `Patch` 字段一一对应。
const UI_NUMBER_KEYS: &[&str] = &[
    "max_clients",
    "max_tunnels_per_client",
    "max_streams_per_client",
    "max_conns_global",
    "max_conns_per_ip",
    "accept_rate_per_tunnel",
    "token_ttl_days",
    "token_grace_hours",
    "enroll_ttl_hours",
    "fail_window_secs",
    "fail_threshold",
    "block_secs",
    "probe_rate_per_min",
];

/// SDUI 全量提交的归一化（`PATCH /api/security` 专用，16-ui-sdui.md §16）。
///
/// 内核表单没有「只提交改动项」的能力：策略页一次提交全部字段。直接落库会把每个字段
/// 都钉成显式覆盖，切换预设后它们永远不跟随新基线。两处归一遵循同一语义
/// （「改回与基线相同的值时回到继承」）：
///
/// 1. `input-text` 提交的字符串数字转回 JSON 数字；空串视为未提交（数值没有「清空」
///    语义，基线总有值）。
/// 2. 与生效预设基线相同的值从请求体摘掉、并入 `reset`——「改回基线值」回到继承，
///    已存的覆盖被移除而不是被钉死。国家名单不参与：它是字符串且「清空」必须显式
///    发空串，摘掉会让覆盖清不掉。
///
/// `reset` 是请求体里显式给的恢复清单，返回值是并入自动恢复项后的完整清单。
pub fn normalize_ui_patch(
    body: &mut serde_json::Value,
    fallback: Preset,
    mut reset: Vec<String>,
) -> Vec<String> {
    let Some(map) = body.as_object_mut() else {
        return reset;
    };
    for key in UI_NUMBER_KEYS {
        let Some(Value::String(text)) = map.get(*key) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            map.remove(*key);
        } else if let Ok(number) = text.parse::<u64>() {
            map.insert((*key).to_string(), Value::from(number));
        }
    }
    let preset = map
        .get("preset")
        .and_then(|value| serde_json::from_value::<Preset>(value.clone()).ok())
        .unwrap_or(fallback);
    let baseline = serde_json::to_value(preset.baseline()).expect("预设基线一定能序列化");
    for key in UI_NUMBER_KEYS
        .iter()
        .copied()
        .chain(["ip_allowlist_enabled", "decoy_response"])
    {
        let matches_baseline = map
            .get(key)
            .is_some_and(|value| baseline.get(key) == Some(value));
        if matches_baseline {
            map.remove(key);
            if !reset.iter().any(|item| item == key) {
                reset.push(key.to_string());
            }
        }
    }
    reset
}

impl Settings {
    /// 数值与组合校验；返回第一个错误
    pub fn validate(&self) -> std::result::Result<(), FieldError> {
        for (field, value) in [
            ("max_clients", self.max_clients),
            ("max_tunnels_per_client", self.max_tunnels_per_client),
            ("max_streams_per_client", self.max_streams_per_client),
            ("max_conns_global", self.max_conns_global),
            ("max_conns_per_ip", self.max_conns_per_ip),
            ("accept_rate_per_tunnel", self.accept_rate_per_tunnel),
            ("token_ttl_days", self.token_ttl_days),
            ("token_grace_hours", self.token_grace_hours),
            ("enroll_ttl_hours", self.enroll_ttl_hours),
            ("fail_window_secs", self.fail_window_secs),
            ("fail_threshold", self.fail_threshold),
            ("block_secs", self.block_secs),
            ("probe_rate_per_min", self.probe_rate_per_min),
        ] {
            let (min, max) = ranges(field);
            if value < min || value > max {
                return Err(FieldError::new(
                    field,
                    format!("必须在 {min}..={max}，收到 {value}"),
                ));
            }
        }
        if self.max_conns_per_ip > self.max_conns_global {
            return Err(FieldError::new(
                "max_conns_per_ip",
                format!(
                    "不能大于 max_conns_global（{} > {}）",
                    self.max_conns_per_ip, self.max_conns_global
                ),
            ));
        }
        Ok(())
    }
}

/// `strict` 下「只能收紧不能放宽」的校验（设计文档 8.2）
///
/// 只校验本次提交显式给出的字段，避免把基线差异误判成放宽。
///
/// `preset` 必须是**合并后的生效预设**（`patch.preset` 省略时取当前值）：
/// 早先只看 `patch.preset`，于是「当前已是 strict + 只提交 `ip_allowlist_enabled=false`」
/// 会直接跳过校验，把 strict 悄悄放宽。
pub fn check_strict_tightening(
    patch: &Patch,
    preset: Preset,
) -> std::result::Result<(), FieldError> {
    if preset != Preset::Strict {
        return Ok(());
    }
    let baseline = Preset::Strict.baseline();
    if patch.ip_allowlist_enabled == Some(false) {
        return Err(FieldError::new(
            "ip_allowlist_enabled",
            "strict 下不能关闭 IP 白名单",
        ));
    }
    if let Some(value) = patch.max_streams_per_client
        && value > baseline.max_streams_per_client
    {
        return Err(FieldError::new(
            "max_streams_per_client",
            format!("strict 下不能超过基线 {}", baseline.max_streams_per_client),
        ));
    }
    if let Some(value) = patch.fail_threshold
        && (value == 0 || value > baseline.fail_threshold)
    {
        return Err(FieldError::new(
            "fail_threshold",
            format!(
                "strict 下不能关闭，且不能超过基线 {}",
                baseline.fail_threshold
            ),
        ));
    }
    // 0 表示「不设有效期 / 不设首次接入截止」，在 strict 下比基线更宽松
    if let Some(value) = patch.token_ttl_days
        && (value == 0 || value > baseline.token_ttl_days)
    {
        return Err(FieldError::new(
            "token_ttl_days",
            format!("strict 下必须为 1..={} 天", baseline.token_ttl_days),
        ));
    }
    if let Some(value) = patch.enroll_ttl_hours
        && (value == 0 || value > baseline.enroll_ttl_hours)
    {
        return Err(FieldError::new(
            "enroll_ttl_hours",
            format!("strict 下必须为 1..={} 小时", baseline.enroll_ttl_hours),
        ));
    }
    if let Some(value) = patch.accept_rate_per_tunnel
        && value == 0
    {
        return Err(FieldError::new(
            "accept_rate_per_tunnel",
            "strict 下不能关闭 accept 速率限制",
        ));
    }
    if patch.probe_rate_per_min == Some(0) {
        return Err(FieldError::new(
            "probe_rate_per_min",
            "strict 下不能关闭探测限流",
        ));
    }
    Ok(())
}

/// 合并后的策略是否允许该承载（`strict` 只放行真正加密的通道）
///
/// `secure` 是这条通道**实际**是否经过 TLS（由承载协商给出），不按方式名推断：
/// 明文 HTTP Upgrade 与加密 `httpupgrade` 同名，按名字判断会放行明文连接。
pub fn carrier_allowed_by_preset(preset: Preset, secure: bool) -> bool {
    !preset.requires_secure_carrier() || secure
}

/// 从 DB 读取策略（设置项缺失或损坏时回落到 `balanced` 基线）
///
/// 一并返回**显式覆盖项**（`Patch`）：管理面要用它区分「继承基线」与「显式写死」，
/// 否则「预设切换后为什么这项没变」只能靠猜。
pub async fn load_from_db(store: &Store) -> Result<(Preset, Settings, Patch)> {
    let raw = store.setting(SECURITY_KEY).await?;
    let patch: Patch = match raw {
        Some(text) if !text.trim().is_empty() => {
            serde_json::from_str(&text).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "安全策略 JSON 解析失败，回落到 balanced 基线");
                Patch::default()
            })
        }
        _ => Patch::default(),
    };
    let preset = patch.preset.unwrap_or(Preset::Balanced);
    let settings = patch.apply_to(preset.baseline());
    // DB 里的值可能被手工改坏；范围外的字段回落基线，而不是让服务端起不来
    let settings = if settings.validate().is_err() {
        tracing::warn!("安全策略存在越界字段，已回落到预设基线");
        preset.baseline()
    } else {
        settings
    };
    Ok((preset, settings, patch))
}

/// 全局来源国家规则（带代际的持有者）
///
/// 每条隧道的 `SourcePolicy` 都缓存一份「全局 ∧ 隧道」的合成结果，靠代际判断是否需要
/// 重算：全局改一次，N 条隧道各自重编译一次，热路径只剩两次原子读。
///
/// 写入顺序是硬约束：**先写规则、再递增代际**。读侧固定「先读代际、后读规则」，
/// 这样最坏只是多重编译一次（下一次代际比对自愈），不会把旧规则永久钉在新代际上。
pub struct GlobalGeo {
    generation: AtomicU64,
    rule: RwLock<Arc<CompiledRule>>,
}

impl GlobalGeo {
    /// 未配置的默认句柄（测试，以及只有隧道级名单的部署）
    pub fn open() -> Self {
        Self {
            generation: AtomicU64::new(1),
            rule: RwLock::new(Arc::new(empty_rule())),
        }
    }

    /// 按名单构造（测试与 `Security::new` 共用同一条编译路径）
    pub fn configured(allow: &str, deny: &str) -> Self {
        let geo = Self::open();
        geo.replace(compile_rule(allow, deny));
        geo
    }

    fn from_settings(settings: &Settings) -> Self {
        Self::configured(&settings.allow_countries, &settings.deny_countries)
    }

    /// 当前代际；读侧先取它，再取 `rule()`
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 当前规则快照（拒绝路径做归属时需要）
    pub fn rule(&self) -> Arc<CompiledRule> {
        Arc::clone(&self.rule.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// 换规则并推进代际；顺序不可颠倒（读侧「先代际后规则」依赖它）
    pub(crate) fn replace(&self, rule: CompiledRule) {
        *self.rule.write().unwrap_or_else(|err| err.into_inner()) = Arc::new(rule);
        self.generation.fetch_add(1, Ordering::Release);
    }
}

/// 编译全局名单；解析失败按「拒绝一切」兜底并留一条 error
///
/// 运行期兜底而不是塞进 [`Settings::validate`]：后者失败会让 `load_from_db` 整体回落到
/// 预设基线，一个手改的错码就会把全局名单连同其它已收紧字段一起静默清空（等于放宽）。
fn compile_rule(allow: &str, deny: &str) -> CompiledRule {
    match CompiledRule::parse(allow, deny) {
        Ok(rule) => rule,
        Err(err) => {
            tracing::error!(
                allow_countries = allow,
                deny_countries = deny,
                %err,
                "全局来源国家名单无法解析，已按「拒绝所有来源」处理"
            );
            CompiledRule::deny_all()
        }
    }
}

/// 空名单的编译结果（不可能失败，避免 `open()` 里出现 `unwrap`）
fn empty_rule() -> CompiledRule {
    CompiledRule::parse("", "").unwrap_or_else(|_| CompiledRule::deny_all())
}

/// 运行时策略持有者：读多写少，热更新时整体替换
pub struct Security {
    loaded: RwLock<Arc<Loaded>>,
    /// 全局来源国家规则（与 `loaded.settings` 一起热更新）
    global_geo: GlobalGeo,
    abuse: AbuseGuard,
    /// 因封禁而拒绝的连接数
    blocked_conns: AtomicU64,
    /// 因探测限流而拒绝的连接数
    probe_limited: AtomicU64,
}

impl Security {
    pub fn new(
        preset: Preset,
        settings: Settings,
        overrides: Patch,
        allow_insecure: bool,
        plaintext: bool,
    ) -> Self {
        Self {
            global_geo: GlobalGeo::from_settings(&settings),
            loaded: RwLock::new(Arc::new(Loaded {
                preset,
                settings,
                overrides,
                allow_insecure,
                allow_plaintext_token: plaintext,
            })),
            abuse: AbuseGuard::new(),
            blocked_conns: AtomicU64::new(0),
            probe_limited: AtomicU64::new(0),
        }
    }

    pub async fn load(store: &Store, allow_insecure: bool, plaintext: bool) -> Result<Self> {
        let (preset, settings, overrides) = load_from_db(store).await?;
        Ok(Self::new(
            preset,
            settings,
            overrides,
            allow_insecure,
            plaintext,
        ))
    }

    /// 当前生效配置（克隆 Arc，热路径无锁竞争）
    pub fn current(&self) -> Arc<Loaded> {
        Arc::clone(&self.loaded.read().unwrap_or_else(|err| err.into_inner()))
    }

    /// 从 DB 重新装载（`PATCH /api/security` 之后调用）
    ///
    /// 同时清空 fail2ban 状态：管理员刚改完策略，旧封禁不应继续拦住合法客户端
    /// （否则「刚修好策略却要等 10 分钟」）。
    pub async fn reload(&self, store: &Store) -> Result<Arc<Loaded>> {
        let (preset, settings, overrides) = load_from_db(store).await?;
        let old = self.current();
        // 全局国家规则跟着 `settings` 一起换：代际 +1，各隧道在下一次判定时惰性重编译
        self.global_geo.replace(compile_rule(
            &settings.allow_countries,
            &settings.deny_countries,
        ));
        let next = Arc::new(Loaded {
            preset,
            settings,
            overrides,
            allow_insecure: old.allow_insecure,
            allow_plaintext_token: old.allow_plaintext_token,
        });
        *self.loaded.write().unwrap_or_else(|err| err.into_inner()) = Arc::clone(&next);
        self.abuse.clear();
        Ok(next)
    }

    /// 全局来源国家规则句柄（数据面判定与指标共用）
    pub fn global_geo(&self) -> &GlobalGeo {
        &self.global_geo
    }

    pub fn abuse(&self) -> &AbuseGuard {
        &self.abuse
    }

    pub fn note_blocked_conn(&self) {
        self.blocked_conns.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_probe_limited(&self) {
        self.probe_limited.fetch_add(1, Ordering::Relaxed);
    }

    pub fn blocked_conns(&self) -> u64 {
        self.blocked_conns.load(Ordering::Relaxed)
    }

    pub fn probe_limited(&self) -> u64 {
        self.probe_limited.load(Ordering::Relaxed)
    }

    /// 已封禁的 IP 数量（指标用）
    pub fn blocked_ips(&self) -> usize {
        self.abuse.blocked_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_baselines_are_valid() {
        for preset in [Preset::Strict, Preset::Balanced, Preset::Compat] {
            preset.baseline().validate().unwrap();
        }
    }

    #[test]
    fn patch_overrides_only_given_fields() {
        let patch: Patch = serde_json::from_str(r#"{"max_streams_per_client":128}"#).unwrap();
        let settings = patch.apply_to(Preset::Balanced.baseline());
        assert_eq!(settings.max_streams_per_client, 128);
        // 未给出的字段保持基线
        assert_eq!(
            settings.max_conns_per_ip,
            Preset::Balanced.baseline().max_conns_per_ip
        );
    }

    #[test]
    fn clear_drops_override_back_to_baseline() {
        let mut patch: Patch =
            serde_json::from_str(r#"{"preset":"balanced","max_clients":12,"fail_threshold":9}"#)
                .unwrap();
        assert!(patch.clear("max_clients"));
        assert_eq!(patch.max_clients, None);
        // 未清除的项保持原值
        assert_eq!(patch.fail_threshold, Some(9));
        // preset 与未知键不可清除
        assert!(!patch.clear("preset"));
        assert!(!patch.clear("nope"));
        // 清空后应用基线：max_clients 回到 balanced 的值
        let settings = patch.apply_to(Preset::Balanced.baseline());
        assert_eq!(
            settings.max_clients,
            Preset::Balanced.baseline().max_clients
        );
    }

    #[test]
    fn api_payload_exposes_overrides_and_all_presets() {
        let patch = Patch {
            max_conns_per_ip: Some(9),
            ..Patch::default()
        };
        let loaded = Loaded {
            preset: Preset::Compat,
            settings: patch.apply_to(Preset::Compat.baseline()),
            overrides: patch,
            allow_insecure: false,
            allow_plaintext_token: false,
        };
        let json = loaded.to_json();
        // 覆盖项只带真正改过的那一个字段（不含 null / preset）
        assert_eq!(json["overrides"]["max_conns_per_ip"], 9);
        assert!(json["overrides"].get("max_clients").is_none());
        assert!(json["overrides"].get("preset").is_none());
        // 三档基线齐备，UI 才能做切换预览
        for preset in ["strict", "balanced", "compat"] {
            assert!(
                json["presets"][preset]["max_streams_per_client"].is_number(),
                "缺少预设 {preset} 的基线"
            );
        }
    }

    #[test]
    fn strict_rejects_loosening() {
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","max_streams_per_client":99999}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());

        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","ip_allowlist_enabled":false}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());

        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","max_streams_per_client":512}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_ok());

        // 0 表示「不设上限 / 不设有效期」，在 strict 下属于放宽
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","fail_threshold":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","token_ttl_days":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        let patch: Patch =
            serde_json::from_str(r#"{"preset":"strict","enroll_ttl_hours":0}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
    }

    /// 省略 `preset` 时必须按「当前生效预设立 strict」校验，不能借此放宽
    #[test]
    fn strict_scope_applies_when_preset_omitted() {
        let patch: Patch = serde_json::from_str(r#"{"ip_allowlist_enabled":false}"#).unwrap();
        assert!(check_strict_tightening(&patch, Preset::Strict).is_err());
        // 同一份 patch 在非 strict 下允许
        assert!(check_strict_tightening(&patch, Preset::Balanced).is_ok());
    }

    /// 回归：strict 校验必须针对「合并后的生效值」。
    ///
    /// 早先只校验本次提交的 patch，库里已有的放宽值（如 `ip_allowlist_enabled=false`）
    /// 在切换 strict 后会继续生效，等于用 `{"preset":"strict"}` 绕过了收紧校验。
    #[test]
    fn strict_checks_the_merged_effective_patch() {
        let stored: Patch =
            serde_json::from_str(r#"{"max_streams_per_client":8192,"ip_allowlist_enabled":false}"#)
                .unwrap();
        let incoming: Patch = serde_json::from_str(r#"{"preset":"strict"}"#).unwrap();
        let mut merged = stored.clone();
        merged.merge_from(&incoming);
        merged.preset = Some(Preset::Strict);
        assert!(
            check_strict_tightening(&merged, Preset::Strict).is_err(),
            "切换 strict 时，历史放宽值必须被拦下"
        );

        // 在同一次提交里显式收紧后应放行
        let incoming: Patch = serde_json::from_str(
            r#"{"preset":"strict","max_streams_per_client":512,"ip_allowlist_enabled":true}"#,
        )
        .unwrap();
        let mut merged = stored;
        merged.merge_from(&incoming);
        merged.preset = Some(Preset::Strict);
        assert!(check_strict_tightening(&merged, Preset::Strict).is_ok());
    }

    #[test]
    fn strict_only_allows_secure_carriers() {
        // 参数是「通道实际是否加密」，与方式名无关：明文 httpupgrade 与加密同名
        assert!(!carrier_allowed_by_preset(Preset::Strict, false));
        assert!(carrier_allowed_by_preset(Preset::Strict, true));
        assert!(carrier_allowed_by_preset(Preset::Balanced, false));
        // TLS 最低版本按预设收紧：strict / balanced 仅 1.3，compat 放宽到 1.2
        assert_eq!(Preset::Strict.tls_min_version().as_str(), "1.3");
        assert_eq!(Preset::Balanced.tls_min_version().as_str(), "1.3");
        assert_eq!(Preset::Compat.tls_min_version().as_str(), "1.2");
    }

    #[test]
    fn out_of_range_settings_are_rejected() {
        let mut settings = Preset::Balanced.baseline();
        settings.max_conns_per_ip = 99_999;
        assert!(settings.validate().is_err());
        settings.max_conns_per_ip = 64;
        settings.max_conns_global = 32;
        assert!(settings.validate().is_err());
    }

    /// 回归：字段清单必须与 `Patch` / `Settings` 的实际字段对得上
    ///
    /// 清单由 `security_overrides!` 生成，两个结构体却是手写的：加字段时忘了补进清单，
    /// 后果是静默的——管理面 PATCH 会 400（白名单不含它），`apply_to` 漏掉则等于该覆盖
    /// 永远不生效。`Patch` 没有 `skip_serializing_if`，默认值的 JSON 键就是全部字段名。
    #[test]
    fn security_keys_cover_every_patch_and_settings_field() {
        let json = serde_json::to_value(Patch::default()).unwrap();
        let mut fields: Vec<&str> = json
            .as_object()
            .expect("Patch 序列化成对象")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        let mut declared: Vec<&str> = SECURITY_KEYS.to_vec();
        declared.sort_unstable();
        assert_eq!(
            fields, declared,
            "SECURITY_KEYS 必须与 Patch 的字段一一对应"
        );

        // `Settings` 的每个字段都必须能被覆盖，否则「显式覆盖」与「继承基线」无从谈起
        let settings = serde_json::to_value(Preset::Balanced.baseline()).unwrap();
        for key in settings.as_object().expect("Settings 序列化成对象").keys() {
            assert!(
                SECURITY_KEYS.contains(&key.as_str()),
                "Settings 字段 {key} 不在覆盖清单里"
            );
        }
    }

    /// 全局国家规则随 `Security` 构造载入，并在重载时推进代际
    #[test]
    fn global_geo_tracks_settings_and_generation() {
        let settings = Settings {
            allow_countries: "cn,hk".to_string(),
            deny_countries: String::new(),
            ..Preset::Balanced.baseline()
        };
        let security = Security::new(Preset::Balanced, settings, Patch::default(), false, false);
        let geo = security.global_geo();
        let first = geo.generation();
        let code = crate::geo::Class::Country(crate::geo::Country::parse("CN").unwrap());
        assert!(geo.rule().decide(code), "CN 应在允许名单内");

        geo.replace(crate::geo::CompiledRule::parse("", "CN").unwrap());
        assert_eq!(geo.generation(), first + 1, "换规则必须推进代际");
        assert!(!geo.rule().decide(code), "CN 现在在拒绝名单内");
    }

    /// 非法名单不能让服务端起不来，也不能放宽：编译失败按「拒绝一切」兜底
    #[test]
    fn broken_global_list_falls_closed() {
        let settings = Settings {
            allow_countries: "China".to_string(),
            ..Preset::Balanced.baseline()
        };
        let security = Security::new(Preset::Balanced, settings, Patch::default(), false, false);
        let geo = security.global_geo();
        assert!(!geo.rule().is_open(), "非法名单不能被当成「未启用」");
        assert!(!geo.rule().decide(crate::geo::Class::Unknown));
    }

    /// SDUI 表单提交 `input-text` 的字符串数字：必须转回 JSON 数字才能反序列化成 `Patch`
    #[test]
    fn normalize_converts_string_numbers_and_drops_empty_ones() {
        let mut body = serde_json::json!({
            "max_clients": "123",
            "fail_threshold": "",
            "decoy_response": "unauthorized",
        });
        let reset = normalize_ui_patch(&mut body, Preset::Balanced, Vec::new());
        assert_eq!(body["max_clients"], serde_json::json!(123));
        assert!(body.get("fail_threshold").is_none(), "空串 = 未提交");
        assert_eq!(body["decoy_response"], serde_json::json!("unauthorized"));
        assert_eq!(reset, Vec::<String>::new(), "空串不算恢复继承");
    }

    /// 等于基线的值自动并入 reset（「改回基线值 = 回到继承」）；
    /// 国家名单是例外——「清空」必须显式发空串，摘掉会让覆盖清不掉
    #[test]
    fn normalize_sends_baseline_equal_values_back_to_inherit() {
        let strict = Preset::Strict.baseline();
        let mut body = serde_json::json!({
            "preset": "strict",
            "max_streams_per_client": strict.max_streams_per_client,
            "ip_allowlist_enabled": strict.ip_allowlist_enabled,
            "decoy_response": strict.decoy_response.as_str(),
            "allow_countries": "",
            "deny_countries": "RU",
        });
        let reset = normalize_ui_patch(&mut body, Preset::Balanced, vec!["fail_threshold".into()]);
        assert!(body.get("max_streams_per_client").is_none());
        assert!(body.get("ip_allowlist_enabled").is_none());
        assert!(body.get("decoy_response").is_none());
        assert_eq!(body["allow_countries"], serde_json::json!(""));
        assert_eq!(body["deny_countries"], serde_json::json!("RU"));
        // 请求体里显式给的 reset 与自动恢复项合并且去重；preset 留在请求体里
        assert_eq!(
            reset,
            vec![
                "fail_threshold".to_string(),
                "max_streams_per_client".to_string(),
                "ip_allowlist_enabled".to_string(),
                "decoy_response".to_string(),
            ]
        );
        assert_eq!(body["preset"], serde_json::json!("strict"));
        // fallback：请求体没带 preset 时用当前预设
        let mut body = serde_json::json!({ "max_clients": Preset::Compat.baseline().max_clients });
        let reset = normalize_ui_patch(&mut body, Preset::Compat, Vec::new());
        assert!(body.get("max_clients").is_none());
        assert_eq!(reset, vec!["max_clients".to_string()]);
    }

    /// 与基线不同的值原样保留（不被归一化吃掉）
    #[test]
    fn normalize_keeps_values_that_differ_from_baseline() {
        let mut body = serde_json::json!({ "max_clients": "499", "ip_allowlist_enabled": true });
        let reset = normalize_ui_patch(&mut body, Preset::Balanced, Vec::new());
        assert_eq!(body["max_clients"], serde_json::json!(499));
        assert_eq!(body["ip_allowlist_enabled"], serde_json::json!(true));
        assert_eq!(reset, Vec::<String>::new());
    }

    /// `UI_NUMBER_KEYS` 是手工清单：策略字段增减时漏改它，新字段就会静默绕过归一化
    /// （字符串数字直接 422、或钉成覆盖）。这里用 `SECURITY_KEYS` 兜住全集。
    #[test]
    fn ui_number_keys_partition_security_keys() {
        let mut covered: Vec<&str> = UI_NUMBER_KEYS
            .iter()
            .copied()
            .chain([
                "ip_allowlist_enabled",
                "decoy_response",
                "allow_countries",
                "deny_countries",
            ])
            .collect();
        covered.push("preset");
        let mut uncovered: Vec<&str> = SECURITY_KEYS
            .iter()
            .copied()
            .filter(|key| !covered.contains(key))
            .collect();
        let mut extra: Vec<&str> = covered
            .iter()
            .copied()
            .filter(|key| !SECURITY_KEYS.contains(key))
            .collect();
        uncovered.sort_unstable();
        extra.sort_unstable();
        assert!(
            uncovered.is_empty() && extra.is_empty(),
            "UI_NUMBER_KEYS 与 SECURITY_KEYS 脱节：漏了 {uncovered:?}，多出 {extra:?}"
        );
        let mut all = covered.clone();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), covered.len(), "covered 清单自身有重复");
    }
}
