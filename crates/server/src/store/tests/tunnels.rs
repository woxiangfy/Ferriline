//! 隧道测试（CRUD、冲突、参数校验、PATCH 原子性、并发上限、拒绝入表、域名协议、端口占用）。

use super::temp_store;
use crate::store::{
    ConfigBundle, ConnLogEntry, ConnLogFilter, MAX_TUNNEL_CONNS, STAGE_CONN, TunnelConflict,
    TunnelInvalid, TunnelPatch, TunnelSpec, now_ms,
};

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
        remote: "127.0.0.1:5555".parse().unwrap(),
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
            .patch_tunnel(
                tunnel,
                TunnelPatch {
                    target_host: Some("10.0.0.5"),
                    target_port: Some(2222),
                    ..Default::default()
                },
            )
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
        .patch_tunnel(
            tunnel,
            TunnelPatch {
                public_port: Some(20_011),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelConflict>().is_some());
    assert!(err.to_string().contains("已被隧道 web"), "实际错误: {err}");

    // F3 回归：name 与冲突端口一起提交时，报冲突之后 name 不能已经落库
    let err = store
        .patch_tunnel(
            tunnel,
            TunnelPatch {
                name: Some("renamed"),
                public_port: Some(20_011),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelConflict>().is_some());
    let row = store.tunnel_by_id(tunnel).await.unwrap().unwrap();
    assert_eq!(row.name, "ssh", "冲突返回后 name 不应被改动");
    assert_eq!(row.public_port, 20_010, "冲突返回后端口不应被改动");

    // 启用/禁用与删除
    assert!(
        store
            .patch_tunnel(
                tunnel,
                TunnelPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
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
        .patch_tunnel(
            tcp,
            TunnelPatch {
                public_port: Some(20_031),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "tcp 改到 sni 占着的端口应冲突: {err}"
    );

    // sni 改到 tcp 占着的端口同样冲突
    let err = store
        .patch_tunnel(
            site_a,
            TunnelPatch {
                public_port: Some(20_030),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "sni 改到 tcp 占着的端口应冲突: {err}"
    );

    // 同域名的两条 sni 仍然冲突
    let err = store
        .patch_tunnel(
            site_a2,
            TunnelPatch {
                public_port: Some(20_031),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<TunnelConflict>().is_some(),
        "同域名的 sni 改到同一端口应冲突: {err}"
    );

    // 不同域名的两条 sni 本来就该共用端口：改端口不能误报冲突
    assert!(
        store
            .patch_tunnel(
                site_b,
                TunnelPatch {
                    public_port: Some(20_031),
                    ..Default::default()
                },
            )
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
            .patch_tunnel(
                dns,
                TunnelPatch {
                    public_port: Some(20_030),
                    ..Default::default()
                },
            )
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
        .patch_tunnel(
            tunnel,
            TunnelPatch {
                name: Some(" "),
                ..Default::default()
            },
        )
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
        .patch_tunnel(
            id,
            TunnelPatch {
                proxy_proto: Some("bogus"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelInvalid>().is_some(), "{err}");
    assert!(
        store
            .patch_tunnel(
                id,
                TunnelPatch {
                    proxy_proto: Some("v2"),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store.tunnel_by_id(id).await.unwrap().unwrap().proxy_proto,
        "v2"
    );
    assert!(
        !store
            .patch_tunnel(
                999_999,
                TunnelPatch {
                    proxy_proto: Some("v1"),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        "不存在的隧道返回 false"
    );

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
/// 回归点：`patch_tunnel` 尾部早先是「碰到并发上限字段就提前 `return`」，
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

/// 回归：两个并发 PATCH 各改一部分字段时不能互相覆盖（丢更新）
///
/// 旧实现是「读-改-写 + 无条件 UPDATE」：两个请求都在对方写之前读到旧值，后提交的
/// 那个把前一个刚改的字段又写回旧值。现在 `patch_tunnel` 在 `BEGIN IMMEDIATE` 事务内
/// 读-合并-校验-写，并发 PATCH 被写锁串行化，后一个必然读到前一个已提交的结果。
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
        store.patch_tunnel(
            1,
            TunnelPatch {
                allow_cidrs: Some("10.0.0.0/8"),
                ..Default::default()
            },
        ),
        store.patch_tunnel(
            1,
            TunnelPatch {
                allow_countries: Some("CN"),
                rate_kbps: Some(2048),
                ..Default::default()
            },
        ),
    );
    assert!(allow.unwrap(), "白名单更新必须命中");
    assert!(geo.unwrap(), "国家名单/限速更新必须命中");

    let row = store.tunnel_by_id(1).await.unwrap().unwrap();
    assert_eq!(row.allow_cidrs, "10.0.0.0/8", "并发更新不能丢掉白名单");
    assert_eq!(row.allow_countries, "CN", "并发更新不能丢掉国家名单");
    assert_eq!(row.rate_kbps, 2048, "并发更新不能丢掉限速");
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
            .patch_tunnel(
                http_sni,
                TunnelPatch {
                    protocol: Some("http"),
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

/// 导入的端口冲突与新增/改端口同一套四层协议规则：tcp 与 sni 同端口必须跳过并写明
/// 占用者；同一条隧道重复导入（upsert）要排除自身，不能被自己判成冲突
#[tokio::test]
async fn import_skips_cross_kind_port_conflicts_but_excludes_self_on_upsert() {
    let (source, source_dir) = temp_store().await;
    let (client, _) = source.add_client("box", None, None, None).await.unwrap();
    source
        .add_tunnel(client, "web", "tcp", 18_001, "127.0.0.1", 80)
        .await
        .unwrap();
    let mut bundle = source.export_config().await.unwrap();
    let mut sni = bundle.tunnels[0].clone();
    sni.name = "web-sni".to_string();
    sni.kind = "sni".to_string();
    sni.sni_host = "site.example.com".to_string();
    bundle.tunnels.push(sni);
    // udp 与 tcp 可共用端口，不应被误判成冲突
    let mut udp = bundle.tunnels[0].clone();
    udp.name = "dns".to_string();
    udp.kind = "udp".to_string();
    udp.target_port = 53;
    bundle.tunnels.push(udp);
    // 超 u16 范围的端口连库都进不去，直接记 skipped
    let mut bad_port = bundle.tunnels[0].clone();
    bad_port.name = "bad-port".to_string();
    bad_port.public_port = 70_000;
    bundle.tunnels.push(bad_port);

    let (target, target_dir) = temp_store().await;
    let report = target.import_config(&bundle).await.unwrap();
    assert_eq!(
        report.tunnels, 2,
        "tcp 与 udp 应导入，sni 与非法端口跳过：{:?}",
        report.skipped
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|line| line.contains("web-sni@box") && line.contains("已被隧道 web")),
        "跨类型同端口应跳过并写明占用者：{:?}",
        report.skipped
    );
    assert!(
        report
            .skipped
            .iter()
            .any(|line| line.contains("bad-port@box") && line.contains("对外端口非法")),
        "非法端口应记录原因：{:?}",
        report.skipped
    );
    let names: Vec<String> = target
        .tunnels()
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.name)
        .collect();
    assert!(names.contains(&"web".to_string()));
    assert!(names.contains(&"dns".to_string()));
    assert!(!names.contains(&"web-sni".to_string()));

    // 重复导入同一份 bundle：已有同名隧道走 upsert 不应把自己判成冲突
    let report = target.import_config(&bundle).await.unwrap();
    assert_eq!(report.tunnels, 2, "upsert 应排除自身：{:?}", report.skipped);
    assert!(
        report
            .skipped
            .iter()
            .any(|line| line.contains("web-sni@box")),
        "sni 仍与 tcp 冲突：{:?}",
        report.skipped
    );

    let _ = std::fs::remove_dir_all(source_dir);
    let _ = std::fs::remove_dir_all(target_dir);
}

/// 单入口事务：一次 PATCH 带齐所有字段组时全部落库；任一冲突整条回滚、不留半更新
#[tokio::test]
async fn patch_tunnel_writes_all_field_groups_atomically() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();
    let id = store
        .add_tunnel_full(TunnelSpec {
            client_id: client,
            name: "site",
            kind: "sni",
            public_port: 20_200,
            sni_host: "a.example.com",
            target_host: "127.0.0.1",
            target_port: 8443,
            allow_cidrs: "",
            deny_cidrs: "",
            allow_countries: "",
            deny_countries: "",
            rate_kbps: 0,
            proxy_proto: "none",
            max_conns: 0,
            log_denied: -1,
            protocol: Some("both"),
        })
        .await
        .unwrap();
    let blocker = store
        .add_tunnel(client, "blocker", "tcp", 20_201, "127.0.0.1", 80)
        .await
        .unwrap();

    assert!(
        store
            .patch_tunnel(
                id,
                TunnelPatch {
                    name: Some("site-renamed"),
                    public_port: Some(20_202),
                    target_host: Some("10.0.0.5"),
                    target_port: Some(9443),
                    enabled: Some(false),
                    allow_cidrs: Some(" 10.0.0.0/8 "),
                    deny_cidrs: Some("10.9.0.0/16"),
                    allow_countries: Some("cn,hk"),
                    deny_countries: Some("RU"),
                    rate_kbps: Some(512),
                    max_conns: Some(32),
                    log_denied: Some(1),
                    proxy_proto: Some("v1"),
                    protocol: Some("http"),
                },
            )
            .await
            .unwrap()
    );
    let row = store.tunnel_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.name, "site-renamed");
    assert_eq!(row.public_port, 20_202);
    assert_eq!(row.target_host, "10.0.0.5");
    assert_eq!(row.target_port, 9443);
    assert_eq!(row.enabled, 0);
    assert_eq!(row.allow_cidrs, "10.0.0.0/8");
    assert_eq!(row.deny_cidrs, "10.9.0.0/16");
    assert_eq!(row.allow_countries, "CN,HK");
    assert_eq!(row.deny_countries, "RU");
    assert_eq!(row.rate_kbps, 512);
    assert_eq!(row.max_conns, 32);
    assert_eq!(row.log_denied, 1);
    assert_eq!(row.proxy_proto, "v1");
    assert_eq!(row.protocol, "http");

    // 端口被占 + 其余字段全合法：整条 PATCH 失败，任何字段都不能变
    let err = store
        .patch_tunnel(
            id,
            TunnelPatch {
                name: Some("should-not-apply"),
                public_port: Some(20_201),
                target_port: Some(22),
                enabled: Some(true),
                allow_cidrs: Some(""),
                max_conns: Some(0),
                log_denied: Some(0),
                proxy_proto: Some("none"),
                protocol: Some("tls"),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<TunnelConflict>().is_some(), "{err}");
    let row = store.tunnel_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.name, "site-renamed", "冲突失败不能留下改名");
    assert_eq!(row.public_port, 20_202, "冲突失败不能留下改端口");
    assert_eq!(row.target_port, 9443);
    assert_eq!(row.enabled, 0);
    assert_eq!(row.allow_cidrs, "10.0.0.0/8");
    assert_eq!(row.max_conns, 32);
    assert_eq!(row.log_denied, 1);
    assert_eq!(row.proxy_proto, "v1");
    assert_eq!(row.protocol, "http");

    // 未参与冲突的隧道保持原样，确认失败方没有副作用
    let other = store.tunnel_by_id(blocker).await.unwrap().unwrap();
    assert_eq!(other.name, "blocker");
    assert_eq!(other.public_port, 20_201);
    let _ = std::fs::remove_dir_all(dir);
}

/// 并发 PATCH 落在不同字段组上也不能互相覆盖（事务串行化读-合并-写）
#[tokio::test]
async fn concurrent_patches_across_groups_keep_both_fields() {
    let (store, dir) = temp_store().await;
    let (client, _) = store.add_client("edge", None, None, None).await.unwrap();
    let id = store
        .add_tunnel(client, "web", "tcp", 20_210, "127.0.0.1", 8080)
        .await
        .unwrap();

    let (renamed, limited) = tokio::join!(
        store.patch_tunnel(
            id,
            TunnelPatch {
                name: Some("web-renamed"),
                ..Default::default()
            },
        ),
        store.patch_tunnel(
            id,
            TunnelPatch {
                enabled: Some(false),
                max_conns: Some(16),
                log_denied: Some(0),
                ..Default::default()
            },
        ),
    );
    assert!(renamed.unwrap(), "改名 PATCH 必须命中");
    assert!(limited.unwrap(), "启停/上限 PATCH 必须命中");

    let row = store.tunnel_by_id(id).await.unwrap().unwrap();
    assert_eq!(row.name, "web-renamed", "并发 PATCH 不能丢掉改名");
    assert_eq!(row.enabled, 0, "并发 PATCH 不能丢掉启停");
    assert_eq!(row.max_conns, 16, "并发 PATCH 不能丢掉上限");
    assert_eq!(row.log_denied, 0, "并发 PATCH 不能丢掉拒绝入表");
    let _ = std::fs::remove_dir_all(dir);
}
