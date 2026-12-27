//! 审计与计数测试。

use super::temp_store;
use crate::store::{AuditEntry, now_ms};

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

/// 审计写库失败指标：失败 +1、成功不增
#[tokio::test]
async fn audit_write_failure_increments_metric() {
    let _guard = crate::metrics::test_lock().lock().await;
    let (store, dir) = temp_store().await;
    let entry = AuditEntry {
        at: now_ms(),
        actor: "admin".to_string(),
        action: "client.create".to_string(),
        target: Some("client:1".to_string()),
        detail: None,
        ip: None,
    };
    let before = crate::metrics::audit_write_failed_total();
    store.insert_audit(&entry).await.unwrap();
    assert_eq!(
        crate::metrics::audit_write_failed_total(),
        before,
        "写成功不增"
    );
    store.exec_for_test("DROP TABLE audit_logs").await.unwrap();
    assert!(store.insert_audit(&entry).await.is_err(), "表缺失必须报错");
    assert_eq!(
        crate::metrics::audit_write_failed_total(),
        before + 1,
        "失败必须 +1"
    );
    let _ = std::fs::remove_dir_all(dir);
}
