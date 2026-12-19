//! 自动化 API 令牌（F4）：纯数据层——令牌格式、哈希与 scope 集合。
//!
//! 只管字符串与枚举，不碰数据库与 HTTP（仓储在 `store/api_tokens.rs`，Bearer
//! 中间件与 v1 路由在 `admin/api_tokens.rs`）。这样 CLI（`frl api-token`）、
//! Web 管理接口与 v1 鉴权共用同一份格式定义。
//!
//! 硬规则（20 册 D7）：令牌**只存哈希**（SHA-256，不加盐、不用 Argon2、不存明文），
//! 明文只在创建时出现一次。

use sha2::{Digest, Sha256};

/// 令牌前缀：便于在日志/配置里一眼识别这是 API 令牌（不是接入码、不是会话 Cookie）
pub const TOKEN_PREFIX: &str = "frl_api_";
/// 随机部分长度：32 字节 base64url 无填充 = 43 字符
const SECRET_LEN: usize = 43;
/// 令牌总长度
pub const TOKEN_LEN: usize = TOKEN_PREFIX.len() + SECRET_LEN;

/// 默认有效期：90 天（20 册 D11）
pub const DEFAULT_EXPIRES_DAYS: i64 = 90;
/// 一天的毫秒数（过期时间换算共用）
pub const DAY_MS: i64 = 86_400_000;

/// 权限标签：按实体分类、**严格独立、不隐含**（20 册 D13）
///
/// 每个实体只覆盖自己的接口；`tunnels:write` 不自动包含 `tunnels:read`，健康/指标与
/// 各实体权限之间也互不附带。枚举顺序即规范化顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    HealthRead,
    MetricsRead,
    TunnelsRead,
    TunnelsWrite,
    LogsRead,
    AuditRead,
    SecurityRead,
    SecurityWrite,
}

impl Scope {
    /// 全部合法 scope（按规范化顺序）
    pub const ALL: [Scope; 8] = [
        Scope::HealthRead,
        Scope::MetricsRead,
        Scope::TunnelsRead,
        Scope::TunnelsWrite,
        Scope::LogsRead,
        Scope::AuditRead,
        Scope::SecurityRead,
        Scope::SecurityWrite,
    ];

    /// 对外/存储里的规范名
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HealthRead => "health:read",
            Self::MetricsRead => "metrics:read",
            Self::TunnelsRead => "tunnels:read",
            Self::TunnelsWrite => "tunnels:write",
            Self::LogsRead => "logs:read",
            Self::AuditRead => "audit:read",
            Self::SecurityRead => "security:read",
            Self::SecurityWrite => "security:write",
        }
    }

    /// 解析规范名；未知值返回 `None`（创建接口据此返回 400）
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "health:read" => Some(Self::HealthRead),
            "metrics:read" => Some(Self::MetricsRead),
            "tunnels:read" => Some(Self::TunnelsRead),
            "tunnels:write" => Some(Self::TunnelsWrite),
            "logs:read" => Some(Self::LogsRead),
            "audit:read" => Some(Self::AuditRead),
            "security:read" => Some(Self::SecurityRead),
            "security:write" => Some(Self::SecurityWrite),
            _ => None,
        }
    }
}

/// 规范化 scope 清单：非空、全部合法、去重并按 [`Scope::ALL`] 顺序排列
///
/// 入参是接口/CLI 收到的原始字符串；输出是规范名列表（便于直接 JSON 入库/回显）。
pub fn normalize_scopes(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err("至少需要一个 scope".to_string());
    }
    let mut parsed = Vec::with_capacity(raw.len());
    for item in raw {
        let item = item.trim();
        let Some(scope) = Scope::parse(item) else {
            return Err(format!(
                "未知 scope: {item}（可选：{}）",
                Scope::ALL
                    .iter()
                    .map(|scope| scope.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ")
            ));
        };
        parsed.push(scope);
    }
    parsed.sort();
    parsed.dedup();
    Ok(parsed
        .into_iter()
        .map(|scope| scope.as_str().to_string())
        .collect())
}

/// 解析数据库里存的 `scopes` JSON 数组；损坏时按「无权限」处理（空集，默认拒绝）
pub fn scopes_from_json(raw: &str) -> Vec<Scope> {
    serde_json::from_str::<Vec<String>>(raw)
        .unwrap_or_default()
        .iter()
        .filter_map(|item| Scope::parse(item))
        .collect()
}

/// 生成一个新的令牌明文：`frl_api_` + 32 字节 OS 随机数（base64url 无填充）
pub fn generate_token() -> String {
    format!("{TOKEN_PREFIX}{}", crate::auth::random_secret())
}

/// 令牌形状是否合法（前缀 + 长度 + 字符集）
///
/// 形状不对的请求直接 401，不必查库——同时也是对「这不是令牌而是别的什么」的快速拒绝。
pub fn token_shape_ok(token: &str) -> bool {
    token.len() == TOKEN_LEN
        && token.starts_with(TOKEN_PREFIX)
        && token[TOKEN_PREFIX.len()..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 令牌的 SHA-256 十六进制小写哈希（库里只存这个值）
pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_has_expected_shape_and_high_entropy() {
        let a = generate_token();
        let b = generate_token();
        assert!(token_shape_ok(&a), "生成的令牌必须过形状校验：{a}");
        assert_eq!(a.len(), TOKEN_LEN);
        assert!(a.starts_with(TOKEN_PREFIX));
        assert_ne!(a, b, "两次生成不能相同");
        // 哈希不是明文，也不是明文的前缀
        let hash = hash_token(&a);
        assert_eq!(hash.len(), 64);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!hash.contains(&a[TOKEN_PREFIX.len()..]));
    }

    #[test]
    fn malformed_tokens_are_rejected_without_hashing() {
        let good = generate_token();
        for bad in [
            "",
            "frl_api_",
            "frl_api_short",
            &format!("{good}x"),
            &good.replace("frl_api_", "frl1://"),
            &format!("{good}!"),
        ] {
            assert!(!token_shape_ok(bad), "应拒绝：{bad}");
        }
    }

    #[test]
    fn scopes_are_strictly_independent_and_normalized() {
        // 未知 scope（含已取消的旧 read/write）与空集合都拒绝
        assert!(normalize_scopes(&[]).is_err());
        assert!(normalize_scopes(&["admin".to_string()]).is_err());
        assert!(normalize_scopes(&["read".to_string()]).is_err());
        assert!(normalize_scopes(&["write".to_string()]).is_err());
        // 去重 + 规范顺序（与 Scope::ALL 一致）
        let got = normalize_scopes(&[
            "security:write".to_string(),
            "tunnels:write".to_string(),
            "health:read".to_string(),
            "tunnels:write".to_string(),
        ])
        .unwrap();
        assert_eq!(got, vec!["health:read", "tunnels:write", "security:write"]);
        // 同一实体的 write 不隐含 read，跨实体也互不附带（只回显显式给的）
        assert!(!scopes_from_json(r#"["tunnels:write"]"#).contains(&Scope::TunnelsRead));
        assert!(!scopes_from_json(r#"["tunnels:read"]"#).contains(&Scope::TunnelsWrite));
        assert!(!scopes_from_json(r#"["security:write"]"#).contains(&Scope::TunnelsWrite));
        // 损坏数据按无权限处理（默认拒绝）
        assert!(scopes_from_json("not json").is_empty());
        assert!(scopes_from_json(r#"["read","write"]"#).is_empty());
    }
}
