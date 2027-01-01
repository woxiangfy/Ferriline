//! 时间格式化：epoch 毫秒 → 展示字符串。
//!
//! 全 crate 唯一的时间展示入口：UTC（CLI 通用，`YYYY-MM-DD HH:MM:SSZ`）与服务器本地时区
//! （定时规则，与 17 册拍板 D2「cron 按服务器时区解释」同口径）。各类格式保持调用方原有
//! 契约不变；越界（超出 chrono 约 ±26 万年的表示范围）一律回显原始毫秒 `{ms}ms`，不静默
//! 替换成当前时刻。
//!
//! 用 chrono 实现——server 已依赖 chrono（17 册定时规则的本地时区计算在用），
//! 早先「避免为一个字段引入日期库」的理由不再成立；手写公历换算不如成熟实现
//! 可靠（旧实现的负时间戳因整除截断会错报为 1970-01-01）。

use chrono::{DateTime, Local, SecondsFormat, TimeZone, Utc};

/// UTC 毫秒 → `YYYY-MM-DD HH:MM:SSZ`（CLI 展示）
pub(super) fn format_utc_ms(ms: i64) -> String {
    render(ms, &Utc, "%Y-%m-%d %H:%M:%SZ")
}

/// UTC 毫秒 → 服务器本地时区 `YYYY-MM-DD HH:MM:SS`（CLI 定时规则列表，与 cron 解释口径一致）
pub(super) fn format_local_ms(ms: i64) -> String {
    render(ms, &Local, "%Y-%m-%d %H:%M:%S")
}

/// UTC 毫秒 → 服务器本地时区 RFC3339（带偏移，如 `2026-12-16T18:00:00+08:00`；REST 用）
pub(super) fn local_iso_ms(ms: i64) -> String {
    iso(ms, &Local)
}

/// UTC 毫秒 → 服务器本地时区短格式 `MM-DD HH:MM`（UI 抽屉「接下来」列直接用）
pub(super) fn local_short_ms(ms: i64) -> String {
    render(ms, &Local, "%m-%d %H:%M")
}

fn render<Tz: TimeZone>(ms: i64, tz: &Tz, fmt: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match to_zoned(ms, tz) {
        Some(dt) => dt.format(fmt).to_string(),
        None => raw_fallback(ms),
    }
}

fn iso<Tz: TimeZone>(ms: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match to_zoned(ms, tz) {
        Some(dt) => dt.to_rfc3339_opts(SecondsFormat::Secs, false),
        None => raw_fallback(ms),
    }
}

fn to_zoned<Tz: TimeZone>(ms: i64, tz: &Tz) -> Option<DateTime<Tz>> {
    DateTime::from_timestamp_millis(ms).map(|dt| dt.with_timezone(tz))
}

fn raw_fallback(ms: i64) -> String {
    format!("{ms}ms")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn east8() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).expect("+08:00 是合法固定偏移")
    }

    #[test]
    fn format_utc_ms_renders_utc() {
        assert_eq!(format_utc_ms(0), "1970-01-01 00:00:00Z");
        assert_eq!(format_utc_ms(86_400_000), "1970-01-02 00:00:00Z");
    }

    #[test]
    fn format_utc_ms_before_epoch() {
        // 旧的手写实现因整除截断把负时间戳错报为 1970-01-01；改用 chrono 后锁住正确行为
        assert_eq!(format_utc_ms(-1), "1969-12-31 23:59:59Z");
    }

    /// 2026-12-16T10:00:00Z → +08:00 的 2026-12-16 18:00
    const SAMPLE_MS: i64 = 1_797_415_200_000;

    #[test]
    fn local_formats_use_zoned_time() {
        let tz = east8();
        assert_eq!(
            render(SAMPLE_MS, &tz, "%Y-%m-%d %H:%M:%S"),
            "2026-12-16 18:00:00"
        );
        assert_eq!(iso(SAMPLE_MS, &tz), "2026-12-16T18:00:00+08:00");
        assert_eq!(render(SAMPLE_MS, &tz, "%m-%d %H:%M"), "12-16 18:00");
    }

    #[test]
    fn utc_rendering_at_sample_instant() {
        assert_eq!(format_utc_ms(SAMPLE_MS), "2026-12-16 10:00:00Z");
    }

    #[test]
    fn out_of_range_echoes_raw_ms() {
        let tz = east8();
        let ms = i64::MAX;
        let raw = format!("{ms}ms");
        assert_eq!(render(ms, &tz, "%Y-%m-%d"), raw);
        assert_eq!(iso(ms, &tz), raw);
        assert_eq!(format_utc_ms(ms), raw);
        assert_eq!(format_local_ms(ms), raw);
        assert_eq!(local_iso_ms(ms), raw);
        assert_eq!(local_short_ms(ms), raw);
    }
}
