//! 存储层单测：CRUD、冲突、令牌轮换与导出导入。

use super::*;

async fn temp_store() -> (Store, std::path::PathBuf) {
    // 同一进程内并行跑用例，目录名必须唯一
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "frl-store-test-{}-{}-{}",
        std::process::id(),
        seq,
        nanos
    ));
    let store = Store::open(&dir).await.expect("打开测试库");
    (store, dir)
}

/// 回归：过期连接日志必须**分批**删干净，且新数据不受影响
///
/// 早先是单条 `DELETE ... WHERE started_at < ?`：几千万行会长时间占住写锁并让
/// WAL 暴涨。本用例用 batch=2 走完多轮循环，验证循环终止条件与剩余数据正确。
#[tokio::test]
async fn prune_connection_logs_deletes_in_batches() {
    let (store, dir) = temp_store().await;
    let now = now_ms();
    let old = now - 10 * 86_400 * 1000;
    let expired: Vec<ConnLogEntry> = (0..5)
        .map(|i| ConnLogEntry {
            tunnel_id: 1,
            client_id: 1,
            remote: format!("127.0.0.1:9{i:04}"),
            started_at: old,
            ended_at: old,
            bytes_in: 0,
            bytes_out: 0,
            error: None,
            stage: STAGE_CONN,
        })
        .collect();
    store.insert_connection_logs(&expired).await.unwrap();

    let fresh = ConnLogEntry {
        tunnel_id: 2,
        client_id: 1,
        remote: "127.0.0.1:19999".into(),
        started_at: now,
        ended_at: now,
        bytes_in: 1,
        bytes_out: 1,
        error: None,
        stage: STAGE_CONN,
    };
    store
        .insert_connection_logs(std::slice::from_ref(&fresh))
        .await
        .unwrap();

    let removed = store
        .prune_connection_logs_batched(now - 86_400 * 1000, 2)
        .await
        .unwrap();
    assert_eq!(removed, 5, "所有过期行都应被分批删掉");

    let rows = store
        .recent_connection_logs(10, ConnLogFilter::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tunnel_id, 2, "未过期数据不能被误删");

    // 删除后 checkpoint 不应报错（TRUNCATE 在无读者时才能截断，busy 也只是返回忙）
    store.wal_checkpoint().await.unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

/// 三档同事务写入：同桶累加、跨桶分开，查询按 step 再聚合
#[tokio::test]
async fn traffic_samples_accumulate_across_tiers() {
    let (store, dir) = temp_store().await;
    store
        .add_traffic_sample(
            3_600,
            1,
            10,
            TrafficDelta {
                conns: 2,
                failed: 1,
                bytes_in: 100,
                bytes_out: 200,
            },
        )
        .await
        .unwrap();
    store
        .add_traffic_sample(
            3_660,
            1,
            10,
            TrafficDelta {
                conns: 1,
                failed: 0,
                bytes_in: 10,
                bytes_out: 20,
            },
        )
        .await
        .unwrap();
    // 另一条隧道，验证按隧道过滤
    store
        .add_traffic_sample(
            3_660,
            2,
            10,
            TrafficDelta {
                conns: 9,
                failed: 0,
                bytes_in: 900,
                bytes_out: 900,
            },
        )
        .await
        .unwrap();

    let minute = store
        .traffic_series(TrafficTier::Minute, 0, 7_200, 60, Some(1), None)
        .await
        .unwrap();
    assert_eq!(minute.len(), 2);
    assert_eq!(minute[0].ts, 3_600);
    assert_eq!(minute[0].bytes_in, 100);
    assert_eq!(minute[1].ts, 3_660);
    assert_eq!(minute[1].conns, 1);

    // 小时层与天层直接累加写入，必须与分钟层一致
    let hour = store
        .traffic_series(TrafficTier::Hour, 0, 7_200, 3_600, Some(1), None)
        .await
        .unwrap();
    assert_eq!(hour.len(), 1);
    assert_eq!(hour[0].conns, 3);
    assert_eq!(hour[0].failed, 1);
    assert_eq!(hour[0].bytes_in, 110);
    assert_eq!(hour[0].bytes_out, 220);

    let day = store
        .traffic_series(TrafficTier::Day, 0, 86_400, 86_400, None, None)
        .await
        .unwrap();
    assert_eq!(day.len(), 1);
    assert_eq!(day[0].conns, 12, "未按隧道过滤时应求和");

    // 分钟层降采样：step=3600 时两个分钟桶合并成一个点
    let coarse = store
        .traffic_series(TrafficTier::Minute, 0, 7_200, 3_600, Some(1), None)
        .await
        .unwrap();
    assert_eq!(coarse.len(), 1);
    assert_eq!(coarse[0].conns, 3);

    let _ = std::fs::remove_dir_all(dir);
}

/// 过期清理按档独立；日层只由显式 purge 删除
#[tokio::test]
async fn traffic_prune_is_per_tier() {
    let (store, dir) = temp_store().await;
    for at in [86_400, 3 * 86_400] {
        store
            .add_traffic_sample(
                at,
                1,
                10,
                TrafficDelta {
                    conns: 1,
                    failed: 0,
                    bytes_in: 1,
                    bytes_out: 1,
                },
            )
            .await
            .unwrap();
    }
    // 分钟层删掉 2 天前的桶：只剩第二天那条
    let removed = store
        .prune_traffic_tier(TrafficTier::Minute, 2 * 86_400)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let minute = store
        .traffic_series(TrafficTier::Minute, 0, 10 * 86_400, 60, None, None)
        .await
        .unwrap();
    assert_eq!(minute.len(), 1);
    assert_eq!(minute[0].ts, 3 * 86_400);

    // 日层未受影响
    let day_before = store
        .traffic_series(TrafficTier::Day, 0, 10 * 86_400, 86_400, None, None)
        .await
        .unwrap();
    assert_eq!(day_before.len(), 2);

    // 管理员显式清理日层
    let purged = store.purge_traffic_day(2 * 86_400).await.unwrap();
    assert_eq!(purged, 1);
    let day_after = store
        .traffic_series(TrafficTier::Day, 0, 10 * 86_400, 86_400, None, None)
        .await
        .unwrap();
    assert_eq!(day_after.len(), 1);

    let _ = std::fs::remove_dir_all(dir);
}

/// 行数上限：只保留最新 N 行，最旧优先删；0 表示不限
#[tokio::test]
async fn trim_connection_logs_keeps_newest_rows() {
    let (store, dir) = temp_store().await;
    let now = now_ms();
    let entries: Vec<ConnLogEntry> = (0..5)
        .map(|i| ConnLogEntry {
            tunnel_id: 1,
            client_id: 1,
            remote: format!("10.0.0.{i}"),
            started_at: now + i as i64,
            ended_at: now + i as i64,
            bytes_in: 0,
            bytes_out: 0,
            error: None,
            stage: STAGE_CONN,
        })
        .collect();
    store.insert_connection_logs(&entries).await.unwrap();

    assert_eq!(
        store.trim_connection_logs(0).await.unwrap(),
        0,
        "0 表示不限制，不能把日志删光"
    );

    let removed = store.trim_connection_logs(3).await.unwrap();
    assert_eq!(removed, 2);
    assert_eq!(store.connection_log_count().await.unwrap(), 3);

    let rows = store
        .recent_connection_logs(10, ConnLogFilter::default())
        .await
        .unwrap();
    let remotes: Vec<&str> = rows.iter().map(|row| row.remote.as_str()).collect();
    for newest in ["10.0.0.2", "10.0.0.3", "10.0.0.4"] {
        assert!(
            remotes.contains(&newest),
            "应保留最新行 {newest}: {remotes:?}"
        );
    }
    assert!(!remotes.contains(&"10.0.0.0"), "最旧行应被删掉");
    let _ = std::fs::remove_dir_all(dir);
}

/// ADR-015：`carriers` 表整张删除。方式挂在接入点上，这张表若回来，
/// 「全局开关」与「端口勾选」就又有两个真相源。
#[tokio::test]
async fn carriers_table_is_gone() {
    let (store, dir) = temp_store().await;
    let err = sqlx::query("SELECT name FROM carriers")
        .fetch_all(&store.pool)
        .await
        .expect_err("carriers 表不应存在");
    assert!(
        err.to_string().contains("carriers"),
        "错误信息应指向缺失的 carriers 表: {err}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn client_token_lookup() {
    let (store, dir) = temp_store().await;
    let (id, token) = store
        .add_client("laptop", Some(now_ms() + 60_000), None, None)
        .await
        .unwrap();
    let hash = frl_proto::invite::token_hash_hex(&token);
    let found = store.find_client_by_token_hash(&hash, 0).await.unwrap();
    assert_eq!(found.map(|c| c.id), Some(id));

    // 错误 token 不应命中
    let other = frl_proto::invite::token_hash_hex("not-a-token");
    assert!(
        store
            .find_client_by_token_hash(&other, 0)
            .await
            .unwrap()
            .is_none()
    );

    // 同名客户端必须失败
    assert!(store.add_client("laptop", None, None, None).await.is_err());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn settings_roundtrip() {
    let (store, dir) = temp_store().await;
    assert!(store.setting("public_host").await.unwrap().is_none());
    store
        .set_setting("public_host", "ferriline.example.com")
        .await
        .unwrap();
    assert_eq!(
        store.setting("public_host").await.unwrap().as_deref(),
        Some("ferriline.example.com")
    );
    assert_eq!(store.public_host().await.unwrap(), "ferriline.example.com");

    // 批量写在同一个事务里：一次 PATCH 的多项要么全生效，要么全不生效
    store
        .set_settings_recorded(
            &[
                ("port_range_start".to_string(), "21000".to_string()),
                ("port_range_end".to_string(), "22000".to_string()),
            ],
            "tester",
            "settings",
        )
        .await
        .unwrap();
    assert_eq!(
        store.setting("port_range_start").await.unwrap().as_deref(),
        Some("21000")
    );
    assert_eq!(
        store.setting("port_range_end").await.unwrap().as_deref(),
        Some("22000")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn token_rotation_grace_period() {
    let (store, dir) = temp_store().await;
    let (id, token) = store.add_client("laptop", None, None, None).await.unwrap();
    let old_hash = frl_proto::invite::token_hash_hex(&token);

    // 宽限期 1 小时：旧码仍可命中
    let new_token = store
        .reset_client_token(id, 3_600_000)
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .find_client_by_token_hash(&old_hash, 3_600_000)
            .await
            .unwrap()
            .is_some()
    );
    // 宽限期为 0 时同一旧码不再命中（模拟宽限期已过）。
    // 回归：轮换与本断言常落在同一毫秒，grace=0 必须按「不给宽限」处理，
    // 不能退化成 `token_prev_at >= now` 的毫秒级比较（CI 上偶发失败过）
    assert!(
        store
            .find_client_by_token_hash(&old_hash, 0)
            .await
            .unwrap()
            .is_none()
    );
    let new_hash = frl_proto::invite::token_hash_hex(&new_token);
    assert!(
        store
            .find_client_by_token_hash(&new_hash, 0)
            .await
            .unwrap()
            .is_some()
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn token_prev_at_tracks_rotation() {
    let (store, dir) = temp_store().await;
    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();

    // 新建：没有上一份凭据，宽限期判定无处发力
    let created = store.client_by_id(id).await.unwrap().unwrap();
    assert!(created.token_prev_hash.is_none() && created.token_prev_at.is_none());

    // 带宽限期轮换：旧哈希留着（旧码还能用），`token_prev_at` 记本次轮换时刻
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store
        .reset_client_token(id, 3_600_000)
        .await
        .unwrap()
        .unwrap();
    let rotated = store.client_by_id(id).await.unwrap().unwrap();
    let prev_at = rotated.token_prev_at.expect("宽限期内必须记录旧凭据时间");
    assert!(
        prev_at > created.created_at,
        "轮换时间应晚于建库: {prev_at} <= {}",
        created.created_at
    );
    assert!(
        rotated.token_prev_hash.is_some(),
        "宽限期内旧哈希必须留着，否则旧码立刻失效"
    );

    // 宽限期为 0：两列一起清空，旧码立刻失效
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    store.reset_client_token(id, 0).await.unwrap().unwrap();
    let immediate = store.client_by_id(id).await.unwrap().unwrap();
    assert!(
        immediate.token_prev_hash.is_none(),
        "grace=0 必须清空旧哈希"
    );
    assert!(
        immediate.token_prev_at.is_none(),
        "grace=0 也必须清空旧凭据时间"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn audit_and_counters() {
    let (store, dir) = temp_store().await;
    assert_eq!(store.count_clients().await.unwrap(), 0);

    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();
    assert_eq!(store.count_clients().await.unwrap(), 1);
    assert_eq!(store.count_tunnels_of_client(id).await.unwrap(), 0);
    store
        .add_tunnel(id, "ssh", "tcp", 30_001, "127.0.0.1", 22)
        .await
        .unwrap();
    assert_eq!(store.count_tunnels_of_client(id).await.unwrap(), 1);

    store
        .insert_audit(&AuditEntry {
            at: now_ms(),
            actor: "admin".to_string(),
            action: "client.create".to_string(),
            target: Some(format!("client:{id}")),
            detail: Some("name=laptop".to_string()),
            ip: Some("127.0.0.1".to_string()),
        })
        .await
        .unwrap();
    let rows = store.recent_audit(10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].action, "client.create");
    assert_eq!(rows[0].actor, "admin");

    // 保留期清理：早于截止时间的记录被删掉
    let removed = store.prune_audit(now_ms() + 1_000).await.unwrap();
    assert_eq!(removed, 1);
    assert!(store.recent_audit(10).await.unwrap().is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tunnel_crud_and_conflicts() {
    let (store, dir) = temp_store().await;
    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let other = store.add_client("nas", None, None, None).await.unwrap().0;

    let tunnel = store
        .add_tunnel(id, "ssh", "tcp", 10_000, "127.0.0.1", 22)
        .await
        .unwrap();
    assert!(tunnel > 0);

    let rows = store.tunnels_for_client(id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "stopped");
    assert_eq!(rows[0].enabled, 1);
    assert_eq!(rows[0].public_port, 10_000);
    // 首页计数走聚合查询，必须与真实行数一致
    assert_eq!(store.tunnel_counts().await.unwrap(), (1, 1));
    assert_eq!(store.client_count().await.unwrap(), 2);

    // 同协议同端口：即使换客户端也必须冲突，且错误信息带占用者
    let err = store
        .add_tunnel(other, "ssh", "tcp", 10_000, "127.0.0.1", 22)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("已被隧道 ssh"), "实际错误: {err}");

    // 同客户端同名
    assert!(
        store
            .add_tunnel(id, "ssh", "tcp", 10_001, "127.0.0.1", 22)
            .await
            .is_err()
    );
    // 不同协议同端口可以共存
    assert!(
        store
            .add_tunnel(other, "dns", "udp", 10_000, "127.0.0.1", 53)
            .await
            .is_ok()
    );

    let defs = store.tunnel_defs(id).await.unwrap();
    assert_eq!(defs.len(), 1);
    assert!(defs[0].enabled);
    assert_eq!(defs[0].target_port, 22);

    assert!(store.set_tunnel_enabled(id, "ssh", false).await.unwrap());
    assert!(!store.tunnel_defs(id).await.unwrap()[0].enabled);
    assert!(!store.set_tunnel_enabled(id, "nope", false).await.unwrap());

    store
        .set_tunnel_state(tunnel, "error", Some("端口被占用"))
        .await
        .unwrap();
    let rows = store.tunnels().await.unwrap();
    let row = rows.iter().find(|row| row.id == tunnel).unwrap();
    assert_eq!(row.state, "error");
    assert_eq!(row.last_error.as_deref(), Some("端口被占用"));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn config_revision_increases_and_snapshots_follow() {
    let (store, dir) = temp_store().await;
    assert_eq!(store.config_revision().await.unwrap(), 0);
    assert_eq!(store.record_config("tester", "first").await.unwrap(), 1);
    // 内容没变的重复记录必须被合并：重启后每轮对齐都会调到这里
    assert_eq!(store.record_config("tester", "again").await.unwrap(), 1);

    store
        .set_setting("public_host", "changed.example.com")
        .await
        .unwrap();
    assert_eq!(store.record_config("tester", "second").await.unwrap(), 2);
    assert_eq!(store.config_revision().await.unwrap(), 2);

    // 每次变更都要有对应快照，否则「退回去」会退到不存在的地方
    let items = store.config_snapshots(10).await.unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].revision, 2);
    assert_eq!(items[0].actor, "tester");
    assert!(items[0].bytes > 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn rollback_restores_tunnels_and_keeps_its_own_snapshot() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("box", None, None, None).await.unwrap();
    store
        .add_tunnel(client, "ssh", "tcp", 31_001, "127.0.0.1", 22)
        .await
        .unwrap();
    store
        .set_setting("public_host", "one.example.com")
        .await
        .unwrap();
    let rev_one = store.record_config("tester", "one").await.unwrap();

    // 第二次变更：多一条隧道 + 改了主机名
    store
        .add_tunnel(client, "web", "tcp", 31_002, "127.0.0.1", 80)
        .await
        .unwrap();
    store
        .set_setting("public_host", "two.example.com")
        .await
        .unwrap();
    store.set_setting("log_retention_days", "3").await.unwrap();
    store
        .set_setting("admin_password_hash", "keep-me")
        .await
        .unwrap();
    store.record_config("tester", "two").await.unwrap();
    assert_eq!(store.tunnels().await.unwrap().len(), 2);

    let report = store.restore_config(rev_one, "tester").await.unwrap();
    assert_eq!(report.from, rev_one);
    // 回滚本身也记一条快照，所以「回滚的回滚」可用
    assert_eq!(report.revision, rev_one + 1 + 1);
    assert_eq!(report.deleted_tunnels, vec!["box/web".to_string()]);

    let tunnels = store.tunnels().await.unwrap();
    assert_eq!(tunnels.len(), 1);
    assert_eq!(tunnels[0].name, "ssh");
    assert_eq!(
        store.public_host().await.unwrap(),
        "one.example.com",
        "设置项也要回到快照里的值"
    );
    assert!(
        store.setting("log_retention_days").await.unwrap().is_none(),
        "快照之后才设的键必须被删掉，否则「恢复」只是叠加"
    );
    // 口令永不参与回滚：删了就把管理员锁在门外
    assert_eq!(
        store
            .setting("admin_password_hash")
            .await
            .unwrap()
            .as_deref(),
        Some("keep-me")
    );

    //  новых 快照的 revision 不能与已有快照撞主键（回滚会把旧 revision 写回 settings）
    assert!(
        store
            .config_snapshot(report.revision)
            .await
            .unwrap()
            .is_some()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn snapshot_bundle_keeps_sni_and_acl() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();
    store
        .add_tunnel_full(TunnelSpec {
            client_id: client,
            name: "site",
            kind: "sni",
            public_port: 31_010,
            sni_host: "Site.Example.COM",
            protocol: Some("http"),
            target_host: "127.0.0.1",
            target_port: 8443,
            allow_cidrs: "10.0.0.0/8",
            deny_cidrs: "10.9.0.0/16",
            allow_countries: "cn,hk",
            deny_countries: "RU",
            rate_kbps: 512,
            proxy_proto: "v1",
            max_conns: 0,
            log_denied: -1,
        })
        .await
        .unwrap();
    let rev = store.record_config("tester", "sni").await.unwrap();

    // 把隧道改回朴素配置，再回滚：sni 分流、ACL 与国家名单必须一起回来
    store
        .set_tunnel_net_policy(1, Some(""), Some(""), Some(""), Some(""), Some(0))
        .await
        .unwrap();
    store.restore_config(rev, "tester").await.unwrap();

    let row = store.tunnel_by_id(1).await.unwrap().unwrap();
    assert_eq!(row.sni_host, "site.example.com", "大小写要在写入时归一");
    assert_eq!(row.allow_cidrs, "10.0.0.0/8");
    assert_eq!(row.deny_cidrs, "10.9.0.0/16");
    assert_eq!(row.allow_countries, "CN,HK", "国家名单写库前要归一");
    assert_eq!(row.deny_countries, "RU");
    assert_eq!(row.rate_kbps, 512);
    assert_eq!(row.proxy_proto, "v1", "PROXY 模式要随快照一起回滚");
    assert_eq!(row.protocol, "http", "域名协议要随快照一起回滚");
    let _ = std::fs::remove_dir_all(dir);
}

/// 回归：两个并发 PATCH 各改一部分字段时不能互相覆盖（丢更新）
///
/// 旧实现是「读-改-写 + 无条件 UPDATE」：两个请求都在对方写之前读到旧值，后提交的
/// 那个把前一个刚改的字段又写回旧值。现在 UPDATE 带旧值做比较并交换，冲突则重读重试。
#[tokio::test]
async fn concurrent_net_policy_updates_keep_both_fields() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();
    store
        .add_tunnel_full(TunnelSpec {
            client_id: client,
            name: "ssh",
            kind: "tcp",
            public_port: 31_011,
            sni_host: "",
            target_host: "127.0.0.1",
            target_port: 22,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
            max_conns: 0,
            log_denied: -1,
            protocol: None,
        })
        .await
        .unwrap();

    // 一个只改白名单，一个只改国家名单与限速：两者都必须生效
    let (allow, geo) = tokio::join!(
        store.set_tunnel_net_policy(1, Some("10.0.0.0/8"), None, None, None, None),
        store.set_tunnel_net_policy(1, None, None, Some("CN"), None, Some(2048)),
    );
    assert!(allow.unwrap(), "白名单更新必须命中");
    assert!(geo.unwrap(), "国家名单/限速更新必须命中");

    let row = store.tunnel_by_id(1).await.unwrap().unwrap();
    assert_eq!(row.allow_cidrs, "10.0.0.0/8", "并发更新不能丢掉白名单");
    assert_eq!(row.allow_countries, "CN", "并发更新不能丢掉国家名单");
    assert_eq!(row.rate_kbps, 2048, "并发更新不能丢掉限速");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn client_update_delete_and_token_reset() {
    let (store, dir) = temp_store().await;
    let (id, token) = store.add_client("laptop", None, None, None).await.unwrap();
    let (other, _) = store.add_client("nas", None, None, None).await.unwrap();

    // 改名冲突必须被类型化，REST 才能返回 409
    let err = store
        .update_client(id, Some("nas"), None, None)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<ColumnConflict>().is_some());
    assert!(
        store
            .update_client(id, Some("laptop2"), None, None)
            .await
            .unwrap()
    );
    assert!(
        store
            .update_client(id, None, Some(false), None)
            .await
            .unwrap()
    );
    let client = store.client_by_id(id).await.unwrap().unwrap();
    assert_eq!(client.name, "laptop2");
    assert_eq!(client.enabled, 0);

    // 重置 token：不给宽限期时旧 token 立即失效、新 token 可用
    let new_token = store.reset_client_token(id, 0).await.unwrap().unwrap();
    assert_ne!(new_token, token);
    let old_hash = frl_proto::invite::token_hash_hex(&token);
    assert!(
        store
            .find_client_by_token_hash(&old_hash, 0)
            .await
            .unwrap()
            .is_none()
    );
    let new_hash = frl_proto::invite::token_hash_hex(&new_token);
    assert_eq!(
        store
            .find_client_by_token_hash(&new_hash, 0)
            .await
            .unwrap()
            .map(|c| c.id),
        Some(id)
    );

    // 删除客户端会级联删除其隧道
    store
        .add_tunnel(id, "ssh", "tcp", 20_001, "127.0.0.1", 22)
        .await
        .unwrap();
    assert!(store.delete_client(id).await.unwrap());
    assert!(store.tunnels_for_client(id).await.unwrap().is_empty());
    assert!(!store.delete_client(id).await.unwrap());
    assert!(store.client_by_id(other).await.unwrap().is_some());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tunnel_update_and_delete() {
    let (store, dir) = temp_store().await;
    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let (other, _) = store.add_client("nas", None, None, None).await.unwrap();
    let tunnel = store
        .add_tunnel(id, "ssh", "tcp", 20_010, "127.0.0.1", 22)
        .await
        .unwrap();

    // 只改目标：端口与名称保持不变
    assert!(
        store
            .update_tunnel(tunnel, None, None, Some("10.0.0.5"), Some(2222), None)
            .await
            .unwrap()
    );
    let row = store.tunnel_by_id(tunnel).await.unwrap().unwrap();
    assert_eq!(row.target_host, "10.0.0.5");
    assert_eq!(row.target_port, 2222);
    assert_eq!(row.public_port, 20_010);

    // 端口冲突：错误可被 REST 识别为 409
    store
        .add_tunnel(other, "web", "tcp", 20_011, "127.0.0.1", 80)
        .await
        .unwrap();
    let err = store
        .update_tunnel(tunnel, None, Some(20_011), None, None, None)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelConflict>().is_some());
    assert!(err.to_string().contains("已被隧道 web"), "实际错误: {err}");

    // F3 回归：name 与冲突端口一起提交时，报冲突之后 name 不能已经落库
    let err = store
        .update_tunnel(tunnel, Some("renamed"), Some(20_011), None, None, None)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelConflict>().is_some());
    let row = store.tunnel_by_id(tunnel).await.unwrap().unwrap();
    assert_eq!(row.name, "ssh", "冲突返回后 name 不应被改动");
    assert_eq!(row.public_port, 20_010, "冲突返回后端口不应被改动");

    // 启用/禁用与删除
    assert!(
        store
            .update_tunnel(tunnel, None, None, None, None, Some(false))
            .await
            .unwrap()
    );
    assert_eq!(
        store.tunnel_by_id(tunnel).await.unwrap().unwrap().enabled,
        0
    );
    assert!(store.delete_tunnel(tunnel).await.unwrap());
    assert!(store.tunnel_by_id(tunnel).await.unwrap().is_none());
    assert!(!store.delete_tunnel(tunnel).await.unwrap());

    let _ = std::fs::remove_dir_all(dir);
}

/// 回归：改端口的冲突判定必须与新增完全一致（同一套 `port_conflict` 规则）
///
/// 旧实现里新增按「tcp 与 sni 互斥、不同域名的 sni 可共用端口」判定，改端口却只按
/// 「同类型且同端口」判定：于是「tcp 改到 sni 占着的端口」被放过（运行时 bind 失败才
/// 变成 error 态），「不同域名的 sni 改到同一端口」又会被误报 409。
#[tokio::test]
async fn tunnel_update_port_conflict_matches_create_rules() {
    let (store, dir) = temp_store().await;
    let (owner, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let (other, _) = store.add_client("nas", None, None, None).await.unwrap();
    let sni = |name: &'static str, port: u16, host: &'static str| TunnelSpec {
        client_id: other,
        name,
        kind: "sni",
        public_port: port,
        sni_host: host,
        target_host: "127.0.0.1",
        target_port: 443,
        allow_cidrs: "",
        deny_cidrs: "",
        allow_countries: "",
        deny_countries: "",
        rate_kbps: 0,
        proxy_proto: "none",
        max_conns: 0,
        log_denied: -1,
        protocol: None,
    };
    let tcp = store
        .add_tunnel(owner, "ssh", "tcp", 20_030, "127.0.0.1", 22)
        .await
        .unwrap();
    let site_a = store
        .add_tunnel_full(sni("site-a", 20_031, "a.example.com"))
        .await
        .unwrap();
    let site_b = store
        .add_tunnel_full(sni("site-b", 20_032, "b.example.com"))
        .await
        .unwrap();
    let site_a2 = store
        .add_tunnel_full(sni("site-a2", 20_033, "a.example.com"))
        .await
        .unwrap();

    // tcp 与 sni 抢同一个 TCP 端口：改端口必须报冲突（与新增一致）
    let err = store
        .update_tunnel(tcp, None, Some(20_031), None, None, None)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "tcp 改到 sni 占着的端口应冲突: {err}"
    );

    // sni 改到 tcp 占着的端口同样冲突
    let err = store
        .update_tunnel(site_a, None, Some(20_030), None, None, None)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "sni 改到 tcp 占着的端口应冲突: {err}"
    );

    // 同域名的两条 sni 仍然冲突
    let err = store
        .update_tunnel(site_a2, None, Some(20_031), None, None, None)
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "同域名的 sni 改到同一端口应冲突: {err}"
    );

    // 不同域名的两条 sni 本来就该共用端口：改端口不能误报冲突
    assert!(
        store
            .update_tunnel(site_b, None, Some(20_031), None, None, None)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .tunnel_by_id(site_b)
            .await
            .unwrap()
            .unwrap()
            .public_port,
        20_031
    );

    // udp 与 tcp 端口空间独立：udp 改到 tcp 的端口不算冲突
    let dns = store
        .add_tunnel(owner, "dns", "udp", 20_034, "127.0.0.1", 53)
        .await
        .unwrap();
    assert!(
        store
            .update_tunnel(dns, None, Some(20_030), None, None, None)
            .await
            .unwrap()
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 参数校验下沉到 store 后，REST 与 CLI 共用同一套规则与同一个错误类型（映射 422）
#[tokio::test]
async fn tunnel_param_validation_is_store_side() {
    let (store, dir) = temp_store().await;
    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();

    fn spec(
        client_id: i64,
        name: &'static str,
        host: &'static str,
        port: u16,
    ) -> TunnelSpec<'static> {
        TunnelSpec {
            client_id,
            name,
            kind: "tcp",
            public_port: 20_030,
            sni_host: "",
            target_host: host,
            target_port: port,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
            max_conns: 0,
            log_denied: -1,
            protocol: None,
        }
    }

    for (bad, why) in [
        (spec(id, "   ", "127.0.0.1", 22), "空名称"),
        (spec(id, "ok", "   ", 22), "空目标主机"),
        (spec(id, "ok", "127.0.0.1", 0), "目标端口为 0"),
    ] {
        let err = store.add_tunnel_full(bad).await.unwrap_err();
        assert!(
            err.downcast_ref::<TunnelInvalid>().is_some(),
            "{why} 应报 TunnelInvalid: {err}"
        );
    }

    // 国家码写错同样要挡在写库前（避免运行期才发现规则永远不生效）
    let mut bad_country = spec(id, "ok", "127.0.0.1", 22);
    bad_country.public_port = 20_032;
    bad_country.allow_countries = "China";
    let err = store.add_tunnel_full(bad_country).await.unwrap_err();
    assert!(
        err.downcast_ref::<TunnelInvalid>().is_some(),
        "非法国家码应报 TunnelInvalid: {err}"
    );

    // update 走同一套校验，管理面因此不必再重复一遍
    let tunnel = store
        .add_tunnel(id, "ssh", "tcp", 20_031, "127.0.0.1", 22)
        .await
        .unwrap();
    let err = store
        .update_tunnel(tunnel, Some(" "), None, None, None, None)
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some());

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tunnel_proxy_proto_is_validated_and_target_consistent() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();

    fn spec(
        client_id: i64,
        name: &'static str,
        kind: &'static str,
        port: u16,
        target_port: u16,
        proxy: &'static str,
    ) -> TunnelSpec<'static> {
        TunnelSpec {
            client_id,
            name,
            kind,
            public_port: port,
            sni_host: "",
            target_host: "127.0.0.1",
            target_port,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: proxy,
            max_conns: 0,
            log_denied: -1,
            protocol: None,
        }
    }

    // 值域：拼错模式名必须挡在写库前，不能静默变成 none
    let err = store
        .add_tunnel_full(spec(client, "bad", "tcp", 20_040, 8080, "v3"))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");

    // UDP 没有 PROXY 语义：必须拒绝，否则目标会把头当成载荷
    let err = store
        .add_tunnel_full(spec(client, "dns", "udp", 20_041, 53, "v1"))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");

    // 同一内网目标不能混用模式：目标监听只能二选一
    store
        .add_tunnel_full(spec(client, "web", "tcp", 20_042, 8080, "v1"))
        .await
        .unwrap();
    let err = store
        .add_tunnel_full(spec(client, "web-b", "tcp", 20_043, 8080, "none"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("不能混用"), "{err}");

    // 运行期修改走同一套校验
    let id = store
        .add_tunnel_full(spec(client, "web-c", "tcp", 20_044, 9090, "none"))
        .await
        .unwrap();
    let err = store
        .set_tunnel_proxy_proto(id, Some("bogus"))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");
    assert!(store.set_tunnel_proxy_proto(id, Some("v2")).await.unwrap());
    assert_eq!(
        store.tunnel_by_id(id).await.unwrap().unwrap().proxy_proto,
        "v2"
    );
    assert!(
        !store
            .set_tunnel_proxy_proto(999_999, Some("v1"))
            .await
            .unwrap(),
        "不存在的隧道返回 false"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn used_ports_and_connection_logs() {
    let (store, dir) = temp_store().await;
    let (id, _) = store.add_client("laptop", None, None, None).await.unwrap();
    store
        .add_tunnel(id, "ssh", "tcp", 20_020, "127.0.0.1", 22)
        .await
        .unwrap();
    store
        .add_tunnel(id, "dns", "udp", 20_020, "127.0.0.1", 53)
        .await
        .unwrap();
    assert_eq!(store.used_ports("tcp").await.unwrap(), vec![20_020]);
    assert_eq!(store.used_ports("udp").await.unwrap(), vec![20_020]);

    let entry = ConnLogEntry {
        tunnel_id: 1,
        client_id: id,
        remote: "127.0.0.1:5555".to_string(),
        started_at: now_ms(),
        ended_at: now_ms(),
        bytes_in: 10,
        bytes_out: 20,
        error: None,
        stage: STAGE_CONN,
    };
    store
        .insert_connection_logs(&[entry.clone(), entry])
        .await
        .unwrap();
    let logs = store
        .recent_connection_logs(10, ConnLogFilter::default())
        .await
        .unwrap();
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[0].bytes_out, 20);

    // 清理：把「未来」作为边界，所有记录都应被删掉
    assert_eq!(
        store
            .prune_connection_logs(now_ms() + 60_000)
            .await
            .unwrap(),
        2
    );
    assert!(
        store
            .recent_connection_logs(10, ConnLogFilter::default())
            .await
            .unwrap()
            .is_empty()
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn seed_one_endpoint_serving_tcp_and_udp_on_the_same_port() {
    let (store, dir) = temp_store().await;
    let endpoints = store.bridge_endpoints().await.unwrap();
    // 首启只播种一个接入点：一个端口同时服务 TCP 与 UDP（ADR-015）
    assert_eq!(endpoints.len(), 1);
    let id = endpoints[0].id;
    assert_eq!(endpoints[0].listen, "0.0.0.0:8024");
    assert_eq!(endpoints[0].enabled, 1);
    let methods = endpoints[0].method_list();
    assert!(
        methods.iter().any(|name| frl_proto::carrier::is_udp(name)),
        "默认应勾上 quic: {methods:?}"
    );
    assert!(
        methods.iter().any(|name| !frl_proto::carrier::is_udp(name)),
        "默认应勾上 TCP 族方式: {methods:?}"
    );
    // 握手路径是服务器级设置：自动生成、所有接入点共用
    let path = store.bridge_path().await.unwrap();
    assert_ne!(path, "/__frl/bridge");
    assert!(path.starts_with("/ws/"));

    // 管理员改过后再打开库，播种不能再覆盖
    store.set_endpoint_listen(id, "0.0.0.0:443").await.unwrap();
    store.set_endpoint_methods(id, r#"["tls"]"#).await.unwrap();
    drop(store);
    let store = Store::open(&dir).await.expect("重开测试库");
    let endpoints = store.bridge_endpoints().await.unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].listen, "0.0.0.0:443");
    assert_eq!(endpoints[0].method_list(), vec!["tls".to_string()]);

    // 可以新增接入点；名称重复要挡住（端口号允许重复出现在不同接入点上）
    assert!(
        store
            .add_endpoint("edge", "0.0.0.0:8443", r#"["wss","quic"]"#)
            .await
            .unwrap()
    );
    assert!(
        !store
            .add_endpoint("edge", "0.0.0.0:9443", r#"["tls"]"#)
            .await
            .unwrap()
    );
    let endpoints = store.bridge_endpoints().await.unwrap();
    assert_eq!(endpoints.len(), 2);
    assert_eq!(
        store.bridge_path().await.unwrap(),
        path,
        "增删接入点不应改变服务器级握手路径"
    );

    // 换服务器级握手路径：换完落库，重开库仍是新值
    let rotated = store.rotate_bridge_path("test").await.unwrap();
    assert_ne!(rotated, path);
    assert_eq!(store.bridge_path().await.unwrap(), rotated);
    drop(store);
    let store = Store::open(&dir).await.expect("重开测试库");
    assert_eq!(store.bridge_path().await.unwrap(), rotated);

    let _ = std::fs::remove_dir_all(dir);
}

/// 回归：PATCH 里任何一项不合法，都不能留下「前几组已落库」的半更新
///
/// 三组字段（端口/名称、来源策略、PROXY 模式）过去由管理面分三次写：先写端口/名称，
/// 再校验来源策略与 PROXY 模式——后两步 422 时第一步已经落库，界面报错而配置改了一半。
/// 现在 `patch_tunnel` 先全量校验，全部通过才写。
#[tokio::test]
async fn tunnel_patch_validates_everything_before_writing() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let tunnel = store
        .add_tunnel_full(TunnelSpec {
            client_id: client,
            name: "ssh",
            kind: "tcp",
            public_port: 20_060,
            sni_host: "",
            target_host: "127.0.0.1",
            target_port: 22,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
            max_conns: 0,
            log_denied: -1,
            protocol: None,
        })
        .await
        .unwrap();

    // 改名 + 改端口都合法，但 PROXY 模式拼错：整条 PATCH 必须失败，且一行都不能改
    let err = store
        .patch_tunnel(
            tunnel,
            TunnelPatch {
                name: Some("renamed"),
                public_port: Some(20_061),
                proxy_proto: Some("bogus"),
                max_conns: None,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");
    // 来源规则非法同理：端口/名称这一组不能先落库
    let err = store
        .patch_tunnel(
            tunnel,
            TunnelPatch {
                name: Some("renamed"),
                allow_cidrs: Some("not-a-cidr"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");
    let row = store.tunnel_by_id(tunnel).await.unwrap().unwrap();
    assert_eq!(row.name, "ssh", "校验失败不能留下改名");
    assert_eq!(row.public_port, 20_060, "校验失败不能留下改端口");
    assert_eq!(row.allow_cidrs, "");
    assert_eq!(row.proxy_proto, "none");

    // 三组都合法：一次 PATCH 全部生效
    assert!(
        store
            .patch_tunnel(
                tunnel,
                TunnelPatch {
                    name: Some("renamed"),
                    public_port: Some(20_061),
                    allow_cidrs: Some("10.0.0.0/8"),
                    proxy_proto: Some("v1"),
                    max_conns: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    let row = store.tunnel_by_id(tunnel).await.unwrap().unwrap();
    assert_eq!(row.name, "renamed");
    assert_eq!(row.public_port, 20_061);
    assert_eq!(row.allow_cidrs, "10.0.0.0/8");
    assert_eq!(row.proxy_proto, "v1");

    // 不存在的隧道：false，不写任何东西
    assert!(
        !store
            .patch_tunnel(999_999, TunnelPatch::default())
            .await
            .unwrap()
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 回归：同一条 PATCH 既改目标又改 PROXY 模式时，冲突要按**改完之后**的目标判
///
/// 预检若拿旧目标去比「同一目标不能混用模式」，会把「搬到新目标并启用 v1」误拒；
/// 真正写库时比的是新目标，两处口径必须一致。
#[tokio::test]
async fn tunnel_patch_checks_proxy_mode_against_the_new_target() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let spec = |name: &'static str, port: u16, target_port: u16, proxy: &'static str| TunnelSpec {
        client_id: client,
        name,
        kind: "tcp",
        public_port: port,
        sni_host: "",
        target_host: "127.0.0.1",
        target_port,
        allow_cidrs: "",
        deny_cidrs: "",
        allow_countries: "",
        deny_countries: "",
        rate_kbps: 0,
        proxy_proto: proxy,
        max_conns: 0,
        log_denied: -1,
        protocol: None,
    };
    store
        .add_tunnel_full(spec("web", 20_070, 8080, "v1"))
        .await
        .unwrap();
    let other = store
        .add_tunnel_full(spec("api", 20_071, 9090, "none"))
        .await
        .unwrap();

    // 搬到 web 的目标且模式不同（none ≠ v1）：必须拒绝，且不能留下「目标已改」
    //
    // 预检若拿旧目标（9090，没人共用）去比，这里会放行，然后写阶段才撞上冲突——
    // 目标已经落库，正是半更新。
    let err = store
        .patch_tunnel(
            other,
            TunnelPatch {
                target_port: Some(8080),
                proxy_proto: Some("none"),
                max_conns: None,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("不能混用"), "{err}");
    let row = store.tunnel_by_id(other).await.unwrap().unwrap();
    assert_eq!(row.target_port, 9090, "预检失败不能留下改目标");
    assert_eq!(row.proxy_proto, "none");

    // 搬到没人占用的目标并启用 v1：按新目标判不冲突，必须放行
    assert!(
        store
            .patch_tunnel(
                other,
                TunnelPatch {
                    target_port: Some(7070),
                    proxy_proto: Some("v1"),
                    max_conns: None,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    let row = store.tunnel_by_id(other).await.unwrap().unwrap();
    assert_eq!(row.target_port, 7070);
    assert_eq!(row.proxy_proto, "v1");

    let _ = std::fs::remove_dir_all(dir);
}

/// S3：隧道级并发上限的写入、热改、值域与 UDP 限制
///
/// 上限是「噪声邻居」的唯一闸门：单条热门隧道不该吃掉全站 `max_streams_per_client`。
/// 这里钉住三件事：能存能改、越界拒绝、UDP 上显式拒绝（静默接受一个不生效的配置
/// 比报错更糟，与 `rate_kbps` 同口径）。
#[tokio::test]
async fn tunnel_max_conns_round_trip_and_guards() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("laptop", None, None, None).await.unwrap();
    let spec = |name: &'static str, kind: &'static str, port: u16, max_conns: i64| TunnelSpec {
        client_id: client,
        name,
        kind,
        public_port: port,
        sni_host: "",
        target_host: "127.0.0.1",
        target_port: 8080,
        allow_cidrs: "",
        deny_cidrs: "",
        allow_countries: "",
        deny_countries: "",
        rate_kbps: 0,
        max_conns,
        log_denied: -1,
        protocol: None,
        proxy_proto: "none",
    };

    let id = store
        .add_tunnel_full(spec("web", "tcp", 20_090, 32))
        .await
        .unwrap();
    assert_eq!(store.tunnel_by_id(id).await.unwrap().unwrap().max_conns, 32);

    // 0 = 不限，必须能改回去（否则「临时放开」只能删隧道重建）
    assert!(
        store
            .patch_tunnel(
                id,
                TunnelPatch {
                    max_conns: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    assert_eq!(store.tunnel_by_id(id).await.unwrap().unwrap().max_conns, 0);

    // 越界（手抖多打一位）必须报错，不能静默变成「事实上的不限」
    let err = store
        .patch_tunnel(
            id,
            TunnelPatch {
                max_conns: Some(MAX_TUNNEL_CONNS + 1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("max_conns"), "{err}");
    assert_eq!(
        store.tunnel_by_id(id).await.unwrap().unwrap().max_conns,
        0,
        "校验失败不能留下半更新"
    );

    // UDP 隧道的容量单位是会话，写非 0 的上限必须立刻拒绝并指路
    let err = store
        .add_tunnel_full(spec("dns", "udp", 20_091, 16))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("max_udp_sessions_per_tunnel"),
        "{err}"
    );

    // 导出必须带上这个字段，否则「导出→导入」等于把上限悄悄抹掉
    assert!(
        store
            .patch_tunnel(
                id,
                TunnelPatch {
                    max_conns: Some(64),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    let bundle = store.export_config().await.unwrap();
    assert_eq!(bundle.version, 10);
    let exported = bundle
        .tunnels
        .iter()
        .find(|tunnel| tunnel.name == "web")
        .expect("导出应包含 web");
    assert_eq!(exported.max_conns, 64);

    let _ = std::fs::remove_dir_all(dir);
}

/// 拒绝连接入表：三态写入、与并发上限同请求时都要落库、导出要带上它
///
/// 回归点：`patch_tunnel` 尾部早先是「`touches_limits()` 就 `return set_tunnel_max_conns`」，
/// 同一个 PATCH 里同时带 `max_conns` 与 `log_denied` 时后者会被**静默跳过**——HTTP 200、
/// 界面上开关也翻过去了，实际库里没变。
#[tokio::test]
async fn tunnel_log_denied_round_trip_and_bundle() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();
    let id = store
        .add_tunnel_full(TunnelSpec {
            client_id: client,
            name: "web",
            kind: "tcp",
            public_port: 20_070,
            sni_host: "",
            target_host: "127.0.0.1",
            target_port: 8080,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
            max_conns: 0,
            log_denied: -1,
            protocol: None,
        })
        .await
        .unwrap();
    assert_eq!(
        store.tunnel_by_id(id).await.unwrap().unwrap().log_denied,
        -1,
        "缺省必须「跟随全局」，不能是 0（强制不记）"
    );

    // 两个「独立 UPDATE」的字段同请求写入：都要生效
    assert!(
        store
            .patch_tunnel(
                id,
                TunnelPatch {
                    max_conns: Some(32),
                    log_denied: Some(1),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    let row = store.tunnel_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.max_conns, 32, "max_conns 不能被跳过");
    assert_eq!(row.log_denied, 1, "log_denied 不能被跳过");

    // 越界必须在写库前拒绝（CLI 与快照导入都绕不过 store）
    let err = store
        .patch_tunnel(
            id,
            TunnelPatch {
                log_denied: Some(-7),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("log_denied"), "{err}");
    assert_eq!(store.tunnel_by_id(id).await.unwrap().unwrap().log_denied, 1);

    // 导出→导入不能把这个开关悄悄丢掉
    let bundle = store.export_config().await.unwrap();
    let exported = bundle
        .tunnels
        .iter()
        .find(|tunnel| tunnel.name == "web")
        .expect("导出应包含 web");
    assert_eq!(exported.log_denied, 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// 连接日志的阶段与三个过滤都能下推：不筛就都能查到，筛了就只剩该有的
#[tokio::test]
async fn connection_logs_filter_by_stage_tunnel_and_error() {
    let (store, dir) = temp_store().await;
    let now = now_ms();
    let conn_ok = ConnLogEntry {
        tunnel_id: 1,
        client_id: 1,
        remote: "127.0.0.1:1001".into(),
        started_at: now,
        ended_at: now,
        bytes_in: 8,
        bytes_out: 9,
        error: None,
        stage: STAGE_CONN,
    };
    let conn_err = ConnLogEntry {
        tunnel_id: 2,
        client_id: 1,
        error: Some("访客侧读取失败：连接被对端重置（os error 10054）".into()),
        ..conn_ok.clone()
    };
    let denied = ConnLogEntry::denied(
        2,
        1,
        "203.0.113.9:5555".parse().unwrap(),
        "被来源规则拒绝（隧道 deny 命中 203.0.113.0/24）".into(),
    );
    store
        .insert_connection_logs(&[conn_ok, conn_err, denied.clone()])
        .await
        .unwrap();

    let all = store
        .recent_connection_logs(50, ConnLogFilter::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 3, "不筛时三条都要在");
    assert!(
        store
            .recent_connection_logs(50, ConnLogFilter::default())
            .await
            .unwrap()
            .iter()
            .any(|row| row.stage == STAGE_DENIED),
        "读出侧必须带得回 stage"
    );

    let only_denied = store
        .recent_connection_logs(
            50,
            ConnLogFilter {
                stage: Some(STAGE_DENIED),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(only_denied.len(), 1);
    assert_eq!(only_denied[0].bytes_in, 0, "拒绝记录字节恒 0");

    // 「失败」= stage=conn 且有 error；只加 stage 会把它和正常连接混在一起
    let failed = store
        .recent_connection_logs(
            50,
            ConnLogFilter {
                stage: Some(STAGE_CONN),
                errors: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(failed.len(), 1, "只该剩那条有 error 的");
    assert_eq!(failed[0].tunnel_id, 2);

    // 单隧道视图（隧道抽屉）：同时看到该隧道的正常与拒绝
    let of_tunnel = store
        .recent_connection_logs(
            50,
            ConnLogFilter {
                tunnel_id: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(of_tunnel.len(), 2);

    // 组合：隧道 + 阶段
    let of_tunnel_denied = store
        .recent_connection_logs(
            50,
            ConnLogFilter {
                stage: Some(STAGE_DENIED),
                tunnel_id: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(of_tunnel_denied.len(), 1);
    assert_eq!(of_tunnel_denied[0].remote, "203.0.113.9:5555");

    let _ = std::fs::remove_dir_all(dir);
}

// ---------- 17 册：隧道定时规则 ----------

/// 新建规则的快捷构造（默认启用、无备注）
fn sched_spec<'a>(tunnel_id: i64, action: &'a str, cron: &'a str) -> ScheduleSpec<'a> {
    ScheduleSpec {
        tunnel_id,
        action,
        cron,
        enabled: true,
        note: "",
    }
}

/// 建一个客户端 + 一条 tcp 隧道，返回隧道 id
async fn temp_tunnel(store: &Store) -> i64 {
    let (client, _) = store
        .add_client("sched-host", None, None, None)
        .await
        .unwrap();
    store
        .add_tunnel(client, "ssh", "tcp", 33_001, "127.0.0.1", 22)
        .await
        .unwrap()
}

/// CRUD、归一化与校验边界（非法动作 / 永不触发 / 年字段 / 重复 / 备注）
#[tokio::test]
async fn schedule_crud_and_validation() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "off", "0 18 * * *"), "admin")
        .await
        .unwrap();
    assert_eq!(row.action, "off");
    assert!(
        row.next_run_at.unwrap() > now_ms(),
        "新规则必须有未来的 next_run_at"
    );
    assert_eq!(row.last_result, None, "从未执行");
    assert!(row.is_enabled());

    // 归一化：连续空白压成一个空格，首尾空白去掉
    let normalized = store
        .add_schedule(sched_spec(tunnel, "on", "  0   8 * * *  "), "cli")
        .await
        .unwrap();
    assert_eq!(normalized.cron, "0 8 * * *");

    // 6 段（秒级）合法
    let seconds = store
        .add_schedule(sched_spec(tunnel, "on", "*/10 * * * * *"), "cli")
        .await
        .unwrap();
    assert!(seconds.next_run_at.unwrap() > now_ms());

    // 重复 (cron, action) → 冲突
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 18 * * *"), "admin")
            .await
            .is_err()
    );

    // 非法动作
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "restart", "0 18 * * *"), "admin")
            .await
            .is_err()
    );
    // 永不触发（2 月 30 日）
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 0 30 2 *"), "admin")
            .await
            .is_err()
    );
    // 乱串
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "garbage ***"), "admin")
            .await
            .is_err()
    );
    // 年字段不允许
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "off", "0 8 * * * 2027"), "admin")
            .await
            .is_err()
    );
    // 隧道不存在
    assert!(
        store
            .add_schedule(sched_spec(999_999, "on", "0 8 * * *"), "admin")
            .await
            .is_err()
    );
    // 备注超长
    let long_note = "记".repeat(201);
    assert!(
        store
            .add_schedule(
                ScheduleSpec {
                    note: &long_note,
                    ..sched_spec(tunnel, "on", "0 9 * * *")
                },
                "admin"
            )
            .await
            .is_err()
    );

    assert_eq!(store.schedules_for_tunnel(tunnel).await.unwrap().len(), 3);
    assert_eq!(store.schedules().await.unwrap().len(), 3);

    // patch：改 cron 重算 next；改停用清 next；改备注不动 next
    let before_next = row.next_run_at.unwrap();
    let repointed = store
        .patch_schedule(
            row.id,
            SchedulePatch {
                cron: Some("*/10 * * * *"),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repointed.cron, "*/10 * * * *");
    assert_ne!(repointed.next_run_at, Some(before_next));

    let disabled = store
        .patch_schedule(
            row.id,
            SchedulePatch {
                enabled: Some(false),
                ..Default::default()
            },
            "admin",
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!disabled.is_enabled());
    assert_eq!(disabled.next_run_at, None, "停用的规则不排期");

    // 删除
    assert!(store.delete_schedule(seconds.id, "admin").await.unwrap());
    assert!(store.schedule_by_id(seconds.id).await.unwrap().is_none());
    assert!(store.delete_schedule(seconds.id, "admin").await.is_ok());
    assert!(
        !store.delete_schedule(seconds.id, "admin").await.unwrap(),
        "二次删除返回 false"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 到期推进（CAS）、错过不补（skip_overdue）与原子动作（on/off/toggle）
#[tokio::test]
async fn schedule_due_skip_and_actions() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "toggle", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 人工把运行态推到「已到期」（模拟停机期间错过）
    let past = now_ms() - 60_000;
    assert!(
        store
            .advance_schedule(row.id, row.next_run_at.unwrap(), past, "ok", None)
            .await
            .unwrap()
    );
    // CAS：旧的 expected_next 不再命中
    assert!(
        !store
            .advance_schedule(row.id, row.next_run_at.unwrap(), now_ms(), "ok", None)
            .await
            .unwrap()
    );

    // 到期查询命中
    let due = store.next_due_schedule(now_ms()).await.unwrap().unwrap();
    assert_eq!(due.id, row.id);
    assert!(
        store.ms_until_next(now_ms()).await.unwrap().is_none(),
        "只有一条规则且已到期"
    );

    // skip_overdue：不执行动作（enabled 不变），只把 next_run_at 重算到未来
    assert_eq!(store.skip_overdue(now_ms()).await.unwrap(), 1);
    let after = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(after.next_run_at.unwrap() > now_ms());
    assert_eq!(
        after.last_result.as_deref(),
        Some("ok"),
        "skip 不碰 last_*：之前的运行态保持原样"
    );
    assert!(store.next_due_schedule(now_ms()).await.unwrap().is_none());

    // 原子动作：toggle 翻转、on/off 幂等；隧道不存在 → None
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Toggle)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Toggle)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::On)
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::On)
            .await
            .unwrap(),
        Some(true),
        "on 幂等"
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Off)
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(tunnel, ScheduleAction::Off)
            .await
            .unwrap(),
        Some(false),
        "off 幂等"
    );
    assert_eq!(
        store
            .set_tunnel_enabled_by_id(999_999, ScheduleAction::On)
            .await
            .unwrap(),
        None
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 单隧道上限与随隧道级联删除
#[tokio::test]
async fn schedule_limit_and_cascade() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    // 塞满 16 条（cron 各不相同）
    for hour in 0..super::schedules::MAX_SCHEDULES_PER_TUNNEL {
        store
            .add_schedule(
                sched_spec(tunnel, "on", &format!("0 {hour} * * *")),
                "admin",
            )
            .await
            .unwrap();
    }
    // 第 17 条被拒
    assert!(
        store
            .add_schedule(sched_spec(tunnel, "on", "0 23 * * *"), "admin")
            .await
            .is_err()
    );

    // 删除隧道 → 规则级联消失
    assert!(store.delete_tunnel(tunnel).await.unwrap());
    assert!(store.schedules_for_tunnel(tunnel).await.unwrap().is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

/// fire_schedule：事务化执行（CAS 推进 + 原子动作）、未到期跳过、隧道已删防御
#[tokio::test]
async fn schedule_fire_cas_and_actions() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "toggle", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 未到期 → Skipped，且不产生任何运行态
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );
    let untouched = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert_eq!(untouched.last_result, None);
    assert_eq!(untouched.next_run_at, row.next_run_at);

    // 人工推到到期（模拟「调度器看到它已到期」）→ Applied，toggle 翻转
    store
        .advance_schedule(
            row.id,
            row.next_run_at.unwrap(),
            now_ms() - 1_000,
            "ok",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Applied { enabled: false }
    );
    let fired = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(fired.next_run_at.unwrap() > now_ms(), "执行后重算到未来");
    assert_eq!(fired.last_result.as_deref(), Some("ok"));
    assert_eq!(fired.last_run_at, Some(fired.updated_at));

    // 已推进的规则再 fire → Skipped（同一时刻不会重复执行）
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );

    // 隧道删除 → 规则级联消失 → Skipped（防御路径）
    assert!(store.delete_tunnel(tunnel).await.unwrap());
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 暂停窗口的 D3 不变量（store 边界）：暂停期间滚动重算不执行，恢复后没有可补的到期规则
///
/// 调度器 tick 在暂停分支调用 `skip_overdue`（schedule.rs）；这里直接在 store 层验证
/// 该调用序列的端到端效果：到期规则被滚动 → 隧道状态不变 → fire 回 Skipped。
#[tokio::test]
async fn schedule_pause_window_never_fires() {
    let (store, dir) = temp_store().await;
    let tunnel = temp_tunnel(&store).await;

    let row = store
        .add_schedule(sched_spec(tunnel, "off", "*/10 * * * *"), "admin")
        .await
        .unwrap();

    // 暂停窗口内规则到期（人工推到过去，模拟停机 / 暂停期间积累）
    let due = now_ms() - 60_000;
    store
        .advance_schedule(row.id, row.next_run_at.unwrap(), due, "ok", None)
        .await
        .unwrap();

    // 暂停分支：滚动重算，不执行动作
    assert_eq!(store.skip_overdue(now_ms()).await.unwrap(), 1);
    let rolled = store.schedule_by_id(row.id).await.unwrap().unwrap();
    assert!(
        rolled.next_run_at.unwrap() > now_ms(),
        "next_run_at 已滚到未来"
    );
    assert_eq!(
        store.tunnel_by_id(tunnel).await.unwrap().unwrap().enabled,
        1,
        "隧道状态不变"
    );

    // 恢复：库里没有 overdue 规则，fire 只能返回 Skipped（不补执行）
    assert!(store.next_due_schedule(now_ms()).await.unwrap().is_none());
    assert_eq!(
        store.fire_schedule(row.id).await.unwrap(),
        FireOutcome::Skipped
    );
    assert_eq!(
        store.tunnel_by_id(tunnel).await.unwrap().unwrap().enabled,
        1
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 19 册（ADR-019）：域名隧道 protocol 默认值双轨、校验、PATCH 与 bundle v10
#[tokio::test]
async fn domain_tunnel_protocol_defaults_validation_patch_and_bundle() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();

    let spec = |name: &'static str,
                kind: &'static str,
                host: &'static str,
                port: u16,
                protocol: Option<&'static str>| TunnelSpec {
        client_id: client,
        name,
        kind,
        public_port: port,
        sni_host: host,
        target_host: "127.0.0.1",
        target_port: 8080,
        allow_cidrs: "",
        deny_cidrs: "",
        allow_countries: "",
        deny_countries: "",
        rate_kbps: 0,
        max_conns: 0,
        log_denied: -1,
        proxy_proto: "none",
        protocol,
    };

    // D2：sni 未传 protocol 时新建填 both；显式传值按值落库
    let default_sni = store
        .add_tunnel_full(spec("site-default", "sni", "a.example.com", 20_100, None))
        .await
        .unwrap();
    assert_eq!(
        store
            .tunnel_by_id(default_sni)
            .await
            .unwrap()
            .unwrap()
            .protocol,
        "both",
        "新建域名隧道缺省必须两者都接受，不能退回 DB 默认 tls"
    );
    let http_sni = store
        .add_tunnel_full(spec(
            "site-http",
            "sni",
            "b.example.com",
            20_100,
            Some("http"),
        ))
        .await
        .unwrap();
    assert_eq!(
        store
            .tunnel_by_id(http_sni)
            .await
            .unwrap()
            .unwrap()
            .protocol,
        "http"
    );

    // 非 sni：默认/显式 tls 通过，传非 tls 一律 422（TunnelInvalid）
    let tcp = store
        .add_tunnel_full(spec("ssh", "tcp", "", 20_101, None))
        .await
        .unwrap();
    assert_eq!(
        store.tunnel_by_id(tcp).await.unwrap().unwrap().protocol,
        "tls"
    );
    assert!(
        store
            .add_tunnel_full(spec("tcp-tls", "tcp", "", 20_102, Some("tls")))
            .await
            .is_ok()
    );
    for bad in ["http", "both"] {
        let err = store
            .add_tunnel_full(spec("tcp-bad", "tcp", "", 20_103, Some(bad)))
            .await
            .unwrap_err();
        assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");
    }
    let err = store
        .add_tunnel_full(spec(
            "site-bad",
            "sni",
            "c.example.com",
            20_100,
            Some("udp"),
        ))
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");

    // D5-B：PATCH 可改协议（只影响路由过滤）；非法值/非 sni 改 http 拒绝且不留半更新
    assert!(
        store
            .patch_tunnel(
                http_sni,
                TunnelPatch {
                    protocol: Some("tls"),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .tunnel_by_id(http_sni)
            .await
            .unwrap()
            .unwrap()
            .protocol,
        "tls"
    );
    let err = store
        .patch_tunnel(
            http_sni,
            TunnelPatch {
                protocol: Some("bogus"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("protocol"), "{err}");
    let err = store
        .patch_tunnel(
            tcp,
            TunnelPatch {
                protocol: Some("http"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("protocol"), "{err}");
    assert_eq!(
        store
            .tunnel_by_id(http_sni)
            .await
            .unwrap()
            .unwrap()
            .protocol,
        "tls"
    );

    // bundle v10 导出带 protocol；导入保持；旧 bundle 缺该键按 tls 还原
    assert!(
        store
            .set_tunnel_protocol(http_sni, Some("http"))
            .await
            .unwrap()
    );
    let bundle = store.export_config().await.unwrap();
    assert_eq!(bundle.version, 10);
    let exported = bundle
        .tunnels
        .iter()
        .find(|tunnel| tunnel.name == "site-http")
        .expect("导出应包含 site-http");
    assert_eq!(exported.protocol, "http");

    let (other_store, other_dir) = temp_store().await;
    other_store.import_config(&bundle).await.unwrap();
    let imported = other_store
        .tunnels()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.name == "site-http")
        .expect("导入应恢复 site-http");
    assert_eq!(imported.protocol, "http");

    let mut old = serde_json::to_value(&bundle).unwrap();
    for tunnel in old["tunnels"].as_array_mut().unwrap() {
        tunnel.as_object_mut().unwrap().remove("protocol");
    }
    let old_bundle: ConfigBundle = serde_json::from_value(old).unwrap();
    let (old_store, old_dir_2) = temp_store().await;
    old_store.import_config(&old_bundle).await.unwrap();
    let restored = old_store
        .tunnels()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.name == "site-http")
        .expect("旧 bundle 导入应恢复 site-http");
    assert_eq!(
        restored.protocol, "tls",
        "旧 bundle 缺 protocol 按 tls 还原"
    );

    let _ = std::fs::remove_dir_all(other_dir);
    let _ = std::fs::remove_dir_all(old_dir_2);
    let _ = std::fs::remove_dir_all(dir);
}
