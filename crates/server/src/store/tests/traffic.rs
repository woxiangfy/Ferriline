//! 流量分层采样、查询与清理测试。

use super::temp_store;
use crate::store::{TrafficDelta, TrafficTier};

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
