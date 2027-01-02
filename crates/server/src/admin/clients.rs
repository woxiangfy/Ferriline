use super::*;

/// `online` 以内存注册表为准（DB 的 `clients.online` 只用于重启后兜底展示）
///
/// `carriers` 是该客户端当前各条会话的承载名（ADR-014 后一个客户端可同时持有
/// tcp 族与 udp 族两条会话，列表页据此展示「实际在跑哪些承载」）。
///
/// `rtt_ms` 是该客户端当前所有在线会话里**最小**的实测往返延迟：列表要回答的是
/// 「这台机器快不快」，取最好那条才不会被一条慢线拖累；要看哪条慢请进会话页。
/// 凭据指纹：`token_hash` 的前 8 位十六进制
///
/// 用途只有一个——让人能**引用**某一份凭据（工单里写「把 a3f92b7c 换掉」比写「那个码」
/// 清楚），以及轮换后一眼看出「手上这份是不是老码」。它不可逆、也不足以拿来做匹配：
/// 库里连明文都不存，运维手上的码没有对应关系可查，真要补发就重签一份。
/// 「服务端自身」的哈希是空串（没有凭据），返回 `null`。
pub(super) fn token_fingerprint(hash: &str) -> Option<String> {
    (hash.len() >= 8).then(|| hash[..8].to_string())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn client_json(
    client: &ClientRow,
    tunnel_count: usize,
    online: bool,
    carriers: &[String],
    rtt_ms: Option<u32>,
    command_ready: bool,
    command_block_reason: Option<&str>,
) -> Value {
    // 「服务端自身」没有接入码、也不会有会话：它始终可用，按在线展示，
    // 前端据 `kind` 隐藏凭据/踢下线等无意义操作（见 UI 的 openClientActions）。
    let local = client.is_local();
    json!({
        "id": client.id,
        "name": client.name,
        "kind": client.kind,
        "local": local,
        // 单值状态：SDUI 表格的列筛选（filterable）按「一个字段一个值」匹配，
        // 而 local / online / enabled 是三个布尔，前端拼不出可筛选的键
        "status": if local {
            "local"
        } else if online {
            "online"
        } else if client.enabled != 0 {
            "offline"
        } else {
            "disabled"
        },
        "enabled": client.enabled != 0,
        "online": online || local,
        "carriers": carriers,
        "rtt_ms": rtt_ms,
        // 命令通道就绪态：可下发为 true/null；否则给出优先级最高的阻塞原因
        "command_ready": command_ready,
        "command_block_reason": command_block_reason,
        "remark": client.remark,
        "client_version": client.client_version,
        "client_hostname": client.client_hostname,
        "last_carrier": client.last_carrier,
        "last_peer": client.last_peer,
        "last_seen_at": client.last_seen_at,
        "enrolled_at": client.enrolled_at,
        "enroll_expires_at": client.enroll_expires_at,
        "token_expires_at": client.token_expires_at,
        // 凭据指纹：答「是不是同一份」。签发时间不存库——轮换过就读 `token_prev_at`，
        // 没轮换过读 `created_at`；宽限期为 0 的轮换会清掉 `token_prev_at`，那时「何时签发」
        // 不可考，宁可不给，也不报一个 `created_at` 的假值。
        // 「服务端自身」没有凭据，哈希是空串，返回 null
        "token_fingerprint": token_fingerprint(&client.token_hash),
        // 策略随行下发：编辑抽屉的初值要同步可得（抽屉打开时行数据已就绪），
        // 否则表单 setup 早于异步 source 会把空值写进表单值
        "policy": serde_json::from_str::<Value>(&client.policy_json)
            .unwrap_or_else(|_| json!({})),
        "created_at": client.created_at,
        "tunnels": tunnel_count,
    })
}

/// 内置「服务端自身」不接受客户端管理操作（停用/改名/删 token 都没有意义）
pub(super) fn reject_local(client: &ClientRow, action: &str) -> Result<(), ApiError> {
    if client.is_local() {
        return Err(ApiError::Unprocessable(format!(
            "「服务端自身」是内置归属，不支持{action}：请直接启停/删除它名下的隧道"
        )));
    }
    Ok(())
}

pub(super) async fn list_clients(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let clients = state.store.clients().await?;
    let tunnels = state.store.tunnels().await?;
    // 隧道数按客户端建索引：逐个客户端线性扫全表是 O(客户端数 × 隧道数)
    let mut tunnel_counts: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    for tunnel in &tunnels {
        *tunnel_counts.entry(tunnel.client_id).or_default() += 1;
    }
    // 会话只取一次快照再按客户端归组（快照按建立先后排序，与逐个查的顺序一致）：
    // 逐个客户端 `sessions_of` 是 N 次锁等待，客户端一多列表页就明显变慢
    let mut carriers: std::collections::HashMap<i64, Vec<String>> =
        std::collections::HashMap::new();
    // 同一客户端多条会话时取最小 RTT（列表回答「这台机器快不快」）
    let mut rtts: std::collections::HashMap<i64, u32> = std::collections::HashMap::new();
    for session in state.registry.snapshot().await {
        let rtt = session.rtt_ms();
        carriers
            .entry(session.client_id)
            .or_default()
            .push(session.carrier);
        if let Some(rtt) = rtt {
            rtts.entry(session.client_id)
                .and_modify(|best| *best = (*best).min(rtt))
                .or_insert(rtt);
        }
    }
    let server_enabled = commands_enabled(&state).await?;
    let mut items = Vec::with_capacity(clients.len());
    for client in &clients {
        let (command_ready, command_block_reason) =
            command_readiness(&state, client, server_enabled).await;
        items.push(client_json(
            client,
            tunnel_counts.get(&client.id).copied().unwrap_or(0),
            carriers.contains_key(&client.id),
            carriers
                .get(&client.id)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            rtts.get(&client.id).copied(),
            command_ready,
            command_block_reason,
        ));
    }
    // 名称清单：SDUI 的「新建 / 改名」抽屉要在提交前判重（内核只把 HTTP 失败当
    // 通用失败，读不到 `{code,message}`，所以能本地拦的先本地拦）。与 `items` 同源，
    // 不会出现「列表里看不到、判重却有」的幽灵名字。
    let names: Vec<&str> = clients.iter().map(|client| client.name.as_str()).collect();
    Ok(Json(json!({ "items": items, "names": names })))
}

/// 当前在线会话（只读，运维修排查用）
pub(super) async fn list_sessions(State(state): State<AdminState>) -> Json<Value> {
    let items: Vec<Value> = state
        .registry
        .snapshot()
        .await
        .into_iter()
        .map(|session| {
            json!({
                "session_id": session.session_id,
                "client_id": session.client_id,
                "client_name": session.client_name,
                "carrier": session.carrier,
                "slot": session.slot,
                "peer": session.peer,
                "since_ms": session.since_ms,
                // 被选路选中过的次数：多会话时判断「这条线在不在干活」的直接证据
                "routed": session.routed(),
                // 本会话到客户端的往返延迟（服务端旁路心跳实测，未采样/过期时为 null）
                "rtt_ms": session.rtt_ms(),
            })
        })
        .collect();
    Json(json!({ "items": items }))
}

#[derive(Debug, Deserialize)]
pub(super) struct CreateClient {
    name: String,
    /// 省略则用安全策略里的默认值（0 = 不限）
    #[serde(default)]
    enroll_ttl_hours: Option<u64>,
    #[serde(default)]
    token_ttl_days: Option<u64>,
    #[serde(default)]
    remark: Option<String>,
}

pub(super) async fn create_client(
    State(state): State<AdminState>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<CreateClient>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = body.name.trim();
    if name.is_empty() {
        return Err(ApiError::Unprocessable("客户端名称不能为空".to_string()));
    }
    if name.chars().count() > 64 {
        return Err(ApiError::Unprocessable(
            "客户端名称过长（最多 64 字符）".to_string(),
        ));
    }
    let loaded = state.security.current();
    let total = state.store.count_clients().await?;
    if total >= loaded.settings.max_clients as i64 {
        return Err(ApiError::Unprocessable(format!(
            "客户端数量已达上限 {}（可在安全策略里调整）",
            loaded.settings.max_clients
        )));
    }
    if state.store.client_by_name(name).await?.is_some() {
        return Err(ApiError::Conflict(format!("客户端名称已存在: {name}")));
    }
    // 没有可声明的接入方式时先拒绝：否则客户端会拿到一条连不上的码，排查成本更高
    ensure_enrollable(&state).await?;

    let now = now_ms();
    // 未显式指定有效期时采用安全策略里的默认值（0 = 不限）
    let enroll_hours = body
        .enroll_ttl_hours
        .unwrap_or(loaded.settings.enroll_ttl_hours as u64);
    let token_days = body
        .token_ttl_days
        .unwrap_or(loaded.settings.token_ttl_days as u64);
    let enroll_expires_at = (enroll_hours > 0).then(|| now + (enroll_hours as i64) * 3_600_000);
    let token_expires_at = (token_days > 0).then(|| now + (token_days as i64) * 86_400_000);

    let (id, token) = state
        .store
        .add_client(
            name,
            enroll_expires_at,
            token_expires_at,
            body.remark.as_deref(),
        )
        .await?;
    let (invite, server_hint) = build_invite(&state, &token, name).await?;
    let client = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::Internal("新建客户端后读回失败".to_string()))?;

    audit_op(
        &state,
        &session,
        &peer,
        "client.create",
        Some(format!("client:{id}")),
        Some(format!(
            "name={name} enroll_expires_at={enroll_expires_at:?} token_expires_at={token_expires_at:?}"
        )),
    )
    .await;

    let server_enabled = commands_enabled(&state).await?;
    let (command_ready, command_block_reason) =
        command_readiness(&state, &client, server_enabled).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "client": client_json(
                &client,
                0,
                false,
                &[],
                None,
                command_ready,
                command_block_reason,
            ),
            "invite": invite,
            "server_hint": server_hint,
        })),
    ))
}

pub(super) async fn update_client(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let object = json_object(&body)?;
    let existing = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    reject_local(&existing, "改名 / 启停 / 改备注")?;
    let name = object.get("name").and_then(Value::as_str);
    let remark = object.get("remark").and_then(Value::as_str);
    let enabled = object.get("enabled").and_then(Value::as_bool);
    // 有效期调整：数字 = 毫秒时间戳；null 或 0 = 清除（不限）
    let enroll_expires_at = object.get("enroll_expires_at").map(|value| match value {
        Value::Null => 0,
        Value::Number(number) => number.as_i64().unwrap_or(0),
        _ => 0,
    });
    let token_expires_at = object.get("token_expires_at").map(|value| match value {
        Value::Null => 0,
        Value::Number(number) => number.as_i64().unwrap_or(0),
        _ => 0,
    });

    if !state.store.update_client(id, name, enabled, remark).await? {
        return Err(ApiError::NotFound(format!("客户端不存在: {id}")));
    }
    if enroll_expires_at.is_some() || token_expires_at.is_some() {
        state
            .store
            .set_client_expiry(id, enroll_expires_at, token_expires_at)
            .await?;
    }
    // 停用必须立即断会话：否则旧会话会一直转发到它自己断开为止
    if enabled == Some(false) {
        state.registry.kick(id).await;
    }
    let client = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let tunnels = state.store.tunnels_for_client(id).await?;
    audit_op(
        &state,
        &session,
        &peer,
        "client.update",
        Some(format!("client:{id}")),
        Some(format!(
            "name={:?} enabled={:?} remark={:?}",
            name, enabled, remark
        )),
    )
    .await;
    let carriers = state.registry.sessions_of(client.id).await;
    let online = !carriers.is_empty();
    // 与列表页口径一致：多会话取最小 RTT
    let rtt_ms = state
        .registry
        .snapshot()
        .await
        .iter()
        .filter(|session| session.client_id == client.id)
        .filter_map(|session| session.rtt_ms())
        .min();
    let server_enabled = commands_enabled(&state).await?;
    let (command_ready, command_block_reason) =
        command_readiness(&state, &client, server_enabled).await;
    Ok(Json(client_json(
        &client,
        tunnels.len(),
        online,
        &carriers,
        rtt_ms,
        command_ready,
        command_block_reason,
    )))
}

pub(super) async fn delete_client(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    let existing = state
        .store
        .client_by_id(id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    reject_local(&existing, "删除")?;
    let name = Some(existing.name);
    if !state.store.delete_client(id).await? {
        return Err(ApiError::NotFound(format!("客户端不存在: {id}")));
    }
    state.registry.kick(id).await;
    // 隧道随外键级联删除，通知 supervisor 尽快收敛
    state.tunnels.notify_as(&session.user);
    audit_op(
        &state,
        &session,
        &peer,
        "client.delete",
        Some(format!("client:{id}")),
        name.map(|name| format!("name={name}")),
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

/// 重新签发接入码：库里只有 token 哈希，所以「查看」必然等于「轮换」
///
/// 不踢线、按安全策略的宽限期走：这条路径常被用来「客户端还没上线，先把码拿出来」，
/// 打断在线会话没有意义。
pub(super) async fn reenroll_client(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    rotate_invite(&state, id, None, false, &session, &peer, "client.enroll").await
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct RotateTokenBody {
    /// 轮换后是否立即踢掉旧会话（默认 true）
    ///
    /// 选了宽限期就应当传 false：旧会话靠旧凭据跑着，踢掉反而让「先发新码、再换客户端」
    /// 的窗口失效——那正是宽限期存在的理由。
    #[serde(default)]
    kick: Option<bool>,
    /// 旧凭据宽限小时数；省略 = 用安全策略里的 `token_grace_hours`。
    /// `0` 表示旧码立即失效（与「立即失效并踢线」配套）
    #[serde(default)]
    grace_hours: Option<u32>,
}

/// 轮换宽限期的上限，与安全策略里 `token_grace_hours` 的校验区间一致（30 天）
const MAX_GRACE_HOURS: u32 = 720;

pub(super) async fn rotate_token(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Option<Json<RotateTokenBody>>,
) -> Result<Json<Value>, ApiError> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    if let Some(grace) = body.grace_hours
        && grace > MAX_GRACE_HOURS
    {
        return Err(ApiError::Unprocessable(format!(
            "宽限期最多 {MAX_GRACE_HOURS} 小时（30 天），收到 {grace}"
        )));
    }
    let kick = body.kick.unwrap_or(true);
    rotate_invite(
        &state,
        id,
        body.grace_hours,
        kick,
        &session,
        &peer,
        "client.token_rotate",
    )
    .await
}

/// 签发新接入码
///
/// `grace_hours` 为 `None` 时取安全策略里的默认宽限期——两处入口（管理面重置、
/// 补发接入码）都走这里，宽限期的决定权因此只有一份。
pub(super) async fn rotate_invite(
    state: &AdminState,
    id: i64,
    grace_hours: Option<u32>,
    kick: bool,
    session: &SessionInfo,
    peer: &SocketAddr,
    action: &str,
) -> Result<Json<Value>, ApiError> {
    let Some(client) = state.store.client_by_id(id).await? else {
        return Err(ApiError::NotFound(format!("客户端不存在: {id}")));
    };
    reject_local(&client, "重置接入码")?;
    // 轮换会立刻作废旧 token：先确认新码发得出去，避免「旧码废了、新码没有」
    ensure_enrollable(state).await?;
    let effective = state.security.current();
    let grace_hours = grace_hours.unwrap_or(effective.settings.token_grace_hours);
    let token = state
        .store
        .reset_client_token(id, grace_hours as i64 * 3_600_000)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("客户端不存在: {id}")))?;
    let (invite, server_hint) = build_invite(state, &token, &client.name).await?;
    if kick {
        state.registry.kick(id).await;
    }
    audit_op(
        state,
        session,
        peer,
        action,
        Some(format!("client:{id}")),
        Some(format!(
            "name={} grace_hours={grace_hours} kicked={kick}（审计不记录 token 明文）",
            client.name
        )),
    )
    .await;
    Ok(Json(json!({
        "invite": invite,
        "server_hint": server_hint,
        "rotated": true,
        "kicked": kick,
        "grace_hours": grace_hours,
        "note": if grace_hours > 0 {
            "旧接入码在宽限期内仍可用；宽限期后失效（服务端只保存 token 哈希，无法回读旧值）"
        } else {
            "旧接入码已立即失效（服务端只保存 token 哈希，无法回读旧值）"
        },
    })))
}

pub(super) async fn kick_client(
    State(state): State<AdminState>,
    Path(id): Path<i64>,
    axum::Extension(session): axum::Extension<SessionInfo>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<Value>, ApiError> {
    let Some(client) = state.store.client_by_id(id).await? else {
        return Err(ApiError::NotFound(format!("客户端不存在: {id}")));
    };
    reject_local(&client, "踢下线")?;
    let kicked = state.registry.kick(id).await;
    audit_op(
        &state,
        &session,
        &peer,
        "client.kick",
        Some(format!("client:{id}")),
        Some(format!("kicked={kicked}")),
    )
    .await;
    Ok(Json(json!({ "kicked": kicked })))
}

/// 没有可声明的接入方式时拒绝发码（新建与轮换共用）
async fn ensure_enrollable(state: &AdminState) -> Result<(), ApiError> {
    let endpoints = state.store.bridge_endpoints().await?;
    if crate::enroll::invite_methods(&endpoints).is_empty() {
        return Err(ApiError::Unprocessable(
            "没有可用的接入点：请先启用至少一个接入点，并勾选 wss / httpupgrade / quic 之一"
                .to_string(),
        ));
    }
    Ok(())
}

/// 生成接入码与地址提示：服务器级路径 + 方式并集 + 证书 pin
///
/// 返回 `(接入码, 客户端地址提示)`。提示用「公网主机名 + 各接入点端口」拼出，
/// 只用于界面展示启动命令；接入码本身不含地址，NAT 场景由运维改成实际可达地址。
pub(super) async fn build_invite(
    state: &AdminState,
    token: &str,
    name: &str,
) -> Result<(String, Option<String>), ApiError> {
    let endpoints = state.store.bridge_endpoints().await?;
    let methods = crate::enroll::invite_methods(&endpoints);
    let path = state.store.bridge_path().await?;
    let public_host = state.store.public_host().await?;
    let invite = crate::enroll::build_invite(&path, &methods, &state.pin, token, name);
    let server_hint = crate::enroll::port_hint(&endpoints, &public_host);
    Ok((invite, server_hint))
}
