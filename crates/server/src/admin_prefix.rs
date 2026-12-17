//! 管理面入口前缀：解析、生成、校验（`[admin] path`）。
//!
//! 从 `admin.rs` 拆出，避免 `config`（启动校验）与 `commands`（`frl admin path`）
//! 反向依赖 HTTP 层。这里只做字符串与文件，不碰路由与会话。

use anyhow::{Context, Result};

/// 随机入口前缀落盘的文件名（相对 `data_dir`）
pub const ADMIN_PATH_FILE: &str = "admin.path";

/// 前缀长度：22 个 base64url 字符 = 132 bit，扫描到它不现实
const PREFIX_CHARS: usize = 22;

/// 校验显式配置的前缀（不含前导 `/`）
///
/// 拒绝 `..`、`%`、`/`、`\` 是为了避免编码歧义——管理面的路径一旦能被 `..` 穿越，
/// 「前缀」就成了摆设；拒绝常见端点的名字，是为了排障时人能一眼看出这不是标准路径。
pub fn validate_prefix(raw: &str) -> Result<()> {
    let token = raw.trim().trim_matches('/');
    if token.len() < 8 {
        anyhow::bail!("至少 8 个字符（越长越好，建议用 `auto` 生成）");
    }
    if token.len() > 64 {
        anyhow::bail!("最长 64 个字符");
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("只允许字母、数字、`-`、`_`（不要 `/`、`..`、`%`）");
    }
    if token.starts_with('-') {
        anyhow::bail!("不能以 `-` 开头");
    }
    for reserved in ["api", "v1", "healthz", "readyz", "metrics", "favicon"] {
        if token.starts_with(reserved) {
            anyhow::bail!("不能以 `{reserved}` 开头（容易与标准路径混淆）");
        }
    }
    Ok(())
}

/// 解析实际使用的入口前缀：`""` 表示根路径，否则形如 `/k7m2p9x4q1`
///
/// `auto` 时读 `data_dir/admin.path`；文件不存在就生成并落盘（0600），之后只读文件。
/// **读失败就报错**，不静默回落 `/`——静默回落等于加固悄悄失效，是这类能力最坏的失败方式。
pub fn resolve_prefix(config: &crate::config::Config) -> Result<String> {
    let raw = config.admin.path.trim();
    if raw.is_empty() || raw == "/" {
        return Ok(String::new());
    }
    if raw != "auto" {
        validate_prefix(raw)?;
        return Ok(format!("/{}", raw.trim_matches('/')));
    }

    let file = config.data_dir.join(ADMIN_PATH_FILE);
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            let token = text.trim();
            if token.is_empty() {
                anyhow::bail!(
                    "{} 是空的；删掉它（或执行 `frl admin path --reset`）重新生成",
                    file.display()
                );
            }
            validate_prefix(token).with_context(|| format!("{} 里的前缀不合法", file.display()))?;
            Ok(format!("/{token}"))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let token = generate_prefix();
            std::fs::create_dir_all(&config.data_dir)
                .with_context(|| format!("创建数据目录失败: {}", config.data_dir.display()))?;
            std::fs::write(&file, &token)
                .with_context(|| format!("写入入口路径失败: {}", file.display()))?;
            restrict_permissions(&file)?;
            Ok(format!("/{token}"))
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "读取入口路径失败: {}（可执行 `frl admin path --reset` 重新生成）",
                file.display()
            )
        }),
    }
}

/// 生成 22 字符的随机前缀
///
/// 生成结果必须能过 [`validate_prefix`]：base64url 的首字符可以是 `-`，而校验明确拒绝
/// 前导 `-`（会被当成命令行开关）。这类前缀生成时看不出问题，**下次启动**才炸
/// （`data/admin.path` 里的前缀不合法，服务端直接起不来），所以这里重新抽而不是放宽校验。
fn generate_prefix() -> String {
    const MAX_ATTEMPTS: usize = 8;
    for _ in 0..MAX_ATTEMPTS {
        let token: String = crate::auth::random_secret()
            .chars()
            .take(PREFIX_CHARS)
            .collect();
        if validate_prefix(&token).is_ok() {
            return token;
        }
    }
    // 连撞多次（前导 `-` 或保留字开头）时的兜底：换成必然合法的字母开头
    let rest: String = crate::auth::random_secret()
        .chars()
        .take(PREFIX_CHARS - 1)
        .collect();
    format!("k{rest}")
}

fn restrict_permissions(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置文件权限失败: {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 自动生成的前缀必须能过自己的校验
    ///
    /// 回归：base64url 的首字符可能是 `-`，生成时照写进 `data/admin.path`，
    /// 下一次启动 `validate_prefix` 拒绝（「不能以 `-` 开头」），服务端起不来。
    #[test]
    fn generated_prefix_always_passes_validation() {
        for _ in 0..2_000 {
            let token = generate_prefix();
            assert_eq!(token.len(), PREFIX_CHARS, "长度应为 22：{token}");
            validate_prefix(&token)
                .unwrap_or_else(|err| panic!("生成的前缀 {token} 未通过校验: {err}"));
        }
    }
}
