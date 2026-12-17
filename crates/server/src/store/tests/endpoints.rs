//! 接入点测试（默认播种、同端口多承载、握手路径）；ADR-015 删除的 carriers 表。

use super::temp_store;
use crate::store::Store;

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
