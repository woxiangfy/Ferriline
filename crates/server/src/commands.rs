//! 管理子命令实现（客户端、承载、设置、隧道、配置、管理员）。

use super::*;

pub(super) async fn client_command(
    config: &Config,
    store: &Store,
    action: ClientAction,
) -> Result<()> {
    match action {
        ClientAction::Add {
            name,
            enroll_ttl_hours,
            token_ttl_days,
            remark,
        } => {
            let now = now_ms();
            let enroll_expires_at =
                (enroll_ttl_hours > 0).then(|| now + (enroll_ttl_hours as i64) * 3600 * 1000);
            let token_expires_at =
                (token_ttl_days > 0).then(|| now + (token_ttl_days as i64) * 86_400 * 1000);

            let (id, token) = store
                .add_client(
                    &name,
                    enroll_expires_at,
                    token_expires_at,
                    remark.as_deref(),
                )
                .await?;

            let server_cert = cert::ensure_cert(&config.tls_dir())?;
            if server_cert.generated {
                println!("提示：本次新建了自签证书，旧接入码将全部失效");
            }
            let endpoints = store.bridge_endpoints().await?;
            let public_host = store.public_host().await?;
            let invite =
                enroll::build_invite(&public_host, &endpoints, &server_cert.pin, &token, &name);

            println!("已创建客户端 #{id} {name}");
            println!("接入码（只展示一次，请立即保存）:");
            println!();
            println!("{invite}");
            println!();
            println!("客户端启动命令:");
            println!("  frl-client --token \"{invite}\"");
            Ok(())
        }
        ClientAction::List => {
            let clients = store.clients().await?;
            if clients.is_empty() {
                println!("暂无客户端");
                return Ok(());
            }
            println!(
                "{:<4} {:<20} {:<6} {:<10} {:<10} 凭据到期",
                "ID", "名称", "启用", "在线", "接入时间"
            );
            for client in clients {
                println!(
                    "{:<4} {:<20} {:<6} {:<10} {:<10} {}",
                    client.id,
                    client.name,
                    if client.enabled != 0 { "是" } else { "否" },
                    if client.online != 0 { "是" } else { "否" },
                    client
                        .enrolled_at
                        .map(format_ms)
                        .unwrap_or_else(|| "未接入".to_string()),
                    client
                        .token_expires_at
                        .map(format_ms)
                        .unwrap_or_else(|| "不限".to_string()),
                );
            }
            Ok(())
        }
    }
}

pub(super) async fn admin_command(
    config: &Config,
    store: &Store,
    action: AdminAction,
) -> Result<()> {
    match action {
        AdminAction::SetPassword { password } => {
            let password = match password {
                Some(password) => password,
                None => {
                    print!("请输入管理员口令（至少 8 位）: ");
                    std::io::Write::flush(&mut std::io::stdout())?;
                    let mut line = String::new();
                    std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line)?;
                    line.trim().to_string()
                }
            };
            let hash = auth::hash_password(&password)?;
            store.set_setting("admin_password_hash", &hash).await?;
            println!("管理员口令已设置（Argon2id）；已登录的会话仍然有效，可重启服务端强制下线");
            Ok(())
        }
        AdminAction::Path { reset, hint } => admin_path_command(config, reset, hint.as_deref()),
        AdminAction::ClearPassword => {
            store.set_setting("admin_password_hash", "").await?;
            println!("管理员口令已清除：管理面将拒绝登录（请尽快重新设置）");
            Ok(())
        }
    }
}

/// 打印/重置管理面入口路径
///
/// **只读本地文件、不走 HTTP**：前缀忘了、书签丢了、连服务都没起，服务器 owner 也能拿回来。
/// 这一条是「不把自己锁在门外」的最后保障，所以它必须是最简单的实现（读文件 + 拼字符串）。
fn admin_path_command(config: &Config, reset: bool, hint: Option<&str>) -> Result<()> {
    let file = config.data_dir.join(crate::admin::ADMIN_PATH_FILE);
    let explicit = config.admin.path.trim();
    if reset {
        if explicit != "auto" {
            bail!("配置里写死了 [admin] path = {explicit}，--reset 不生效；先改成 \"auto\" 再重置");
        }
        if file.exists() {
            std::fs::remove_file(&file)
                .with_context(|| format!("删除入口路径失败: {}", file.display()))?;
            println!("已删除 {}，重新生成中", file.display());
        }
    }

    let prefix = crate::admin::resolve_prefix(config)?;
    let scheme = if config.admin.tls { "https" } else { "http" };
    let port = config
        .admin
        .bind
        .parse::<std::net::SocketAddr>()
        .map(|addr| addr.port())
        .unwrap_or(8080);

    if prefix.is_empty() {
        println!("管理面入口：{scheme}://{}/（根路径）", config.admin.bind);
        println!("  提示：[admin] path = \"auto\" 可改成随机前缀，前缀之外一律 404");
        return Ok(());
    }

    println!("管理面入口：{scheme}://{}{prefix}/", config.admin.bind);
    println!("  前缀文件：{}（0600）", file.display());
    println!("  前缀之外一律 404（含 /healthz、/metrics）：探针与抓取也要带上前缀");
    if explicit == "auto" {
        println!("  重置：frl admin path --reset（旧链接立即失效，需同步改探针/监控/反代）");
    }

    match hint {
        None => {}
        Some("docker") => println!(
            "\n# docker healthcheck\n\
             HEALTHCHECK CMD-SHELL curl -fsS \"{scheme}://127.0.0.1:{port}{prefix}/healthz\" || exit 1"
        ),
        Some("k8s") => println!(
            "\n# k8s 探针必须用 exec：httpGet.path 是静态字段，塞不进随机前缀\n\
             livenessProbe:\n\
             \x20 exec:\n\
             \x20   command: [\"sh\", \"-c\", \"curl -fsS {scheme}://127.0.0.1:{port}{prefix}/healthz\"]"
        ),
        Some("prometheus") => println!(
            "\n# prometheus scrape_configs\n\
             metrics_path: \"{prefix}/metrics\"\n\
             static_configs:\n\
             \x20 - targets: [\"<host>:{port}\"]"
        ),
        Some(other) => bail!("未知的 --hint 目标: {other}（可选 docker | k8s | prometheus）"),
    }

    // 容器里 `data_dir` 可能与宿主机不同，所以给出「按文件拼」的通用写法
    println!(
        "\n# 通用写法（路径含随机值，只能先取前缀再拼 URL）\n\
         curl -fsS \"{scheme}://127.0.0.1:{port}/$(cat {})/healthz\"",
        // Windows 上 display() 是反斜杠，粘进 bash 会变成转义；统一成正斜杠
        file.display().to_string().replace('\\', "/")
    );
    Ok(())
}

/// 配置导出/导入（DB 备份与迁移）
pub(super) async fn config_command(store: &Store, action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Export { out } => {
            let bundle = store.export_config().await?;
            let text = serde_json::to_string_pretty(&bundle).context("序列化配置失败")?;
            if let Some(parent) = out.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败: {}", parent.display()))?;
            }
            std::fs::write(&out, text).with_context(|| format!("写入失败: {}", out.display()))?;
            println!(
                "已导出到 {}：设置 {}、接入点 {}、客户端 {}、隧道 {}",
                out.display(),
                bundle.settings.len(),
                bundle.endpoints.len(),
                bundle.clients.len(),
                bundle.tunnels.len()
            );
            println!("注意：文件含 token 哈希（等同凭据），请按密钥保管");
            Ok(())
        }
        ConfigAction::Import { input, dry_run } => {
            let text = std::fs::read_to_string(&input)
                .with_context(|| format!("读取失败: {}", input.display()))?;
            let bundle: store::ConfigBundle =
                serde_json::from_str(&text).context("解析配置 JSON 失败")?;
            if dry_run {
                println!(
                    "dry-run：将导入 设置 {}、接入点 {}、客户端 {}、隧道 {}",
                    bundle.settings.len(),
                    bundle.endpoints.len(),
                    bundle.clients.len(),
                    bundle.tunnels.len()
                );
                return Ok(());
            }
            let report = store.import_config(&bundle).await?;
            println!(
                "导入完成：设置 {}、接入点 {}、客户端 {}、隧道 {}；跳过 {} 条",
                report.settings,
                report.endpoints,
                report.clients,
                report.tunnels,
                report.skipped.len()
            );
            for skipped in &report.skipped {
                println!("  跳过: {skipped}");
            }
            println!(
                "接入点与方式变更需要重启服务端（或用管理面「重载监听」）才生效；在线客户端会在下次对齐时拿到新配置"
            );
            Ok(())
        }
    }
}

pub(super) async fn endpoint_command(store: &Store, action: EndpointAction) -> Result<()> {
    match action {
        EndpointAction::List => {
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Add {
            name,
            listen,
            methods,
        } => {
            if listen.parse::<std::net::SocketAddr>().is_err() {
                bail!("监听地址非法: {listen}（形如 0.0.0.0:443）");
            }
            let methods = match methods {
                Some(text) => parse_methods(&text)?,
                None => frl_proto::carrier::default_methods()
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            };
            let json = serde_json::to_string(&methods)?;
            if !store.add_endpoint(&name, &listen, &json).await? {
                bail!("接入点名称已存在: {name}");
            }
            println!(
                "已新增接入点 {name}（{listen}，方式 {}）；服务端在运行时请在管理面点「重载监听」生效（无需重启）",
                methods.join(",")
            );
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Remove { id } => {
            if !store.delete_endpoint(id).await? {
                bail!("接入点不存在: {id}");
            }
            println!("已删除接入点 {id}；服务端在运行时请在管理面点「重载监听」生效（无需重启）");
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Enable { id } => {
            if !store.set_endpoint_enabled(id, true).await? {
                bail!("接入点不存在: {id}");
            }
            println!("已启用接入点 {id}；服务端在运行时请在管理面点「重载监听」生效（无需重启）");
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Disable { id } => {
            if !store.set_endpoint_enabled(id, false).await? {
                bail!("接入点不存在: {id}");
            }
            println!("已禁用接入点 {id}；服务端在运行时请在管理面点「重载监听」生效（无需重启）");
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Listen { id, listen } => {
            if !store.set_endpoint_listen(id, &listen).await? {
                bail!("接入点不存在: {id}");
            }
            println!(
                "接入点 {id} 监听改为 {listen}；服务端在运行时请在管理面点「重载监听」生效（无需重启）"
            );
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::Methods { id, methods } => {
            let methods = parse_methods(&methods)?;
            let json = serde_json::to_string(&methods)?;
            if !store.set_endpoint_methods(id, &json).await? {
                bail!("接入点不存在: {id}");
            }
            println!(
                "接入点 {id} 的方式改为 {}；服务端在运行时请在管理面点「重载监听」生效（无需重启）",
                methods.join(",")
            );
            print_endpoints(&store.bridge_endpoints().await?);
            Ok(())
        }
        EndpointAction::RotatePath { id } => {
            let Some(path) = store.rotate_endpoint_path(id).await? else {
                bail!("接入点不存在: {id}");
            };
            println!("接入点 {id} 的握手路径已换成 {path}");
            println!(
                "注意：已发出的接入码全部失效，需要给客户端重新生成；服务端在运行时请点「重载监听」生效"
            );
            Ok(())
        }
    }
}

/// 解析逗号分隔的方式列表（大小写不敏感，未知项直接报错而不是静默丢掉）
fn parse_methods(text: &str) -> Result<Vec<String>> {
    let mut list = Vec::new();
    for raw in text.split(',') {
        let name = raw.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !frl_proto::carrier::is_known(&name) || !frl_proto::carrier::implemented(&name) {
            bail!(
                "未知接入方式: {name}（可选：{}）",
                frl_proto::carrier::CARRIERS
                    .iter()
                    .filter(|meta| meta.implemented)
                    .map(|meta| meta.name)
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        list.push(name);
    }
    if list.is_empty() {
        bail!("接入方式不能为空");
    }
    Ok(frl_proto::carrier::normalize(&list))
}

pub(super) fn print_endpoints(endpoints: &[EndpointRow]) {
    println!(
        "{:<4} {:<16} {:<22} {:<6} 接入方式",
        "ID", "名称", "监听", "启用"
    );
    for endpoint in endpoints {
        println!(
            "{:<4} {:<16} {:<22} {:<6} {}",
            endpoint.id,
            endpoint.name,
            endpoint.listen,
            if endpoint.enabled != 0 { "是" } else { "否" },
            endpoint.method_list().join(",")
        );
    }
}

pub(super) async fn setting_command(store: &Store, action: SettingAction) -> Result<()> {
    match action {
        SettingAction::List => {
            for key in ["public_host", crate::registry::Selection::KEY] {
                let value = store.setting(key).await?;
                let shown = match (key, value) {
                    (_, Some(value)) => value,
                    (crate::registry::Selection::KEY, None) => "primary_backup（默认）".to_string(),
                    _ => "（未设置）".to_string(),
                };
                println!("{key} = {shown}");
            }
            Ok(())
        }
        SettingAction::Set { key, value } => {
            // 选路策略是枚举值：写错一个词不报错、静默退回主备，比直接拒绝更难查
            if key == crate::registry::Selection::KEY
                && !matches!(value.as_str(), "primary_backup" | "round_robin")
            {
                bail!("data_plane 取值非法: {value}（可选 primary_backup / round_robin）");
            }
            store.set_setting(&key, &value).await?;
            if key == crate::registry::Selection::KEY {
                // 运行中的服务端把它缓存在内存里；CLI 只写库，热生效走管理面
                println!("已写入 {key} = {value}（运行中的服务端请用管理面改，可热生效）");
            } else {
                println!("已写入 {key} = {value}");
            }
            Ok(())
        }
    }
}

pub(super) async fn tunnel_command(store: &Store, action: TunnelAction) -> Result<()> {
    match action {
        TunnelAction::Add {
            client,
            name,
            kind,
            port,
            target,
            sni_host,
            allow_cidrs,
            deny_cidrs,
            rate_kbps,
        } => {
            let Some(owner) = store.client_by_name(&client).await? else {
                bail!("客户端不存在: {client}");
            };
            if !frl_proto::stream::is_tunnel_kind(kind.as_str()) {
                bail!("隧道类型非法: {kind}（可选 tcp/udp/sni）");
            }
            let (host, target_port) = parse_target(&target)?;
            let (id, port) = allocator::TunnelWriter::default()
                .create(
                    store,
                    allocator::NewTunnel {
                        client_id: owner.id,
                        name: &name,
                        kind: &kind,
                        public_port: port,
                        sni_host: sni_host.as_deref().unwrap_or("").trim(),
                        target_host: &host,
                        target_port,
                        allow_cidrs: allow_cidrs.as_deref().unwrap_or("").trim(),
                        deny_cidrs: deny_cidrs.as_deref().unwrap_or("").trim(),
                        rate_kbps,
                    },
                )
                .await?;
            println!("已新增隧道 #{id} {name}（客户端 {client}）");
            println!("  类型  {kind}");
            println!("  对外  0.0.0.0:{port}");
            println!("  目标  {host}:{target_port}");
            println!("服务端 500ms 内自动生效；客户端在线会收到配置推送，离线则在下次接入时生效");
            Ok(())
        }
        TunnelAction::List => {
            let clients = store.clients().await?;
            print_tunnels(&store.tunnels().await?, &clients);
            Ok(())
        }
        TunnelAction::Enable { client, name } => set_tunnel(store, &client, &name, true).await,
        TunnelAction::Disable { client, name } => set_tunnel(store, &client, &name, false).await,
    }
}

pub(super) async fn set_tunnel(
    store: &Store,
    client: &str,
    name: &str,
    enabled: bool,
) -> Result<()> {
    let Some(owner) = store.client_by_name(client).await? else {
        bail!("客户端不存在: {client}");
    };
    if !store.set_tunnel_enabled(owner.id, name, enabled).await? {
        bail!("隧道不存在: {client}/{name}");
    }
    println!(
        "已{}隧道 {client}/{name}（服务端 500ms 内生效）",
        if enabled { "启用" } else { "禁用" }
    );
    Ok(())
}

pub(super) fn print_tunnels(tunnels: &[TunnelRow], clients: &[ClientRow]) {
    if tunnels.is_empty() {
        println!("暂无隧道");
        return;
    }
    let names: std::collections::HashMap<i64, &str> = clients
        .iter()
        .map(|client| (client.id, client.name.as_str()))
        .collect();
    println!(
        "{:<4} {:<12} {:<12} {:<5} {:<8} {:<22} {:<6} {:<8} 最近错误",
        "ID", "客户端", "名称", "类型", "对外", "目标", "启用", "状态"
    );
    for tunnel in tunnels {
        println!(
            "{:<4} {:<12} {:<12} {:<5} {:<8} {:<22} {:<6} {:<8} {}",
            tunnel.id,
            names.get(&tunnel.client_id).copied().unwrap_or("-"),
            tunnel.name,
            tunnel.kind,
            tunnel.public_port,
            format!("{}:{}", tunnel.target_host, tunnel.target_port),
            if tunnel.enabled != 0 { "是" } else { "否" },
            tunnel.state,
            tunnel.last_error.clone().unwrap_or_else(|| "-".to_string())
        );
    }
}

/// 解析 `host:port`（IPv6 需自行加方括号，M1 不处理）
pub(super) fn parse_target(target: &str) -> Result<(String, u16)> {
    let (host, port) = target
        .rsplit_once(':')
        .with_context(|| format!("目标地址格式应为 host:port: {target}"))?;
    if host.is_empty() {
        bail!("目标主机不能为空");
    }
    let port: u16 = port
        .parse()
        .with_context(|| format!("目标端口非法: {port}"))?;
    if port == 0 {
        bail!("目标端口不能为 0");
    }
    Ok((host.to_string(), port))
}

/// 数据库快照：备份 / 恢复 / 校验
///
/// 与其它子命令的区别是「不打开服务端」：恢复要在服务端停止时进行，若先
/// `Store::open` 再覆盖文件，进程手里还握着旧句柄，磁盘与内存会各说各话。
pub(super) async fn db_command(config: &Config, action: DbAction) -> Result<()> {
    match action {
        DbAction::Backup { out } => {
            let dir = out.unwrap_or_else(|| config.data_dir.join("backups"));
            let store = Store::open(&config.data_dir).await?;
            let path = store.backup_to(&dir).await?;
            println!("已备份：{}", path.display());
        }
        DbAction::Check { path } => {
            let path = path.unwrap_or_else(|| config.data_dir.join("frl.db"));
            let conclusion = store::backup::integrity_of(&path).await?;
            let version = store::backup::schema_version_of(&path).await?;
            let builtin = store::backup::builtin_schema_version();
            println!("文件：{}", path.display());
            println!("完整性：{conclusion}");
            println!("schema 版本：{version}（本二进制支持到 {builtin}）");
            if version > builtin {
                println!("注意：该文件来自更新的版本，旧二进制无法安全打开");
            }
            if !conclusion.eq_ignore_ascii_case("ok") {
                anyhow::bail!("完整性检查未通过：{conclusion}");
            }
        }
        DbAction::Restore { input, force } => {
            let target = store::backup::restore_from(&input, &config.data_dir, force).await?;
            println!("已恢复到：{}", target.display());
            println!("提示：请确认服务端已停止，再启动它以按需补齐迁移");
        }
    }
    Ok(())
}
