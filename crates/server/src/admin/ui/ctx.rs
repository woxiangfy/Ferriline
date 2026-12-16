//! 页面 Schema 的静态上下文（入口前缀 + 版本号）。
//!
//! 由启动时构造，**不在每次请求里查库**。目前 Schema 结构只随版本号与入口前缀变化；
//! 若将来 Schema 开始依赖运行时能力开关（Geo、本地归属等），必须把开关一并放进
//! `etag` 摘要，否则会出现「改了开关但 304 复用旧结构」。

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

    /// 单页 Schema 的 ETag：版本 + 前缀 + 页面 key（三者共同决定结构）
    ///
    /// 任何新增的、会影响 Schema 结构的输入都必须加进摘要，否则前端会拿 304
    /// 复用一份过期的结构。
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
