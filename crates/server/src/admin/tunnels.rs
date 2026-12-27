use super::*;

pub(super) fn tunnel_json(tunnel: &TunnelRow, client_name: &str, local: bool) -> Value {
    json!({
        "id": tunnel.id,
        "client_id": tunnel.client_id,
        "client_name": client_name,
        // 归属是「服务端自身」时前端要换个说法：目标在服务端本机/本网段，不经过客户端
        "client_kind": if local { crate::store::LOCAL_CLIENT_KIND } else { crate::store::REMOTE_CLIENT_KIND },
        "name": tunnel.name,
        "kind": tunnel.kind,
        "public_port": tunnel.public_port,
        "sni_host": tunnel.sni_host,
        "protocol": tunnel.protocol,
        "allow_cidrs": tunnel.allow_cidrs,
        "deny_cidrs": tunnel.deny_cidrs,
        "allow_countries": tunnel.allow_countries,
        "deny_countries": tunnel.deny_countries,
        "rate_kbps": tunnel.rate_kbps,
        "max_conns": tunnel.max_conns,
        // 拒绝连接入表三态：-1 跟随全局 / 0 强制不记 / 1 强制记录
        "log_denied": tunnel.log_denied,
        "proxy_proto": tunnel.proxy_proto,
        "target_host": tunnel.target_host,
        "target_port": tunnel.target_port,
        "target": format!("{}:{}", tunnel.target_host, tunnel.target_port),
        "enabled": tunnel.enabled != 0,
        "state": tunnel.state,
        "last_error": tunnel.last_error,
        "created_at": tunnel.created_at,
    })
}

pub(super) async fn list_tunnels(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let clients = state.store.clients().await?;
    let tunnels = state.store.tunnels().await?;
    let server_stats = state.tunnels.stats().await;
    let names: std::collections::HashMap<i64, (&str, bool)> = clients
        .iter()
        .map(|client| (client.id, (client.name.as_str(), client.is_local())))
        .collect();
    // 先建索引再逐行拼装：逐行 `iter().find()` / `for_tunnel().await` 会退化成
    // O(T²) 且每行取一次锁，隧道上千时列表页明显变慢
    let server_by_tunnel: std::collections::HashMap<i64, &crate::tunnel::TunnelStat> = server_stats
        .iter()
        .map(|stat| (stat.tunnel_id, stat))
        .collect();
    let client_by_tunnel = state.stats.snapshot_all().await;

    // 定时规则汇总（17 册 §6）：一次查询全部分组，不逐隧道查。
    // 下次执行取「启用的规则里最早的一条」，停用的不参与，UI 显示才不会误导。
    let schedule_rows = state.store.schedules().await?;
    // 全局暂停开关（默认 0 = 暂停）：列表页「定时」列要据此明确显示「全局暂停」，
    // 不能让暂停期间仍展示一个看似正常的下次时间
    let schedule_paused = state
        .store
        .setting_i64(crate::schedule::PAUSE_SETTING_KEY, 0)
        .await?
        == 0;
    let mut schedule_by_tunnel: std::collections::HashMap<i64, Vec<&crate::store::ScheduleRow>> =
        std::collections::HashMap::new();
    for row in &schedule_rows {
        schedule_by_tunnel
            .entry(row.tunnel_id)
            .or_default()
            .push(row);
    }

    // 公网主机跟着列表一起给：公网地址 = 它 + 端口，UI 不该为了拼一行地址再拉一次设置
    let public_host = state.store.public_host().await?;

    let mut items = Vec::with_capacity(tunnels.len());
    for tunnel in &tunnels {
        let (client_name, local) = names
            .get(&tunnel.client_id)
            .copied()
            .unwrap_or(("-", false));
        let mut value = tunnel_json(tunnel, client_name, local);
        // 展示用公网地址：域名隧道以绑定域名为入口（`:公网端口`），其余用公网主机 + 端口
        value["public_addr"] = json!(public_addr(
            &public_host,
            &tunnel.kind,
            &tunnel.sni_host,
            tunnel.public_port
        ));
        if let Some(stat) = server_by_tunnel.get(&tunnel.id) {
            value["stats"] = json!(stat);
        }
        if let Some(stat) = client_by_tunnel.get(&(tunnel.client_id, tunnel.id)) {
            value["client_stats"] = json!(stat);
        }
        let rules = schedule_by_tunnel
            .get(&tunnel.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut upcoming: Vec<&crate::store::ScheduleRow> = rules
            .iter()
            .filter(|row| row.is_enabled() && row.next_run_at.is_some())
            .copied()
            .collect();
        upcoming.sort_by_key(|row| row.next_run_at.unwrap_or(i64::MAX));
        value["schedule_count"] = json!(rules.len() as i64);
        value["schedule_enabled"] = json!(upcoming.len() as i64);
        value["schedule_next_at"] = json!(upcoming.first().and_then(|row| row.next_run_at));
        value["schedule_next_action"] = json!(upcoming.first().map(|row| row.action.as_str()));
        value["schedule_paused"] = json!(schedule_paused);
        items.push(value);
    }
    Ok(Json(json!({ "items": items, "public_host": public_host })))
}

/// 列表展示用公网地址：域名隧道用「绑定域名:公网端口」，其余用「公网主机:公网端口」。
///
/// 「公网地址 / 目标」列、管理抽屉与「复制地址」都读 `public_addr`，口径在这里统一；
/// 域名隧道的访问入口是域名（按 SNI / Host 分流），不是服务器公网主机。
fn public_addr(public_host: &str, kind: &str, sni_host: &str, public_port: i64) -> String {
    if kind == "sni" && !sni_host.is_empty() {
        format!("{sni_host}:{public_port}")
    } else {
        format!("{public_host}:{public_port}")
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateTunnel {
    #[serde(default)]
    client_id: Option<i64>,
    #[serde(default)]
    client_name: Option<String>,
    name: String,
    #[serde(default)]
    kind: Option<String>,
    /// 留空则自动分配
    #[serde(default)]
    public_port: Option<u16>,
    /// 只有 `kind=sni` 使用：按该主机名分流
    #[serde(default)]
    sni_host: Option<String>,
    target_host: String,
    target_port: u16,
    #[serde(default)]
    allow_cidrs: Option<String>,
    #[serde(default)]
    deny_cidrs: Option<String>,
    /// ISO 3166-1 alpha-2，逗号分隔（空 = 不限）
    #[serde(default)]
    allow_countries: Option<String>,
    #[serde(default)]
    deny_countries: Option<String>,
    #[serde(default)]
    rate_kbps: Option<i64>,
    /// 隧道级并发连接上限（0 = 不限；UDP 隧道只能为 0）
    #[serde(default)]
    max_conns: Option<i64>,
    /// 拒绝连接入表三态：-1 跟随全局（缺省）/ 0 强制不记 / 1 强制记录
    #[serde(default)]
    log_denied: Option<i64>,
    /// PROXY protocol 注入模式：none / v1 / v2（仅 tcp、sni 有效）
    #[serde(default)]
    proxy_proto: Option<String>,
    /// 域名隧道协议：tls / http / both（sni 缺省 both，其余固定 tls）
    #[serde(default)]
    protocol: Option<String>,
}

pub(super) async fn create_tunnel(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<CreateTunnel>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let client = match (body.client_id, body.client_name.as_deref()) {
        (Some(id), _) => state.store.client_by_id(id).await?,
        (None, Some(name)) => state.store.client_by_name(name).await?,
        (None, None) => None,
    }
    .ok_or_else(|| ApiError::NotFound("客户端不存在（给 client_id 或 client_name）".to_string()))?;

    let name = body.name.trim();
    let kind = body.kind.as_deref().unwrap_or("tcp");
    // 类型、名称、目标、sni_host、来源规则与限速的合法性统一由 store 校验（写库前一次做完），
    // 这里只保留「策略」相关的两道闸门——它们要读安全策略与单客户端覆盖，store 拿不到：
    //
    // 1) 单客户端策略里的 allowed_kinds 在建隧道时就拦住，避免下发后被 客户端拒绝。
    //    判定要看线格式：客户端拿到的是 `StreamKind::Tcp`，不会看到 "sni"。
    if let Some(wire_kind) = frl_proto::stream::stream_kind_of(kind) {
        let client_policy = ClientPolicy::parse(&client.policy_json).unwrap_or_default();
        if !client_policy.kind_allowed(wire_kind.as_str()) {
            return Err(ApiError::Unprocessable(format!(
                "客户端 {} 的策略不允许类型 {}（allowed_kinds={:?}）",
                client.name,
                wire_kind.as_str(),
                client_policy.allowed_kinds
            )));
        }
    }
    // 2) 隧道数上限
    let loaded = state.security.current();
    let existing = state.store.count_tunnels_of_client(client.id).await?;
    if existing >= loaded.settings.max_tunnels_per_client as i64 {
        return Err(ApiError::Unprocessable(format!(
            "客户端 {} 的隧道数已达上限 {}（可在安全策略里调整）",
            client.name, loaded.settings.max_tunnels_per_client
        )));
    }

    let target_host = body.target_host.trim();
    // 先归一化再判断「是否为空」：`" , "` 这种输入不该触发库加载，也不该落库
    let (allow_countries, deny_countries) = normalize_tunnel_countries(
        &state,
        Some(body.allow_countries.as_deref().unwrap_or("")),
        Some(body.deny_countries.as_deref().unwrap_or("")),
    )
    .await?;
    let allow_countries = allow_countries.unwrap_or_default();
    let deny_countries = deny_countries.unwrap_or_default();
    let (id, public_port) = state
        .writer
        .create(
            &state.store,
            crate::allocator::NewTunnel {
                client_id: client.id,
                name,
                kind,
                public_port: body.public_port,
                sni_host: body.sni_host.as_deref().unwrap_or("").trim(),
                target_host,
                target_port: body.target_port,
                allow_cidrs: body.allow_cidrs.as_deref().unwrap_or("").trim(),
                deny_cidrs: body.deny_cidrs.as_deref().unwrap_or("").trim(),
                allow_countries: &allow_countries,
                deny_countries: &deny_countries,
                rate_kbps: body.rate_kbps.unwrap_or(0).max(0),
                max_conns: body.max_conns.unwrap_or(0),
                // 缺省「跟随全局」：显式传值才覆盖，且由 store 校验 -1..=1
                log_denied: body.log_denied.unwrap_or(-1),
                proxy_proto: body.proxy_proto.as_deref().unwrap_or("none").trim(),
                protocol: body.protocol.as_deref(),
            },
        )
        .await?;
    state.tunnels.notify_as(&session.user);
    let tunnel = state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| ApiError::Internal("新建隧道后读回失败".to_string()))?;
    audit_op(
        &state,
        &session,
        &peer,
        "tunnel.create",
        Some(format!("tunnel:{id}")),
        Some(format!(
            "client={} name={name} kind={kind} port={public_port} target={target_host}:{} \
             allow_countries={allow_countries:?} deny_countries={deny_countries:?} \
             max_conns={} log_denied={} protocol={}",
            client.name,
            body.target_port,
            body.max_conns.unwrap_or(0),
            body.log_denied.unwrap_or(-1),
            tunnel.protocol
        )),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(tunnel_json(&tunnel, &client.name, client.is_local())),
    ))
}

pub(super) async fn update_tunnel(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let object = json_object(&body)?;

    let name = object.get("name").and_then(Value::as_str);
    let enabled = object.get("enabled").and_then(Value::as_bool);
    let target_host = object.get("target_host").and_then(Value::as_str);
    let target_port = match object.get("target_port").and_then(Value::as_u64) {
        Some(port) => {
            // 只做 JSON 数字到 u16 的边界检查；`0` 与空主机名由 store 校验（同 CLI 一套规则）
            if port > u16::MAX as u64 {
                return Err(ApiError::Unprocessable("target_port 非法".to_string()));
            }
            Some(port as u16)
        }
        None => None,
    };
    let public_port = match object.get("public_port").and_then(Value::as_u64) {
        Some(port) => {
            if port == 0 || port > u16::MAX as u64 {
                return Err(ApiError::Unprocessable("public_port 非法".to_string()));
            }
            let port = port as u16;
            let range = PortRange::load(&state.store).await?;
            range
                .check_explicit(port)
                .map_err(|err| ApiError::Unprocessable(err.to_string()))?;
            Some(port)
        }
        None => None,
    };

    // 来源规则与限速：与创建一致，只有请求里带了字段才归一化，没带就保持库里原值
    let allow_cidrs = object.get("allow_cidrs").and_then(Value::as_str);
    let deny_cidrs = object.get("deny_cidrs").and_then(Value::as_str);
    let (allow_countries, deny_countries) = normalize_tunnel_countries(
        &state,
        object.get("allow_countries").and_then(Value::as_str),
        object.get("deny_countries").and_then(Value::as_str),
    )
    .await?;
    let rate_kbps = object.get("rate_kbps").and_then(Value::as_i64);
    // 只会是负数或超上界时由 store 拒绝（422）：这里不做 `clamp`，否则「填错了却
    // 静默变成不限」比报错更难查
    let max_conns = object.get("max_conns").and_then(Value::as_i64);
    // 三态：越界由 store 拒绝（422），这里不做 clamp——「填错了却静默变成跟随全局」
    // 与 max_conns 同一个道理，比报错更难查
    let log_denied = object.get("log_denied").and_then(Value::as_i64);
    let proxy_proto = object.get("proxy_proto").and_then(Value::as_str);
    let protocol = object.get("protocol").and_then(Value::as_str);

    // 三组字段（端口/名称、来源策略、PROXY 模式）先全量校验、全部通过才写：任何一项
    // 422 都不留半更新（见 `Store::patch_tunnel`）
    let updated = state
        .writer
        .update(
            &state.store,
            id,
            crate::store::TunnelPatch {
                name,
                public_port,
                target_host,
                target_port,
                enabled,
                allow_cidrs,
                deny_cidrs,
                allow_countries: allow_countries.as_deref(),
                deny_countries: deny_countries.as_deref(),
                rate_kbps,
                max_conns,
                log_denied,
                proxy_proto,
                protocol,
            },
        )
        .await;
    // 写失败时可能已有部分字段落库（并发冲突）：必须照常唤醒对齐，不能等 15s 兜底轮询
    if !matches!(updated, Ok(false)) {
        state.tunnels.notify_as(&session.user);
    }
    if !updated? {
        return Err(ApiError::NotFound(format!("隧道不存在: {id}")));
    }

    let tunnel = state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("隧道不存在: {id}")))?;
    let client = state.store.client_by_id(tunnel.client_id).await?;
    let client_name = client
        .as_ref()
        .map(|client| client.name.clone())
        .unwrap_or_else(|| "-".to_string());
    let local = client.as_ref().is_some_and(|client| client.is_local());
    audit_op(
        &state,
        &session,
        &peer,
        "tunnel.update",
        Some(format!("tunnel:{id}")),
        Some(format!(
            "name={:?} enabled={:?} target={:?}:{:?} public_port={:?} \
             allow={:?} deny={:?} allow_countries={:?} deny_countries={:?} rate_kbps={:?} \
             max_conns={:?} log_denied={:?} proxy_proto={:?} protocol={:?}",
            name,
            enabled,
            target_host,
            target_port,
            public_port,
            allow_cidrs,
            deny_cidrs,
            allow_countries.as_deref(),
            deny_countries.as_deref(),
            rate_kbps,
            max_conns,
            log_denied,
            proxy_proto,
            protocol
        )),
    )
    .await;
    Ok(Json(tunnel_json(&tunnel, &client_name, local)))
}

pub(super) async fn delete_tunnel(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    let row = state.store.tunnel_by_id(id).await?;
    if !state.store.delete_tunnel(id).await? {
        return Err(ApiError::NotFound(format!("隧道不存在: {id}")));
    }
    state.tunnels.notify_as(&session.user);
    audit_op(
        &state,
        &session,
        &peer,
        "tunnel.delete",
        Some(format!("tunnel:{id}")),
        row.map(|row| format!("name={} port={}", row.name, row.public_port)),
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

/// 单隧道实时统计：服务端视角 + 客户端上报（`StatsSync`）
pub(super) async fn tunnel_stats(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let tunnel = state
        .store
        .tunnel_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("隧道不存在: {id}")))?;
    let server = state.tunnels.stat_of(id).await;
    let client = state.stats.for_tunnel(tunnel.client_id, id).await;
    Ok(Json(json!({
        "tunnel_id": id,
        "server": server,
        "client": client,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addr_uses_sni_domain_for_domain_tunnels() {
        assert_eq!(
            public_addr("ferriline.example.com", "tcp", "", 10022),
            "ferriline.example.com:10022"
        );
        assert_eq!(
            public_addr("ferriline.example.com", "udp", "", 10053),
            "ferriline.example.com:10053"
        );
        // 域名隧道的公网地址是绑定域名 + 公网端口，不是服务器公网主机
        assert_eq!(
            public_addr("ferriline.example.com", "sni", "wiki.example.com", 18443),
            "wiki.example.com:18443"
        );
        // 脏数据兜底：sni 但域名为空时退回公网主机
        assert_eq!(
            public_addr("ferriline.example.com", "sni", "", 18443),
            "ferriline.example.com:18443"
        );
    }
}
