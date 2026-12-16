//! `frl admin`：管理面口令与入口路径。

use anyhow::{Context, Result, bail};

use crate::auth;
use crate::cli::AdminAction;
use crate::config::Config;
use crate::store::Store;

pub(crate) async fn admin_command(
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
    let file = config.data_dir.join(crate::admin_prefix::ADMIN_PATH_FILE);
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

    let prefix = crate::admin_prefix::resolve_prefix(config)?;
    let scheme = if config.admin.tls { "https" } else { "http" };
    let port = config
        .admin
        .bind
        .parse::<std::net::SocketAddr>()
        .map(|addr| addr.port())
        .unwrap_or(8080);

    if prefix.is_empty() {
        println!("管理面入口：{scheme}://{}/（根路径）", config.admin.bind);
        println!("  提示：[admin] path = \"auto\" 可改成随机前缀，前缀之外直接断连");
        return Ok(());
    }

    println!("管理面入口：{scheme}://{}{prefix}/", config.admin.bind);
    println!("  前缀文件：{}（0600）", file.display());
    println!("  前缀之外一律直接断连（含 /healthz、/metrics）：探针与抓取也要带上前缀");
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
