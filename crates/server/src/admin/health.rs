use super::*;

pub(super) async fn healthz(
    State(state): State<AdminState>,
    _scope: Scoped<HealthRead>,
) -> impl IntoResponse {
    let db_ok = state.store.healthy().await;
    let body = json!({
        "status": if db_ok { "ok" } else { "degraded" },
        "version": frl_proto::VERSION,
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "db": if db_ok { "ok" } else { "error" },
        "sessions_online": state.registry.len().await,
        "clients_online": state.registry.client_count().await,
    });
    let code = if db_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body))
}

pub(super) async fn readyz(
    State(state): State<AdminState>,
    _scope: Scoped<HealthRead>,
) -> impl IntoResponse {
    let ready = state.ready.load(Ordering::SeqCst);
    let body = json!({ "ready": ready });
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body))
}

/// Prometheus 文本格式指标（设计文档 9.2）
///
/// 只暴露「能直接用来报警或画图」的量：在线会话、隧道、活动流、累计字节、
/// 安全拦截计数与配置版本。逐隧道指标带 `tunnel`/`kind` 标签。
pub(super) async fn metrics(
    State(state): State<AdminState>,
    _scope: Scoped<MetricsRead>,
) -> impl IntoResponse {
    let stats = state.tunnels.stats().await;
    let sessions = state.registry.len().await;
    let clients = state.registry.client_count().await;
    let active: usize = stats.iter().map(|stat| stat.active_streams).sum();
    // 累计流量走进程级计数（单调）；逐隧道的 `bytes_*` 只表示「自监听起」
    let bytes_in = crate::metrics::bytes_in_total();
    let bytes_out = crate::metrics::bytes_out_total();
    let security = state.security.current();
    let revision = state.store.config_revision().await.unwrap_or(0);

    let mut out = String::with_capacity(2048);
    let gauge = |out: &mut String, name: &str, help: &str, value: String| {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
        ));
    };
    let counter = |out: &mut String, name: &str, help: &str, value: String| {
        out.push_str(&format!(
            "# HELP {name} {help}\n# TYPE {name} counter\n{name} {value}\n"
        ));
    };

    gauge(&mut out, "frl_up", "服务端是否在运行", "1".to_string());
    gauge(
        &mut out,
        "frl_uptime_seconds",
        "服务端运行时长（秒）",
        state.started_at.elapsed().as_secs().to_string(),
    );
    gauge(
        &mut out,
        "frl_sessions_online",
        "在线会话数（同一客户端可并行持有多条，如 tcp 族 + udp 族）",
        sessions.to_string(),
    );
    gauge(
        &mut out,
        "frl_clients_online",
        "在线客户端数（按客户端去重）",
        clients.to_string(),
    );
    gauge(
        &mut out,
        "frl_active_streams",
        "活动数据流数（TCP 连接 + UDP 会话）",
        active.to_string(),
    );
    gauge(
        &mut out,
        "frl_tunnels_running",
        "正在监听的隧道数",
        stats.len().to_string(),
    );
    counter(
        &mut out,
        "frl_bytes_in_total",
        "用户/公网 → 目标 的累计字节",
        bytes_in.to_string(),
    );
    counter(
        &mut out,
        "frl_bytes_out_total",
        "目标 → 用户/公网 的累计字节",
        bytes_out.to_string(),
    );
    let connlog_dropped = crate::metrics::connlog_dropped_snapshot();
    let connlog_dropped_total: u64 = connlog_dropped.iter().flatten().sum();
    counter(
        &mut out,
        "frl_connlog_dropped_total",
        "连接日志未入库而丢弃的条数（队列满 / 写库失败 / 写任务已退出；大于 0 表示审计有缺口）",
        connlog_dropped_total.to_string(),
    );
    out.push_str(
        "# HELP frl_connlog_dropped_reason_total 连接日志未入库而丢弃的条数（按类别与原因）\n\
         # TYPE frl_connlog_dropped_reason_total counter\n",
    );
    for (class_index, class) in crate::metrics::ConnLogClass::ALL.iter().enumerate() {
        for (reason_index, reason) in crate::metrics::ConnLogDropReason::ALL.iter().enumerate() {
            let count = connlog_dropped[class_index][reason_index];
            if count > 0 {
                out.push_str(&format!(
                    "frl_connlog_dropped_reason_total{{class=\"{}\",reason=\"{}\"}} {count}\n",
                    class.as_str(),
                    reason.as_str()
                ));
            }
        }
    }
    counter(
        &mut out,
        "frl_audit_write_failed_total",
        "服务端进程内审计日志写库失败次数（大于 0 表示审计有缺口）",
        crate::metrics::audit_write_failed_total().to_string(),
    );
    gauge(
        &mut out,
        "frl_config_revision",
        "当前配置版本号",
        revision.to_string(),
    );
    gauge(
        &mut out,
        "frl_security_blocked_ips",
        "当前处于封禁期的 IP 数",
        state.security.blocked_ips().to_string(),
    );
    counter(
        &mut out,
        "frl_security_blocked_conns_total",
        "因封禁被拒绝的连接数",
        state.security.blocked_conns().to_string(),
    );
    counter(
        &mut out,
        "frl_security_probe_limited_total",
        "因探测限流被拒绝的连接数",
        state.security.probe_limited().to_string(),
    );
    counter(
        &mut out,
        "frl_sni_sniff_limited_total",
        "域名隧道端口因首字节等待 / 嗅探解析阶段并发达到上限被立即断开的连接数（慢连接占满每端口名额）",
        state.tunnels.sni_sniff_limited_total().await.to_string(),
    );
    counter(
        &mut out,
        "frl_sni_unmatched_total",
        "域名隧道端口上没有匹配路由被断开的连接数（TLS SNI / HTTP Host 共用）",
        state.tunnels.sni_unmatched_total().await.to_string(),
    );
    counter(
        &mut out,
        "frl_relay_stalled_total",
        "半关闭后对端静默、由兜底强制收尾的转发次数（F6 体温计）",
        frl_transport::stalled_total().to_string(),
    );
    counter(
        &mut out,
        "frl_tunnel_restarts_total",
        "隧道 accept 任务异常退出后重建监听的次数（大于 0 表示端口曾经静默死亡）",
        crate::metrics::tunnel_restart_total().to_string(),
    );
    counter(
        &mut out,
        "frl_schedule_fired_total",
        "定时规则到点执行的次数（全局暂停期间不执行、不计入）",
        crate::metrics::schedule_fired_total().to_string(),
    );
    counter(
        &mut out,
        "frl_schedule_failed_total",
        "定时调度本轮失败 + 规则无法执行（动作非法 / 隧道行缺失，已标 error 并滚动）的次数；持续增长要查数据库",
        crate::metrics::schedule_failed_total().to_string(),
    );
    counter(
        &mut out,
        "frl_schedule_restarts_total",
        "定时调度任务心跳超时后重建的次数（大于 0 表示调度器曾经静默死亡）",
        crate::metrics::schedule_restarts_total().to_string(),
    );
    counter(
        &mut out,
        "frl_admin_miss_total",
        "管理面未命中的请求数（前缀之外被断连 + 前缀之内 404；扫描信号，接了 fail2ban 也看它）",
        crate::metrics::admin_miss_total().to_string(),
    );
    counter(
        &mut out,
        "frl_proto_reject_total",
        "因协议版本不兼容被拒绝的接入次数",
        crate::metrics::proto_reject_total().to_string(),
    );
    counter(
        &mut out,
        "frl_proto_legacy_total",
        "以兼容窗口内旧协议版本接入的次数（应逐步趋零）",
        crate::metrics::proto_legacy_total().to_string(),
    );
    // 同端口协商五种方式时，这是唯一能回答「哪种方式在失败、为什么」的信号
    out.push_str(
        "# HELP frl_carrier_handshake_failed_total 接入点握手失败次数（按接入方式与失败原因）\n\
         # TYPE frl_carrier_handshake_failed_total counter\n",
    );
    for (carrier, reason, count) in crate::metrics::handshake_failed_snapshot() {
        out.push_str(&format!(
            "frl_carrier_handshake_failed_total{{carrier=\"{carrier}\",reason=\"{reason}\"}} {count}\n"
        ));
    }
    counter(
        &mut out,
        "frl_geo_denied_total",
        "因来源国家被拒绝的连接/包数",
        crate::metrics::geo_denied_total().to_string(),
    );
    counter(
        &mut out,
        "frl_geo_global_denied_total",
        "被全局来源国家名单拒绝的连接/包数（与 geo_denied_total 之差为隧道名单拦下的）",
        crate::metrics::geo_global_denied_total().to_string(),
    );
    counter(
        &mut out,
        "frl_geo_load_errors_total",
        "GeoIP 库加载/重载失败次数（失败保留上一份快照）",
        crate::metrics::geo_load_errors_total().to_string(),
    );
    // 全局规则代际：改完名单后确认「是否已在数据面生效」的唯一客观依据
    gauge(
        &mut out,
        "frl_geo_rule_generation",
        "全局来源国家规则代际（每次策略重载 +1）",
        state.security.global_geo().generation().to_string(),
    );
    // GeoIP 状态来自进程内快照：库缺失时 `frl_geo_db_ok=0`，但数据面按「未配置即放行」继续
    let geo = state.tunnels.geo().status();
    gauge(
        &mut out,
        "frl_geo_db_ok",
        "GeoIP 库是否可用（1=已加载）",
        u8::from(geo.loaded).to_string(),
    );
    gauge(
        &mut out,
        "frl_geo_db_age_seconds",
        "GeoIP 库文件距今秒数（未加载为 0）",
        geo.built_at
            .filter(|built_at| *built_at > 0)
            .map(|built_at| (crate::store::now_ms() / 1000 - built_at).max(0))
            .unwrap_or(0)
            .to_string(),
    );
    out.push_str(
        "# HELP frl_geo_db_rows GeoIP 库各地址族的区间行数\n# TYPE frl_geo_db_rows gauge\n",
    );
    out.push_str(&format!(
        "frl_geo_db_rows{{family=\"v4\"}} {}\n",
        geo.v4_rows
    ));
    out.push_str(&format!(
        "frl_geo_db_rows{{family=\"v6\"}} {}\n",
        geo.v6_rows
    ));

    out.push_str(
        "# HELP frl_security_preset 生效的安全预设（1 表示当前值）\n# TYPE frl_security_preset gauge\n",
    );
    for preset in ["strict", "balanced", "compat"] {
        out.push_str(&format!(
            "frl_security_preset{{preset=\"{preset}\"}} {}\n",
            u8::from(security.preset.as_str() == preset)
        ));
    }

    out.push_str(
        "# HELP frl_tunnel_active 该隧道当前活动连接/会话数\n# TYPE frl_tunnel_active gauge\n",
    );
    for stat in &stats {
        out.push_str(&format!(
            "frl_tunnel_active{{tunnel=\"{}\",kind=\"{}\"}} {}\n",
            stat.tunnel_id, stat.kind, stat.active_streams
        ));
    }
    out.push_str(
        "# HELP frl_tunnel_total 该隧道累计连接/会话数\n# TYPE frl_tunnel_total counter\n",
    );
    for stat in &stats {
        out.push_str(&format!(
            "frl_tunnel_total{{tunnel=\"{}\",kind=\"{}\"}} {}\n",
            stat.tunnel_id, stat.kind, stat.total_streams
        ));
    }
    out.push_str(
        "# HELP frl_tunnel_failed_total 该隧道未正常完成的连接/会话数\n# TYPE frl_tunnel_failed_total counter\n",
    );
    for stat in &stats {
        out.push_str(&format!(
            "frl_tunnel_failed_total{{tunnel=\"{}\",kind=\"{}\"}} {}\n",
            stat.tunnel_id, stat.kind, stat.failed
        ));
    }
    out.push_str(
        "# HELP frl_tunnel_healthy 该隧道目标是否可用（客户端被动上报：1=up，0=down；unknown 不计入）\n# TYPE frl_tunnel_healthy gauge\n",
    );
    for stat in &stats {
        if stat.health == "up" || stat.health == "down" {
            out.push_str(&format!(
                "frl_tunnel_healthy{{tunnel=\"{}\",kind=\"{}\"}} {}\n",
                stat.tunnel_id,
                stat.kind,
                u8::from(stat.health == "up")
            ));
        }
    }
    out.push_str("# HELP frl_tunnel_dropped_total 该隧道丢弃的连接或包数（各原因之和）\n# TYPE frl_tunnel_dropped_total counter\n");
    for stat in &stats {
        out.push_str(&format!(
            "frl_tunnel_dropped_total{{tunnel=\"{}\",kind=\"{}\"}} {}\n",
            stat.tunnel_id, stat.kind, stat.dropped
        ));
    }
    out.push_str("# HELP frl_tunnel_dropped_reason_total 该隧道按原因拆分的丢弃数\n# TYPE frl_tunnel_dropped_reason_total counter\n");
    for stat in &stats {
        for (reason, count) in &stat.dropped_by_reason {
            out.push_str(&format!(
                "frl_tunnel_dropped_reason_total{{tunnel=\"{}\",kind=\"{}\",reason=\"{}\"}} {}\n",
                stat.tunnel_id, stat.kind, reason, count
            ));
        }
    }

    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        out,
    )
}

/// 指标的 JSON 版本（管理面 UI 与脚本用，需要会话）
pub(super) async fn metrics_json(State(state): State<AdminState>) -> impl IntoResponse {
    let tunnels = state.tunnels.stats().await;
    let active_streams: usize = tunnels.iter().map(|tunnel| tunnel.active_streams).sum();
    let geo = state.tunnels.geo().status();
    let body = json!({
        "sessions_online": state.registry.len().await,
        "active_streams": active_streams,
        "tunnels": tunnels,
        "security": {
            "preset": state.security.current().preset.as_str(),
            "blocked_ips": state.security.blocked_ips(),
            "blocked_conns": state.security.blocked_conns(),
            "probe_limited": state.security.probe_limited(),
        },
        "geoip": {
            "loaded": geo.loaded,
            "last_error": geo.last_error,
            "v4_rows": geo.v4_rows,
            "v6_rows": geo.v6_rows,
            "built_at": geo.built_at,
            "stale": geo.stale,
            "generation": geo.generation,
            "denied_total": crate::metrics::geo_denied_total(),
            "global_denied_total": crate::metrics::geo_global_denied_total(),
            "rule_generation": state.security.global_geo().generation(),
            "allow_countries": state.security.current().settings.allow_countries.clone(),
            "deny_countries": state.security.current().settings.deny_countries.clone(),
        },
    });
    (StatusCode::OK, Json(body))
}
