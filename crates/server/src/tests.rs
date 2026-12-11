//! CLI 辅助函数单测（目标解析、基准填充、时间格式化）。

use super::*;
use crate::timefmt::{civil_from_days, format_ms};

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
fn bench_pattern_detects_offset() {
    // 相邻位置必须不同，否则错位无法被发现
    assert_ne!(bench_pattern(0), bench_pattern(1));
    assert_ne!(bench_pattern(1), bench_pattern(2));
}

/// 回归：SNI 隧道的增删必须被当成「配置变更」
///
/// 独立 listener 的起停会置 `changed`，但 SNI 走 `reconcile_sni` 且没有自己的 listener。
/// 曾经那里不返回任何标记，于是新建一条 SNI 隧道既不会递增 `config_revision`、不会落快照，
/// 也不会推配置给在线客户端——客户端要重连才知道有新隧道。这个用例锁住它。
#[tokio::test]
async fn sni_tunnel_change_bumps_config_revision() {
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("frl-reconcile-test-{}-{}", std::process::id(), seq));
    let store = crate::store::Store::open(&dir).await.expect("打开测试库");
    let security = std::sync::Arc::new(
        crate::security::Security::load(&store, false, false)
            .await
            .expect("加载安全策略"),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervisor = crate::tunnel::Supervisor::new(
        store.clone(),
        crate::registry::Registry::new(),
        crate::connlog::ConnLogger::start(store.clone(), cancel.clone()),
        security,
        std::sync::Arc::new(crate::geo::GeoStore::new(dir.join("geoip"))),
        cancel.clone(),
    );
    supervisor.reconcile().await.expect("首轮对齐");

    let (client_id, _token) = store
        .add_client("sni-regress", None, None, None)
        .await
        .expect("新增客户端");
    let before = store.config_revision().await.expect("读版本号");
    let port = 18_900 + (seq % 90) as u16;
    store
        .add_tunnel_full(crate::store::TunnelSpec {
            client_id,
            name: "sni-regress",
            kind: "sni",
            public_port: port,
            sni_host: "regress.example.com",
            target_host: "127.0.0.1",
            target_port: 9,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
        })
        .await
        .expect("新增 SNI 隧道");
    supervisor.reconcile().await.expect("次轮对齐");
    let after = store.config_revision().await.expect("读版本号");
    assert!(
        after > before,
        "SNI 隧道新增没有递增配置版本（{before} -> {after}）：快照与下发都会漏掉它"
    );

    cancel.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

/// 回归：没有引起任何变化的对齐也必须消费掉 actor
///
/// 旧实现只在 `changed` 为真时取 actor，于是「PATCH 成与库里相同的值」留下的
/// 用户名会粘到下一次无关的系统对齐上，让配置快照记错人。
#[tokio::test]
async fn idle_reconcile_consumes_pending_actor() {
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("frl-actor-test-{}-{}", std::process::id(), seq));
    let store = crate::store::Store::open(&dir).await.expect("打开测试库");
    let security = std::sync::Arc::new(
        crate::security::Security::load(&store, false, false)
            .await
            .expect("加载安全策略"),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let supervisor = crate::tunnel::Supervisor::new(
        store.clone(),
        crate::registry::Registry::new(),
        crate::connlog::ConnLogger::start(store.clone(), cancel.clone()),
        security,
        std::sync::Arc::new(crate::geo::GeoStore::new(dir.join("geoip"))),
        cancel.clone(),
    );
    supervisor.reconcile().await.expect("首轮对齐");

    // 管理面「改了但值没变」：actor 留槽，但本轮对齐无任何变化
    supervisor.notify_as("alice");
    supervisor.reconcile().await.expect("无变化的对齐");

    // 外部直接改库（不带操作者）：下一轮对齐必须记 system，而不是粘着的 alice
    let (client_id, _token) = store
        .add_client("actor-regress", None, None, None)
        .await
        .expect("新增客户端");
    store
        .add_tunnel_full(crate::store::TunnelSpec {
            client_id,
            name: "actor-regress",
            kind: "tcp",
            public_port: 0,
            sni_host: "",
            target_host: "127.0.0.1",
            target_port: 9,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
        })
        .await
        .expect("新增隧道");
    supervisor.reconcile().await.expect("有变化的对齐");

    let snapshots = store.config_snapshots(1).await.expect("读快照");
    let latest = snapshots.first().expect("有变化时必须记录快照");
    assert_eq!(
        latest.actor, "system",
        "无变更的对齐没有消费 actor，用户名粘到了下一次"
    );

    cancel.cancel();
    let _ = std::fs::remove_dir_all(dir);
}
