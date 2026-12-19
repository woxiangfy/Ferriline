//! API 令牌仓储测试（F4）：只存哈希、名称唯一、吊销/过期语义与使用记录。

use super::temp_store;
use crate::store::{ApiTokenNameTaken, now_ms};

#[tokio::test]
async fn token_rows_store_hash_and_enforce_unique_name() {
    let (store, dir) = temp_store().await;
    let now = now_ms();
    let id = store
        .create_api_token(
            "probe",
            "deadbeef",
            r#"["health:read","metrics:read"]"#,
            "admin",
            Some(now + 60_000),
        )
        .await
        .unwrap();
    let row = store
        .api_token_by_id(id)
        .await
        .unwrap()
        .expect("刚创建的行");
    assert_eq!(row.name, "probe");
    assert_eq!(row.scopes, r#"["health:read","metrics:read"]"#);
    assert_eq!(row.created_by, "admin");
    assert!(row.is_active(now));
    assert_eq!(row.status(now), "active");
    assert_eq!(
        store
            .api_token_by_hash("deadbeef")
            .await
            .unwrap()
            .unwrap()
            .id,
        id
    );
    assert!(store.api_token_by_hash("missing").await.unwrap().is_none());

    // 重名：错误可下转为 ApiTokenNameTaken（接口据此 400）
    let err = store
        .create_api_token("probe", "otherhash", r#"["tunnels:write"]"#, "cli", None)
        .await
        .expect_err("同名必须失败");
    assert!(err.downcast_ref::<ApiTokenNameTaken>().is_some(), "{err}");
    assert_eq!(store.api_tokens().await.unwrap().len(), 1);

    // 到期即不活跃；status 区分 expired / revoked
    assert!(!row.is_active(now + 60_000));
    assert_eq!(row.status(now + 60_000), "expired");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn revoke_is_idempotent_and_touch_records_last_use() {
    let (store, dir) = temp_store().await;
    let id = store
        .create_api_token("ci", "hash-ci", r#"["health:read"]"#, "cli", None)
        .await
        .unwrap();
    let at = now_ms();
    store
        .touch_api_token(id, at + 1, Some("203.0.113.9"))
        .await
        .unwrap();
    let row = store.api_token_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.last_used_at, Some(at + 1));
    assert_eq!(row.last_used_ip.as_deref(), Some("203.0.113.9"));
    assert!(row.is_active(at + 2));

    assert!(
        store.revoke_api_token(id, at + 3).await.unwrap(),
        "首次吊销应改行"
    );
    assert!(
        !store.revoke_api_token(id, at + 4).await.unwrap(),
        "幂等：不再改行"
    );
    let row = store.api_token_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.revoked_at, Some(at + 3), "吊销时间不被第二次覆盖");
    assert!(!row.is_active(at + 5));
    assert_eq!(row.status(at + 5), "revoked");

    // 不存在的 id 吊销返回 false，不报错
    assert!(!store.revoke_api_token(9_999, at).await.unwrap());
    let _ = std::fs::remove_dir_all(dir);
}
