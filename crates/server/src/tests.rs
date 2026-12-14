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
            max_conns: 0,
            log_denied: -1,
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

/// 「服务端自身」是启动时补齐的内置归属：幂等、只有一行、能直接挂隧道
///
/// 本机隧道把 `client_id` 指向这条记录（`kind='local'`），数据面就不再找会话，
/// 所以这条记录本身的唯一性与「不可被常规客户端操作破坏」是整条链路的前提。
#[tokio::test]
async fn local_client_is_ensured_once_and_hosts_tunnels() {
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("frl-local-{}-{}", std::process::id(), seq));
    let store = crate::store::Store::open(&dir).await.expect("打开测试库");

    let local = store.ensure_local_client().await.expect("补齐内置客户端");
    assert_eq!(
        store.ensure_local_client().await.expect("再次补齐"),
        local,
        "重复补齐必须返回同一行"
    );

    let locals: Vec<_> = store
        .clients()
        .await
        .expect("读客户端")
        .into_iter()
        .filter(|client| client.is_local())
        .collect();
    assert_eq!(locals.len(), 1, "内置归属只能有一行");
    assert_eq!(locals[0].name, crate::store::LOCAL_CLIENT_NAME);
    assert!(locals[0].token_hash.is_empty(), "本机归属没有凭据");

    // 普通客户端仍然是 remote：新加的列不能改变既有语义
    let (remote, _token) = store
        .add_client("remote-a", None, None, None)
        .await
        .expect("新增普通客户端");
    assert_eq!(
        store.client_by_id(remote).await.unwrap().unwrap().kind,
        crate::store::REMOTE_CLIENT_KIND
    );

    // 重新打开同一个库不会补出第二行
    drop(store);
    let store = crate::store::Store::open(&dir).await.expect("重开测试库");
    let locals = store
        .clients()
        .await
        .expect("读客户端")
        .into_iter()
        .filter(|client| client.is_local())
        .count();
    assert_eq!(locals, 1, "重开库后内置归属出现重复行");

    // 本机归属可以直接挂隧道（外键与唯一键无需特殊处理）
    let tunnel = store
        .add_tunnel(local, "local-ssh", "tcp", 0, "127.0.0.1", 22)
        .await
        .expect("本机归属挂隧道");
    assert!(tunnel > 0);
    assert_eq!(
        store.count_tunnels_of_client(local).await.unwrap(),
        1,
        "本机隧道的计数口径与普通隧道一致"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 内置名称被普通客户端占用时必须给出可操作的错误
///
/// 这条路径只有一种触发方式：外部把内置行删了、又用一个同名客户端补上。此时
/// `INSERT OR IGNORE` 什么都不会插入，若只做 `fetch_one` 就只剩一句「no rows」，
/// 运维看到的是「启动失败」而不知道要改哪个客户端名。
#[tokio::test]
async fn local_client_name_conflict_reports_actionable_error() {
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("frl-local-conflict-{}-{seq}", std::process::id()));

    let store = crate::store::Store::open(&dir).await.expect("打开测试库");
    let local = store.ensure_local_client().await.expect("补齐内置客户端");
    store
        .delete_client(local)
        .await
        .expect("删掉内置行（模拟外部改库）");
    store
        .add_client(crate::store::LOCAL_CLIENT_NAME, None, None, None)
        .await
        .expect("用同名建一个普通客户端");
    drop(store);

    let err = crate::store::Store::open(&dir)
        .await
        .expect_err("同名普通客户端占用时开库必须失败");
    let text = format!("{err:#}");
    assert!(
        text.contains("已被其它客户端占用"),
        "错误信息应点明名称冲突，实际：{text}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 导入不能把内置「服务端自身」写成有凭据的普通客户端
///
/// v6 及以前的 bundle 没有 `clients[].kind`，如果里面手工带着一条 `server-self`，
/// 旧实现会命中 `ON CONFLICT(name)` 覆盖内置行：`kind` 仍是 `local`，却带上了
/// 别人的 token 哈希——数据面不会用它，但库里从此多一条「有凭据的内置行」。
#[tokio::test]
async fn import_skips_builtin_local_client() {
    let seq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("frl-import-local-{}-{seq}", std::process::id()));
    let store = crate::store::Store::open(&dir).await.expect("打开测试库");

    let mut bundle = store.export_config().await.expect("导出配置");
    assert!(
        !bundle
            .clients
            .iter()
            .any(|client| client.kind == crate::store::LOCAL_CLIENT_KIND),
        "导出不应包含内置归属"
    );
    // 模拟旧 bundle：没有 kind（serde 缺省成 remote），名称指向内置行
    bundle.clients.push(crate::store::ClientExport {
        kind: crate::store::REMOTE_CLIENT_KIND.to_string(),
        name: crate::store::LOCAL_CLIENT_NAME.to_string(),
        token_hash: "deadbeef".to_string(),
        token_prev_hash: None,
        token_prev_at: None,
        enroll_expires_at: None,
        enrolled_at: None,
        token_expires_at: None,
        policy_json: "{}".to_string(),
        enabled: 1,
        remark: Some("旧 bundle".to_string()),
        created_at: 1,
    });

    let report = store.import_config(&bundle).await.expect("导入配置");
    assert!(
        report
            .skipped
            .iter()
            .any(|line| line.contains("内置归属不可导入")),
        "内置归属应被跳过并记录原因：{:?}",
        report.skipped
    );
    let local = store
        .clients()
        .await
        .expect("读客户端")
        .into_iter()
        .find(|client| client.is_local())
        .expect("内置归属仍应存在");
    assert!(local.token_hash.is_empty(), "内置行不能被写入凭据");
    assert_eq!(
        local.remark.as_deref(),
        Some("服务端自身：隧道目标在服务端本机/本网段，不经过客户端")
    );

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
            max_conns: 0,
            log_denied: -1,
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
