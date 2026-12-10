use super::*;

pub(super) async fn overview(State(state): State<AdminState>) -> Result<Json<Value>, ApiError> {
    let clients = state.store.clients().await?;
    let tunnels = state.store.tunnels().await?;
    let endpoints = state.store.bridge_endpoints().await?;
    let live_endpoints = state.bridge.running().await;
    let server_stats = state.tunnels.stats().await;
    let active_streams: usize = server_stats.iter().map(|stat| stat.active_streams).sum();
    let bytes_in: u64 = server_stats.iter().map(|stat| stat.bytes_in).sum();
    let bytes_out: u64 = server_stats.iter().map(|stat| stat.bytes_out).sum();

    let clients_total = clients.len();
    // 在线数一律以内存注册表为准：DB 的 online 在进程崩溃后会残留，不能作为真相源
    let clients_online = state.registry.client_count().await;

    Ok(Json(json!({
        "version": frl_proto::VERSION,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "sessions_online": state.registry.len().await,
        "clients_total": clients_total,
        "clients_online": clients_online,
        "tunnels_total": tunnels.len(),
        "tunnels_enabled": tunnels.iter().filter(|tunnel| tunnel.enabled != 0).count(),
        "tunnels_running": server_stats.len(),
        "active_streams": active_streams,
        "bytes_in": bytes_in,
        "bytes_out": bytes_out,
        "config_revision": state.store.config_revision().await?,
        // 接入点是「客户端从哪连进来」的唯一开关，首页要能一眼看出有没有在听
        "endpoints_total": endpoints.iter().filter(|row| row.enabled != 0).count(),
        "endpoints_running": live_endpoints.len(),
        "endpoints": endpoints.iter().filter(|row| row.enabled != 0).map(|row| json!({
            "name": row.name,
            "listen": row.listen,
            "methods": row.method_list(),
            "running": live_endpoints.iter().any(|live| live.name == row.name),
        })).collect::<Vec<_>>(),
    })))
}
