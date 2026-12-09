//! 管理面认证：单管理员 + Argon2id 口令 + 随机会话 ID + CSRF 头校验 + 登录限流。
//!
//! 会话只存在内存里：服务端重启即全体下线（单管理员场景可接受，也避免把会话落库）。
//! Cookie 用 `HttpOnly; SameSite=Strict`；写操作额外要求 `X-CSRF-Token`，
//! 这样即使管理面被反代到公网，也不至于被跨站表单打穿。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

/// 会话 Cookie 名
pub const SESSION_COOKIE: &str = "frl_sid";
/// 登录失败限流窗口
const FAIL_WINDOW: Duration = Duration::from_secs(300);
/// 窗口内允许的失败次数
const FAIL_LIMIT: usize = 5;

/// 一次登录后的会话
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub user: String,
    pub csrf: String,
    pub expires_at: Instant,
}

/// 登录失败信息
#[derive(Debug)]
pub enum LoginError {
    /// 用户名或口令错误
    BadCredentials,
    /// 失败次数过多
    TooManyAttempts { retry_after_secs: u64 },
    /// 还没有设置口令
    NotConfigured,
}

/// 认证状态（内存会话 + 限流计数）
pub struct Auth {
    ttl: Duration,
    sessions: Mutex<HashMap<String, SessionInfo>>,
    failures: Mutex<HashMap<IpAddr, Vec<Instant>>>,
}

impl Auth {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            sessions: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// 校验口令并创建会话
    pub fn login(
        &self,
        ip: IpAddr,
        user: &str,
        password: &str,
        expected_user: &str,
        password_hash: Option<&str>,
    ) -> Result<(String, SessionInfo), LoginError> {
        if let Some(wait) = self.throttled_for(ip) {
            return Err(LoginError::TooManyAttempts {
                retry_after_secs: wait,
            });
        }
        let Some(hash) = password_hash.filter(|hash| !hash.trim().is_empty()) else {
            return Err(LoginError::NotConfigured);
        };
        if user != expected_user || !verify_password(hash, password) {
            self.record_failure(ip);
            return Err(LoginError::BadCredentials);
        }
        self.clear_failures(ip);

        let session_id = random_secret();
        let info = SessionInfo {
            user: user.to_string(),
            csrf: random_secret(),
            expires_at: Instant::now() + self.ttl,
        };
        self.sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(session_id.clone(), info.clone());
        Ok((session_id, info))
    }

    /// 注销；不存在也返回成功（幂等）
    pub fn logout(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(session_id);
    }

    /// 取会话（顺手清理过期项）
    pub fn session(&self, session_id: &str) -> Option<SessionInfo> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|err| err.into_inner());
        let now = Instant::now();
        sessions.retain(|_, info| info.expires_at > now);
        sessions.get(session_id).cloned()
    }

    /// 会话 TTL（秒，供前端展示）
    pub fn ttl_secs(&self) -> u64 {
        self.ttl.as_secs()
    }

    fn throttled_for(&self, ip: IpAddr) -> Option<u64> {
        let mut failures = self.failures.lock().unwrap_or_else(|err| err.into_inner());
        let list = failures.entry(ip).or_default();
        let now = Instant::now();
        list.retain(|at| now.duration_since(*at) < FAIL_WINDOW);
        if list.len() < FAIL_LIMIT {
            return None;
        }
        let oldest = list.first().copied().unwrap_or(now);
        let wait = FAIL_WINDOW.saturating_sub(now.duration_since(oldest));
        Some(wait.as_secs().max(1))
    }

    fn record_failure(&self, ip: IpAddr) {
        let mut failures = self.failures.lock().unwrap_or_else(|err| err.into_inner());
        failures.entry(ip).or_default().push(Instant::now());
    }

    fn clear_failures(&self, ip: IpAddr) {
        self.failures
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&ip);
    }
}

/// 生成 Argon2id 口令哈希（PHC 字符串，自带盐）
pub fn hash_password(password: &str) -> Result<String> {
    use argon2::Argon2;
    use argon2::password_hash::{PasswordHasher, SaltString, rand_core::OsRng};
    if password.chars().count() < 8 {
        bail!("口令至少 8 个字符");
    }
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| anyhow::anyhow!("生成口令哈希失败: {err}"))
}

/// 校验口令
pub fn verify_password(hash: &str, password: &str) -> bool {
    use argon2::Argon2;
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 32 字节随机值（base64url，无填充）
pub fn random_secret() -> String {
    use base64::Engine;
    use rand::RngExt;
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 从 Cookie 头里取指定名字的值
pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then_some(value.trim())
    })
}

/// 会话 Cookie（HttpOnly + SameSite=Strict；管理面不启用 TLS，所以不带 Secure）
pub fn session_cookie(session_id: &str, ttl_secs: u64) -> String {
    format!("{SESSION_COOKIE}={session_id}; Path=/; HttpOnly; SameSite=Strict; Max-Age={ttl_secs}")
}

/// 清空 Cookie
pub fn clear_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip() -> IpAddr {
        "127.0.0.1".parse().unwrap()
    }

    #[test]
    fn password_hash_roundtrip() {
        let hash = hash_password("s3cret-pass").unwrap();
        assert!(verify_password(&hash, "s3cret-pass"));
        assert!(!verify_password(&hash, "wrong-pass"));
        assert!(hash_password("short").is_err());
    }

    #[test]
    fn login_and_session_lifecycle() {
        let auth = Auth::new(Duration::from_secs(60));
        let hash = hash_password("s3cret-pass").unwrap();
        let err = auth
            .login(ip(), "admin", "bad", "admin", Some(&hash))
            .unwrap_err();
        assert!(matches!(err, LoginError::BadCredentials));

        let (sid, session) = auth
            .login(ip(), "admin", "s3cret-pass", "admin", Some(&hash))
            .unwrap();
        assert!(auth.session(&sid).is_some());
        assert!(!session.csrf.is_empty());

        auth.logout(&sid);
        assert!(auth.session(&sid).is_none());
    }

    #[test]
    fn throttle_after_repeated_failures() {
        let auth = Auth::new(Duration::from_secs(60));
        let hash = hash_password("s3cret-pass").unwrap();
        for _ in 0..FAIL_LIMIT {
            let _ = auth.login(ip(), "admin", "bad", "admin", Some(&hash));
        }
        let err = auth
            .login(ip(), "admin", "s3cret-pass", "admin", Some(&hash))
            .unwrap_err();
        assert!(matches!(err, LoginError::TooManyAttempts { .. }));
    }

    #[test]
    fn cookie_parsing() {
        let header = "a=1; frl_sid=abc123; b=2";
        assert_eq!(cookie_value(header, SESSION_COOKIE), Some("abc123"));
        assert_eq!(cookie_value(header, "missing"), None);
    }
}
