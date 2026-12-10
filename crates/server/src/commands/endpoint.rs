//! `frl endpoint`：接入点（端口 + 允许的接入方式）管理。

use anyhow::{Result, bail};

use crate::cli::EndpointAction;
use crate::store::{EndpointRow, Store};

pub(crate) async fn endpoint_command(store: &Store, action: EndpointAction) -> Result<()> {
    match action {
        EndpointAction::List => {
            print_endpoints(&store.bridge_endpoints().await?);
            println!();
            println!(
                "服务器级握手路径（所有接入点共用）: {}",
                store.bridge_path().await?
            );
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
        EndpointAction::RotatePath => {
            let path = store.rotate_bridge_path("cli").await?;
            println!("服务器级握手路径已换成 {path}");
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

fn print_endpoints(endpoints: &[EndpointRow]) {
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
