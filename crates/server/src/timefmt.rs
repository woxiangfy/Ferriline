//! 时间格式化：毫秒时间戳 → CLI 展示用的 UTC `YYYY-MM-DD HH:MM:SSZ`。
//!
//! 用 chrono 实现——server 已依赖 chrono（17 册定时规则的本地时区计算在用），
//! 早先「避免为一个字段引入日期库」的理由不再成立；手写公历换算不如成熟实现
//! 可靠（旧实现的负时间戳因整除截断会错报为 1970-01-01）。

pub(super) fn format_ms(ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%SZ").to_string(),
        // 超出 chrono 表示范围（约 ±26 万年）的极端值直接给原始毫秒
        None => format!("{ms}ms"),
    }
}
