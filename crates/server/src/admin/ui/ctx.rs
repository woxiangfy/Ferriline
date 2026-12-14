//! UI 上下文：一份能力快照同时喂 REST 与 Schema。
//!
//! 由启动时构造，**不在每次请求里查库**；能力开关变化（Geo 库热加载等）时换一份新的。
//! `etag` 把全部字段显式列进摘要——漏一个字段就会让「改了开关但 304 复用旧结构」发生。

use sha2::{Digest, Sha256};

/// 生成 Schema 时的只读上下文
#[derive(Debug, Clone)]
pub struct UiCtx {
    /// 入口前缀：`""` 或 `/k7m2p9x4q1`（不含尾斜杠）
    pub base: String,
    /// 版本号（进 shell 与 ETag）
    pub version: &'static str,
}

impl UiCtx {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            version: frl_proto::VERSION,
        }
    }

    /// 把管理面内的绝对路径补上前缀（Schema 里一律写 `/api/...` 形式，这里统一加）
    pub fn url(&self, path: &str) -> String {
        if path.starts_with(self.base.as_str()) && !self.base.is_empty() {
            return path.to_string();
        }
        format!("{}{}", self.base, path)
    }

    /// 单页 Schema 的 ETag：版本 + 前缀 + 页面 key + 能力摘要
    ///
    /// 能力摘要必须把每个影响结构的开关都写进来（目前只有版本与前缀；P1 起加 Geo、
    /// 本地归属等），否则前端会拿 304 复用一份过期的结构。
    pub fn etag(&self, key: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.version.as_bytes());
        hasher.update(b"|");
        hasher.update(self.base.as_bytes());
        hasher.update(b"|");
        hasher.update(key.as_bytes());
        let digest = hasher.finalize();
        // 16 字节足够做协商（不是安全边界）：ETag 只需要「同结构同值、不同结构不同值」
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("\"{hex}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_prefixes_once() {
        let ctx = UiCtx::new("/abc");
        assert_eq!(ctx.url("/api/overview"), "/abc/api/overview");
        assert_eq!(ctx.url("/abc/api/overview"), "/abc/api/overview");
        let root = UiCtx::new("/");
        assert_eq!(root.url("/api/overview"), "/api/overview");
    }

    #[test]
    fn etag_changes_with_key_and_base() {
        let a = UiCtx::new("");
        let b = UiCtx::new("/abc");
        assert_ne!(a.etag("overview"), b.etag("overview"));
        assert_ne!(a.etag("overview"), a.etag("clients"));
        assert_eq!(a.etag("overview"), a.etag("overview"));
    }
}
