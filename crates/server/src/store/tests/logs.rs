//! 连接日志测试（分批清理、行数上限、阶段与过滤下推）。

use super::temp_store;
use crate::store::{ConnLogEntry, ConnLogFilter, STAGE_CONN, STAGE_DENIED, now_ms};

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
            remote: format!("127.0.0.1:{}", 9000 + i).parse().unwrap(),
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
        remote: "127.0.0.1:19999".parse().unwrap(),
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

/// 行数上限：只保留最新 N 行，最旧优先删；0 表示不限
#[tokio::test]
async fn trim_connection_logs_keeps_newest_rows() {
    let (store, dir) = temp_store().await;
    let now = now_ms();
    let entries: Vec<ConnLogEntry> = (0..5)
        .map(|i| ConnLogEntry {
            tunnel_id: 1,
            client_id: 1,
            remote: format!("10.0.0.{i}:1").parse().unwrap(),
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
    for newest in ["10.0.0.2:1", "10.0.0.3:1", "10.0.0.4:1"] {
        assert!(
            remotes.contains(&newest),
            "应保留最新行 {newest}: {remotes:?}"
        );
    }
    assert!(!remotes.contains(&"10.0.0.0:1"), "最旧行应被删掉");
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
        remote: "127.0.0.1:1001".parse().unwrap(),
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

/// 写入速率基准（`#[ignore]`）：两档各自新建临时库，每档 20 万行
///
/// 仅写 / 混入每 10ms 一条审计单行写；输出持续行/秒与批延迟 p50/p95/p99，
/// 供采样口径预算与队列容量复核，不进常规门禁。
#[tokio::test]
#[ignore]
async fn bench_connlog_write_rate() {
    use std::time::{Duration, Instant};

    const BATCH: usize = 200;
    const BATCHES: usize = 1000; // 200,000 行
    const WARMUP: usize = 50;
    let template = ConnLogEntry {
        tunnel_id: 1,
        client_id: 1,
        remote: "127.0.0.1:12345".parse().unwrap(),
        started_at: 1,
        ended_at: 2,
        bytes_in: 0,
        bytes_out: 0,
        error: None,
        stage: STAGE_CONN,
    };
    for mixed in [false, true] {
        let (store, dir) = temp_store().await;
        let cancel = tokio_util::sync::CancellationToken::new();
        let audit_task = if mixed {
            let audit_store = store.clone();
            let cancel = cancel.clone();
            Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_millis(10));
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = ticker.tick() => {
                            let _ = audit_store
                                .insert_audit(&crate::store::AuditEntry {
                                    at: now_ms(),
                                    actor: "bench".to_string(),
                                    action: "bench".to_string(),
                                    target: None,
                                    detail: None,
                                    ip: None,
                                })
                                .await;
                        }
                    }
                }
            }))
        } else {
            None
        };
        for _ in 0..WARMUP {
            let batch = vec![template.clone(); BATCH];
            store
                .insert_connection_logs(&batch)
                .await
                .expect("热身写入");
        }
        let started = Instant::now();
        let mut latencies = Vec::with_capacity(BATCHES);
        for _ in 0..BATCHES {
            let batch = vec![template.clone(); BATCH];
            let one = Instant::now();
            store
                .insert_connection_logs(&batch)
                .await
                .expect("批量写入");
            latencies.push(one.elapsed().as_secs_f64() * 1000.0);
        }
        let elapsed = started.elapsed();
        let rows = BATCH * BATCHES;
        let rows_per_sec = rows as f64 / elapsed.as_secs_f64();
        latencies.sort_by(|a, b| a.total_cmp(b));
        let pct = |p: f64| latencies[((latencies.len() - 1) as f64 * p).round() as usize];
        println!(
            "[bench_connlog_write_rate] tier={} rows={rows} elapsed_ms={:.1} rows_per_sec={:.1} batch_ms_p50={:.3} p95={:.3} p99={:.3}",
            if mixed {
                "mixed_audit_10ms"
            } else {
                "write_only"
            },
            elapsed.as_secs_f64() * 1000.0,
            rows_per_sec,
            pct(0.50),
            pct(0.95),
            pct(0.99),
        );
        cancel.cancel();
        if let Some(task) = audit_task {
            let _ = task.await;
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
