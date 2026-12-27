//! 配置导出/导入（DB 备份与迁移、配置快照与回滚）
//!
//! 所有读写都收敛到「连接」级别（`export_config_on` / `import_config_on`），
//! 这样快照可以落在**与配置变更同一个事务**里：要么配置和快照一起生效，
//! 要么一起回滚，不会出现「配置改了但快照没记」的错位。

use sqlx::SqliteConnection;

use super::*;

impl Store {
    pub async fn export_config(&self) -> Result<ConfigBundle> {
        let mut conn = self.pool.acquire().await?;
        export_config_on(&mut conn).await
    }

    /// 导入配置快照（按名字/主机+端口 upsert；冲突项跳过并计入 `skipped`）
    ///
    /// 导入后递增配置版本号并落快照（actor 记为 `cli`）。
    pub async fn import_config(&self, bundle: &ConfigBundle) -> Result<ImportReport> {
        self.import_config_as(bundle, "cli", "config import").await
    }

    /// 带 actor/reason 的导入：管理面回滚走这里
    pub async fn import_config_as(
        &self,
        bundle: &ConfigBundle,
        actor: &str,
        reason: &str,
    ) -> Result<ImportReport> {
        let mut tx = self.pool.begin().await?;
        let report = import_config_on(&mut tx, bundle).await?;
        self.record_config_on(&mut tx, actor, reason).await?;
        tx.commit().await?;
        Ok(report)
    }
}

/// 把库里的可配置项读成一份 bundle（连接版，可在事务里调用）
pub(super) async fn export_config_on(conn: &mut SqliteConnection) -> Result<ConfigBundle> {
    // ORDER BY key：快照按内容判重，顺序不稳会让「没变」被误判成「变了」
    let settings =
        sqlx::query_as::<_, (String, String)>("SELECT key, value FROM settings ORDER BY key")
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .map(|(key, value)| SettingEntry { key, value })
            .collect();
    let endpoints = sqlx::query_as::<_, EndpointRow>(
        "SELECT id, name, listen, methods, enabled FROM bridge_endpoints ORDER BY name",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| EndpointExport {
        name: row.name,
        listen: row.listen,
        methods: row.methods,
        enabled: row.enabled,
    })
    .collect();
    // 只导出真实客户端：「服务端自身」是启动时自动补齐的内置归属（`kind='local'`），
    // 导入方打开库时同样会补齐一条，写进 bundle 只会让导入端去覆盖一行没有凭据的记录
    let clients = sqlx::query_as::<_, ClientRow>(
        "SELECT id, name, kind, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                client_hostname, last_carrier, last_peer, online, last_seen_at, created_at
         FROM clients WHERE kind = 'remote' ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| ClientExport {
        kind: row.kind,
        name: row.name,
        token_hash: row.token_hash,
        token_prev_hash: row.token_prev_hash,
        token_prev_at: row.token_prev_at,
        enroll_expires_at: row.enroll_expires_at,
        enrolled_at: row.enrolled_at,
        token_expires_at: row.token_expires_at,
        policy_json: row.policy_json,
        enabled: row.enabled,
        remark: row.remark,
        created_at: row.created_at,
    })
    .collect();
    let tunnels = sqlx::query_as::<_, TunnelExportRow>(
        "SELECT c.name AS client, t.name AS name, t.kind AS kind, t.public_port AS public_port,
                t.sni_host AS sni_host, t.protocol AS protocol, t.target_host AS target_host,
                t.target_port AS target_port, t.enabled AS enabled,
                t.allow_cidrs AS allow_cidrs, t.deny_cidrs AS deny_cidrs,
                t.allow_countries AS allow_countries, t.deny_countries AS deny_countries,
                t.rate_kbps AS rate_kbps, t.max_conns AS max_conns,
                t.log_denied AS log_denied, t.proxy_proto AS proxy_proto
         FROM tunnels t JOIN clients c ON c.id = t.client_id ORDER BY t.id",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|row| TunnelExport {
        client: row.client,
        name: row.name,
        kind: row.kind,
        public_port: row.public_port,
        sni_host: row.sni_host,
        protocol: row.protocol,
        target_host: row.target_host,
        target_port: row.target_port,
        enabled: row.enabled,
        allow_cidrs: row.allow_cidrs,
        deny_cidrs: row.deny_cidrs,
        allow_countries: row.allow_countries,
        deny_countries: row.deny_countries,
        rate_kbps: row.rate_kbps,
        max_conns: row.max_conns,
        log_denied: row.log_denied,
        proxy_proto: row.proxy_proto,
    })
    .collect();

    Ok(ConfigBundle {
        // v10：隧道条目补 `protocol`（域名隧道协议 tls / http / both；旧文件按 tls）。
        // v9：隧道条目补 `log_denied`（拒绝连接入表三态，-1 = 跟随全局）。
        // v8：隧道条目补 `max_conns`（隧道级并发上限，0 = 不限）。
        // v7：客户端条目补 `kind`——`local`（服务端自身）不进 bundle，导入端跳过
        // 内置归属，避免把一行没有凭据的内置记录写成有凭据的普通行。
        // v6：隧道条目补上 PROXY protocol 注入模式（proxy_proto）。
        // v5：隧道条目补上数据面国家黑白名单（allow_countries / deny_countries）。
        // v4：ADR-016 把握手路径升为 settings.bridge_path，端点不再导出 `path`。
        // 旧文件照样能读：端点里多余的 `path` 键被 serde 忽略，设置里的 bridge_path 随
        // `settings` 一起回滚。
        //
        // v3：`carriers` 换成 `endpoints`（方式跟着接入点走，ADR-015）。
        // v2：隧道条目补上 sni_host / allow_cidrs / deny_cidrs / rate_kbps。
        // v1 文件照样能读（新字段 serde default），但 v1 的导出**不含**这些字段，
        // 用它回滚会把 sni 隧道的分流与 ACL 抹掉。
        version: 10,
        exported_at: now_ms(),
        settings,
        endpoints,
        clients,
        tunnels,
    })
}

/// 导出用的隧道行：JOIN 出来的客户端名 + 全部隧道字段
///
/// 单独一个结构体而不是 `(String, String, …)` 元组：字段加到第 16 个时，元组的
/// `FromRow` 实现已经到上限，而且逐位解构读不出哪个位置是哪一列。
#[derive(sqlx::FromRow)]
struct TunnelExportRow {
    client: String,
    name: String,
    kind: String,
    public_port: i64,
    sni_host: String,
    protocol: String,
    target_host: String,
    target_port: i64,
    enabled: i64,
    allow_cidrs: String,
    deny_cidrs: String,
    allow_countries: String,
    deny_countries: String,
    rate_kbps: i64,
    max_conns: i64,
    log_denied: i64,
    proxy_proto: String,
}

/// 导入实现（连接版，可在事务里调用）；**不**递增版本号，由调用方决定
pub(super) async fn import_config_on(
    conn: &mut SqliteConnection,
    bundle: &ConfigBundle,
) -> Result<ImportReport> {
    let mut report = ImportReport::default();

    for entry in &bundle.settings {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(&entry.key)
        .bind(&entry.value)
        .execute(&mut *conn)
        .await?;
        report.settings += 1;
    }

    for endpoint in &bundle.endpoints {
        // 握手路径是服务器级设置（ADR-016），随 settings 一起导出/导入；
        // 端点只保存监听与方式，旧快照里的 `path` 字段被 serde 忽略。
        let result = sqlx::query(
            "INSERT INTO bridge_endpoints (name, listen, methods, enabled)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET
                 listen = excluded.listen,
                 methods = excluded.methods, enabled = excluded.enabled",
        )
        .bind(&endpoint.name)
        .bind(&endpoint.listen)
        .bind(&endpoint.methods)
        .bind(endpoint.enabled)
        .execute(&mut *conn)
        .await;
        match result {
            Ok(_) => report.endpoints += 1,
            Err(err) => report
                .skipped
                .push(format!("endpoint:{} ({err})", endpoint.name)),
        }
    }

    for client in &bundle.clients {
        // 内置归属不能从 bundle 里恢复：它是开库时补齐的内置行，没有凭据。
        // 旧 bundle（v6 及以前没有 `kind` 键）如果手工构造了同名行，会命中
        // `ON CONFLICT(name)` 把内置行写成「有凭据的 local 行」——按名称一并拦掉。
        if client.kind == LOCAL_CLIENT_KIND || client.name == LOCAL_CLIENT_NAME {
            report.skipped.push(format!(
                "client:{}（内置归属不可导入，由开库自动补齐）",
                client.name
            ));
            continue;
        }
        let result = sqlx::query(
            "INSERT INTO clients
                (name, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                 enrolled_at, token_expires_at, policy_json, enabled, remark, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET
                 token_hash = excluded.token_hash, token_prev_hash = excluded.token_prev_hash,
                 token_prev_at = excluded.token_prev_at,
                 enroll_expires_at = excluded.enroll_expires_at,
                 enrolled_at = excluded.enrolled_at,
                 token_expires_at = excluded.token_expires_at,
                 policy_json = excluded.policy_json, enabled = excluded.enabled,
                 remark = excluded.remark",
        )
        .bind(&client.name)
        .bind(&client.token_hash)
        .bind(&client.token_prev_hash)
        .bind(client.token_prev_at)
        .bind(client.enroll_expires_at)
        .bind(client.enrolled_at)
        .bind(client.token_expires_at)
        .bind(&client.policy_json)
        .bind(client.enabled)
        .bind(&client.remark)
        .bind(client.created_at)
        .execute(&mut *conn)
        .await;
        match result {
            Ok(_) => report.clients += 1,
            Err(err) => {
                report
                    .skipped
                    .push(format!("client:{} ({err})", client.name));
            }
        }
    }

    for tunnel in &bundle.tunnels {
        let client: Option<i64> = sqlx::query_scalar("SELECT id FROM clients WHERE name = ?")
            .bind(&tunnel.client)
            .fetch_optional(&mut *conn)
            .await?;
        let Some(client_id) = client else {
            report.skipped.push(format!(
                "tunnel:{}@{} (客户端不存在)",
                tunnel.name, tunnel.client
            ));
            continue;
        };
        // 国家码与单条写入同一套归一化：非法就跳过这条，不落一个「永远拒绝一切」的规则
        let allow_countries = match crate::geo::normalize_list(&tunnel.allow_countries) {
            Ok(value) => value,
            Err(err) => {
                report
                    .skipped
                    .push(format!("tunnel:{}@{} ({err})", tunnel.name, tunnel.client));
                continue;
            }
        };
        let deny_countries = match crate::geo::normalize_list(&tunnel.deny_countries) {
            Ok(value) => value,
            Err(err) => {
                report
                    .skipped
                    .push(format!("tunnel:{}@{} ({err})", tunnel.name, tunnel.client));
                continue;
            }
        };
        // 与 `add_tunnel_full` 同一口径：写入前归一化大小写，否则两条只差大小写的
        // sni 隧道会互相覆盖路由（复审 R9）
        let sni_host = tunnel.sni_host.trim().to_ascii_lowercase();
        let Ok(port) = u16::try_from(tunnel.public_port) else {
            report.skipped.push(format!(
                "tunnel:{}@{} (对外端口非法: {})",
                tunnel.name, tunnel.client, tunnel.public_port
            ));
            continue;
        };
        // 端口冲突用新增/改端口同一套四层协议规则（`port_conflict_on`）；导入是
        // (client_id, name) 上的 upsert，先找到自身行并从冲突判定里排除。
        let existing: Option<i64> =
            sqlx::query_scalar("SELECT id FROM tunnels WHERE client_id = ? AND name = ?")
                .bind(client_id)
                .bind(&tunnel.name)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some((kind, name, owner)) =
            super::tunnels::port_conflict_on(&mut *conn, &tunnel.kind, port, &sni_host, existing)
                .await?
        {
            report.skipped.push(format!(
                "tunnel:{}@{} (对外端口 {}:{} 已被隧道 {name}（类型 {kind}，客户端 {owner}）占用)",
                tunnel.name, tunnel.client, tunnel.kind, port
            ));
            continue;
        }
        let result = sqlx::query(
            "INSERT INTO tunnels
                (client_id, name, kind, public_port, sni_host, protocol, target_host, target_port,
                 enabled, state, created_at, allow_cidrs, deny_cidrs, allow_countries,
                 deny_countries, rate_kbps, max_conns, log_denied, proxy_proto)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(client_id, name) DO UPDATE SET
                 kind = excluded.kind, public_port = excluded.public_port,
                 sni_host = excluded.sni_host, protocol = excluded.protocol,
                 target_host = excluded.target_host, target_port = excluded.target_port,
                 enabled = excluded.enabled,
                 allow_cidrs = excluded.allow_cidrs, deny_cidrs = excluded.deny_cidrs,
                 allow_countries = excluded.allow_countries,
                 deny_countries = excluded.deny_countries,
                 rate_kbps = excluded.rate_kbps,
                 max_conns = excluded.max_conns,
                 log_denied = excluded.log_denied,
                 proxy_proto = excluded.proxy_proto",
        )
        .bind(client_id)
        .bind(&tunnel.name)
        .bind(&tunnel.kind)
        .bind(i64::from(port))
        .bind(&sni_host)
        .bind(if tunnel.kind == "sni" {
            match tunnel.protocol.trim() {
                "http" => "http",
                "both" => "both",
                _ => "tls",
            }
        } else {
            // 非 sni 隧道协议恒 tls；旧 bundle 缺该键经 serde 默认也是 tls
            "tls"
        })
        .bind(&tunnel.target_host)
        .bind(tunnel.target_port)
        .bind(tunnel.enabled)
        .bind(now_ms())
        .bind(tunnel.allow_cidrs.trim())
        .bind(tunnel.deny_cidrs.trim())
        .bind(allow_countries)
        .bind(deny_countries)
        .bind(tunnel.rate_kbps.max(0))
        // 与 store 的校验保持同一区间：导入是「按文件恢复」，越界值按 0（不限）落库，
        // 而不是让整条隧道被跳过——恢复现场时丢一条隧道比丢一个上限严重得多。
        // UDP 隧道该列恒为 0：它的容量由 `max_udp_sessions_per_tunnel` 控制。
        .bind(if tunnel.kind == "udp" {
            0
        } else {
            tunnel.max_conns.clamp(0, MAX_TUNNEL_CONNS)
        })
        // 三态夹到最近的合法值（负数 → -1 跟随全局，正数 → 1 强制记录），而不是
        // 让整条隧道被跳过：一个可选字段写坏了不该连带丢掉端口与 ACL
        .bind(tunnel.log_denied.clamp(-1, 1))
        // 非法模式按 none 导入：整条隧道跳过比丢一个可选字段代价大得多
        .bind(
            frl_proto::stream::ProxyMode::parse(&tunnel.proxy_proto)
                .unwrap_or_default()
                .as_str(),
        )
        .execute(&mut *conn)
        .await;
        match result {
            Ok(_) => report.tunnels += 1,
            Err(err) => report
                .skipped
                .push(format!("tunnel:{}@{} ({err})", tunnel.name, tunnel.client)),
        }
    }

    Ok(report)
}
