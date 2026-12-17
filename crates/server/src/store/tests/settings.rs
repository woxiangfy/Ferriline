//! 设置项读写与事务化批量写测试。

use super::temp_store;

#[tokio::test]
async fn settings_roundtrip() {
    let (store, dir) = temp_store().await;
    assert!(store.setting("public_host").await.unwrap().is_none());
    assert_eq!(
        store.public_host().await.unwrap(),
        "127.0.0.1",
        "未设置时只回退 loopback，不读环境变量"
    );
    store
        .set_setting("public_host", "ferriline.example.com")
        .await
        .unwrap();
    assert_eq!(
        store.setting("public_host").await.unwrap().as_deref(),
        Some("ferriline.example.com")
    );
    assert_eq!(store.public_host().await.unwrap(), "ferriline.example.com");
    // 历史 / 绕过写入校验留下的空值按未设置处理
    store.set_setting("public_host", "  ").await.unwrap();
    assert_eq!(store.public_host().await.unwrap(), "127.0.0.1");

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
