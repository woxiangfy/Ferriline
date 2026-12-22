//! 页面 Schema 的静态上下文（入口前缀），以及 Schema 响应的 ETag 摘要。
//!
//! 由启动时构造，**不在每次请求里查库**。
//!
//! ETag 按**实际下发的 JSON 字节**取摘要，不再用「版本 + 页面 key」：同版本改动
//! （未发版 / 热修 / 开发构建）会改结构但不改版本号，旧口径下浏览器带旧
//! `If-None-Match` 拿到 304，继续用缓存里的旧结构（2026-12-21 连接日志列改标签后
//! 仍显示裸 id 的原因之一）。

use sha2::{Digest, Sha256};

/// 生成 Schema 时的只读上下文
#[derive(Debug, Clone)]
pub struct UiCtx {
    /// 入口前缀：`""` 或 `/k7m2p9x4q1`（不含尾斜杠）
    pub base: String,
}

impl UiCtx {
    pub fn new(base: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
        }
    }

    /// 把管理面内的绝对路径补上前缀（Schema 里一律写 `/api/...` 形式，这里统一加）
    pub fn url(&self, path: &str) -> String {
        if path.starts_with(self.base.as_str()) && !self.base.is_empty() {
            return path.to_string();
        }
        format!("{}{}", self.base, path)
    }
}

/// Schema 响应的 ETag：对实际下发的 JSON 字节取摘要
///
/// 内容不变时 ETag 不变（仍可 304）；结构一改 ETag 必变，不会复用旧结构。
/// `serde_json::Value` 的 Map 用 BTreeMap，序列化结果确定，同一结构摘要稳定。
pub fn schema_etag(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    // 16 字节足够做协商（不是安全边界）：只需要「同结构同值、不同结构不同值」
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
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
    fn schema_etag_follows_body_content() {
        let old = schema_etag(br#"{"columns":[{"key":"tunnel_id"}]}"#);
        let new = schema_etag(br#"{"columns":[{"key":"tunnel_label"}]}"#);
        // 结构改了摘要必变（同版本号下也不会 304 复用旧结构）
        assert_ne!(old, new);
        // 同内容摘要稳定
        assert_eq!(old, schema_etag(br#"{"columns":[{"key":"tunnel_id"}]}"#));
        assert!(old.starts_with('"') && old.ends_with('"'));
    }
}
