//! CLI 辅助函数单测（目标解析、基准填充、时间格式化）。

use super::*;

#[test]
fn civil_calendar_matches_known_dates() {
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(19_000), (2022, 1, 8));
}

#[test]
fn format_ms_renders_utc() {
    assert_eq!(format_ms(0), "1970-01-01 00:00:00Z");
    assert_eq!(format_ms(86_400_000), "1970-01-02 00:00:00Z");
}

#[test]
fn target_parsing() {
    assert_eq!(
        parse_target("127.0.0.1:22").unwrap(),
        ("127.0.0.1".to_string(), 22)
    );
    assert!(parse_target("127.0.0.1").is_err());
    assert!(parse_target(":22").is_err());
    assert!(parse_target("host:0").is_err());
    assert!(parse_target("host:70000").is_err());
}

#[test]
fn bench_pattern_detects_offset() {
    // 相邻位置必须不同，否则错位无法被发现
    assert_ne!(bench_pattern(0), bench_pattern(1));
    assert_ne!(bench_pattern(1), bench_pattern(2));
}
