//! 配置版本、快照与回滚测试。

use super::temp_store;
use crate::store::TunnelSpec;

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
        .patch_tunnel(
            1,
            crate::store::TunnelPatch {
                allow_cidrs: Some(""),
                deny_cidrs: Some(""),
                allow_countries: Some(""),
                deny_countries: Some(""),
                rate_kbps: Some(0),
                ..Default::default()
            },
        )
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
