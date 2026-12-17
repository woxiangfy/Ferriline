//! 客户端与接入码凭据测试（令牌轮换宽限期、改名冲突、级联删除）。

use super::temp_store;
use crate::store::{ColumnConflict, now_ms};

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
