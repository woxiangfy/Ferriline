//! 日志配置的合法取值与校验（`frl` / `frlc` 共用，避免两边各写一份后漂移）
//!
//! TOML 结构与覆盖来源仍留在各自 crate：服务端多一层 `FRL_LOG_LEVEL` / `FRL_LOG_FORMAT`
//! 环境变量，客户端多一层 `--log-level` / `--log-format` 命令行参数。
//! 这里只收敛「哪些值合法 + 默认值」，与 [`crate::init_tracing`] 对这两个字段的解释同处一层。

/// 日志级别的合法取值
pub const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

/// 日志格式的合法取值
pub const LOG_FORMATS: &[&str] = &["text", "json"];

/// 默认日志级别
pub const DEFAULT_LOG_LEVEL: &str = "info";

/// 默认日志格式
pub const DEFAULT_LOG_FORMAT: &str = "text";

/// 校验日志级别
///
/// 返回的错误不含场景前缀（`[log] level` / `--log-level` 由调用方按自己的来源拼上）。
pub fn validate_log_level(value: &str) -> std::result::Result<(), String> {
    validate(value, LOG_LEVELS)
}

/// 校验日志格式；错误约定同 [`validate_log_level`]
pub fn validate_log_format(value: &str) -> std::result::Result<(), String> {
    validate(value, LOG_FORMATS)
}

fn validate(value: &str, allowed: &[&str]) -> std::result::Result<(), String> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(format!("取值非法: {value}（可选 {}）", allowed.join("/")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_allowed() {
        assert!(validate_log_level(DEFAULT_LOG_LEVEL).is_ok());
        assert!(validate_log_format(DEFAULT_LOG_FORMAT).is_ok());
    }

    #[test]
    fn accepts_exactly_the_documented_values() {
        for level in LOG_LEVELS {
            assert!(validate_log_level(level).is_ok(), "应接受 {level}");
        }
        for format in LOG_FORMATS {
            assert!(validate_log_format(format).is_ok(), "应接受 {format}");
        }
        let err = validate_log_level("verbose").unwrap_err();
        assert!(
            err.contains("verbose") && err.contains("trace/debug/info/warn/error"),
            "{err}"
        );
        let err = validate_log_format("yaml").unwrap_err();
        assert!(err.contains("yaml") && err.contains("text/json"), "{err}");
        // 逐字比较，大小写不同不算合法
        assert!(validate_log_level("INFO").is_err());
        assert!(validate_log_format("JSON").is_err());
    }
}
