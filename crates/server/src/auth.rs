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
/// CSRF 双提交 Cookie 名（非 HttpOnly，Schema 驱动的管理面由内核发请求、加不了自定义头）
pub const CSRF_COOKIE: &str = "frl_csrf";
/// 登录失败限流窗口
const FAIL_WINDOW: Duration = Duration::from_secs(300);
/// 窗口内允许的失败次数
const FAIL_LIMIT: usize = 5;

/// 一次登录后的会话
#[derive(Debug, Clone)]
pub struct SessionInfo {
    /// 会话 ID（与 `sessions` 表的键一致；改口令后保留当前会话、注销其它会话要靠它）
    pub id: String,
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
        // 先做口令校验再判用户名：用户名错误也走一次 Argon2，避免按响应时间枚举管理员名
        let password_ok = verify_password(hash, password);
        if user != expected_user || !password_ok {
            self.record_failure(ip);
            return Err(LoginError::BadCredentials);
        }
        self.clear_failures(ip);

        let session_id = random_secret();
        let info = SessionInfo {
            id: session_id.clone(),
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

    /// 注销除指定会话外的全部会话（改口令后旧会话立即失效），返回被注销数量
    pub fn revoke_others(&self, keep_session_id: &str) -> usize {
        let mut sessions = self.sessions.lock().unwrap_or_else(|err| err.into_inner());
        let before = sessions.len();
        sessions.retain(|id, _| id == keep_session_id);
        before.saturating_sub(sessions.len())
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
    use argon2::password_hash::PasswordHasher;
    if password.chars().count() < 8 {
        bail!("口令至少 8 个字符");
    }
    // argon2 0.6 起盐由 `hash_password` 内部用 OS RNG 自动生成，不再手动传 `SaltString`
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|err| anyhow::anyhow!("生成口令哈希失败: {err}"))
}

/// 校验口令
pub fn verify_password(hash: &str, password: &str) -> bool {
    use argon2::Argon2;
    use argon2::password_hash::PasswordVerifier;
    use argon2::password_hash::phc::PasswordHash;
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

/// 会话 Cookie（HttpOnly + SameSite=Strict；TLS 下加 Secure）
///
/// `secure` 由管理面是否启用 TLS 决定：明文面加 Secure 会让浏览器直接不保存 Cookie
/// （表现为「登录成功但立刻掉线」），所以不能无条件加。
pub fn session_cookie(session_id: &str, ttl_secs: u64, secure: bool, path: &str) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={session_id}; Path={path}; HttpOnly; SameSite=Strict; Max-Age={ttl_secs}{secure}"
    )
}

/// 清空 Cookie
/// 登出用的过期 Cookie：`Path` 必须与签发时一致，否则浏览器里删不掉（表现为「退出了还能进」）
pub fn clear_cookie(secure: bool, path: &str) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; Path={path}; HttpOnly; SameSite=Strict; Max-Age=0{secure}")
}

/// CSRF 双提交 Cookie
///
/// 必须**非 HttpOnly**（页面脚本要读它？不——是内核发请求时浏览器自动带上，服务端读），
/// `SameSite=Lax` 与 `Strict` 的差别只在「从外站点进管理面」时是否带 Cookie：
/// 登录态本身由 `frl_sid`（Strict）控制，这里放宽到 `Lax` 只是让写操作的 cookie 回退
/// 不会因为 `Strict` 在跨站跳转后缺失而误报 403。
///
/// 值的生命周期与会话一致：登出时一并清掉（否则留下一个无主 token）。
pub fn csrf_cookie(token: &str, ttl_secs: u64, secure: bool, path: &str) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{CSRF_COOKIE}={token}; Path={path}; SameSite=Lax; Max-Age={ttl_secs}{secure}")
}

/// 清 CSRF Cookie（`Path` 与签发时一致）
pub fn clear_csrf_cookie(secure: bool, path: &str) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{CSRF_COOKIE}=; Path={path}; SameSite=Lax; Max-Age=0{secure}")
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
        assert_eq!(session.id, sid);
        assert!(auth.session(&sid).is_some());
        assert!(!session.csrf.is_empty());

        auth.logout(&sid);
        assert!(auth.session(&sid).is_none());
    }

    #[test]
    fn revoke_others_keeps_the_current_session() {
        let auth = Auth::new(Duration::from_secs(60));
        let hash = hash_password("s3cret-pass").unwrap();
        let (sid1, _) = auth
            .login(ip(), "admin", "s3cret-pass", "admin", Some(&hash))
            .unwrap();
        let (sid2, _) = auth
            .login(ip(), "admin", "s3cret-pass", "admin", Some(&hash))
            .unwrap();
        assert_eq!(auth.revoke_others(&sid1), 1);
        assert!(auth.session(&sid1).is_some(), "当前会话要保留");
        assert!(auth.session(&sid2).is_none(), "其它会话要立即失效");
        // 再调一次没有可注销的会话
        assert_eq!(auth.revoke_others(&sid1), 0);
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
    fn session_cookie_only_marks_secure_when_tls() {
        // 明文面加 Secure，浏览器会直接不保存 Cookie（登录成功但立刻掉线）
        let plain = session_cookie("abc", 3600, false, "/");
        assert!(!plain.contains("Secure"));
        assert!(plain.contains("Path=/;"));
        let tls = session_cookie("abc", 3600, true, "/xyz/");
        assert!(tls.contains("; Secure"));
        assert!(tls.contains("Path=/xyz/;"));
        assert!(clear_cookie(true, "/xyz/").contains("; Secure"));
        assert!(!clear_cookie(false, "/").contains("Secure"));
    }

    #[test]
    fn cookie_parsing() {
        let header = "a=1; frl_sid=abc123; b=2";
        assert_eq!(cookie_value(header, SESSION_COOKIE), Some("abc123"));
        assert_eq!(cookie_value(header, "missing"), None);
    }
}
