//! 接入码生成：把 token、服务器级握手路径、允许的方式并集、证书 pin 打包成一条字符串
//! （ADR-010 / ADR-015 / ADR-016）。
//!
//! 接入码**不含地址**：服务端的公网 IP / 端口映射由客户端用 `--server` 显式给出
//! （`--server host:8024,8443` 为有序故障切换列表），避免把 NAT 后的错误地址固化进凭据。
//! 握手路径是服务器级设置，所有接入点共用；方式取所有启用接入点的并集，只声明
//! `wss` / `httpupgrade` / `quic`（见 [`frl_proto::carrier::advertised`]）。

use frl_proto::carrier;
use frl_proto::invite::Invite;

use crate::store::EndpointRow;

/// 按监听地址排序的启用接入点
pub fn enabled_endpoints(endpoints: &[EndpointRow]) -> Vec<&EndpointRow> {
    let mut list: Vec<&EndpointRow> = endpoints.iter().filter(|row| row.enabled != 0).collect();
    list.sort_by(|a, b| a.listen.cmp(&b.listen));
    list
}

/// 从 `host:port` 中取出端口（生成客户端启动命令时用）
pub fn listen_port(listen: &str) -> Option<u16> {
    listen.rsplit_once(':')?.1.parse::<u16>().ok()
}

/// 接入码里要声明的接入方式：启用接入点方式的并集
///
/// 只保留可对外声明的方式（wss / httpupgrade / quic）；裸 tls 与明文方式仅供调试。
/// 返回空表示「没有可用接入点」——调用方必须拒绝发码，否则客户端拿到的码连接必失败。
pub fn invite_methods(endpoints: &[EndpointRow]) -> Vec<String> {
    let mut all = Vec::new();
    for row in enabled_endpoints(endpoints) {
        if listen_port(&row.listen).is_none() {
            continue;
        }
        all.extend(row.method_list());
    }
    carrier::normalize(&all)
        .into_iter()
        .filter(|name| carrier::advertised(name))
        .collect()
}

/// 生成地址提示：`host:8024,8443`（按启用接入点的监听顺序）
///
/// 只用于界面 / CLI 展示启动命令；接入码本身不含地址。客户端把这组地址当作
/// 有序候选：只用第一个，故障时才切下一个。
pub fn port_hint(endpoints: &[EndpointRow], host: &str) -> Option<String> {
    let ports: Vec<u16> = enabled_endpoints(endpoints)
        .into_iter()
        .filter_map(|row| listen_port(&row.listen))
        .collect();
    let first = *ports.first()?;
    let mut text = format!("{host}:{first}");
    for port in &ports[1..] {
        text.push_str(&format!(",{port}"));
    }
    Some(text)
}

/// 生成接入码
///
/// `methods` 必须是 [`invite_methods`] 的结果且非空（调用方负责校验）；`path` 来自
/// `store.bridge_path()`。
pub fn build_invite(path: &str, methods: &[String], pin: &str, token: &str, name: &str) -> String {
    let mut invite = Invite::new(token, path, methods.to_vec(), pin);
    invite.name = Some(name.to_string());
    invite.encode()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(id: i64, name: &str, listen: &str, methods: &[&str], enabled: i64) -> EndpointRow {
        EndpointRow {
            id,
            name: name.to_string(),
            listen: listen.to_string(),
            methods: serde_json::to_string(methods).unwrap(),
            enabled,
        }
    }

    fn invite_of(rows: &[EndpointRow]) -> frl_proto::invite::Invite {
        let pin = frl_proto::invite::format_pin(&[0u8; 32]);
        let methods = invite_methods(rows);
        let text = build_invite("/ws/server", &methods, &pin, "tok", "laptop");
        frl_proto::invite::Invite::parse(&text).unwrap()
    }

    #[test]
    fn invite_is_flat_and_uses_method_union() {
        let rows = vec![
            endpoint(1, "second", "0.0.0.0:8443", &["quic"], 1),
            endpoint(2, "first", "0.0.0.0:8024", &["wss", "httpupgrade"], 1),
        ];
        let invite = invite_of(&rows);
        assert_eq!(invite.version, frl_proto::invite::INVITE_VERSION);
        assert_eq!(invite.path, "/ws/server");
        assert_eq!(
            invite.methods,
            vec![
                "wss".to_string(),
                "httpupgrade".to_string(),
                "quic".to_string()
            ]
        );
        assert_eq!(invite.token, "tok");
        assert_eq!(invite.name.as_deref(), Some("laptop"));
    }

    #[test]
    fn debug_and_plaintext_methods_are_not_advertised() {
        let rows = vec![endpoint(
            1,
            "mix",
            "0.0.0.0:8024",
            &["tls", "ws", "tcp", "wss"],
            1,
        )];
        assert_eq!(invite_methods(&rows), vec!["wss".to_string()]);
    }

    #[test]
    fn disabled_endpoint_is_skipped() {
        let rows = vec![
            endpoint(1, "old", "0.0.0.0:8099", &["wss"], 0),
            endpoint(2, "live", "0.0.0.0:8024", &["wss"], 1),
        ];
        assert_eq!(invite_methods(&rows), vec!["wss".to_string()]);
    }

    #[test]
    fn no_usable_endpoint_yields_no_methods() {
        let rows = vec![
            endpoint(1, "empty", "0.0.0.0:8024", &[], 1),
            endpoint(2, "debug", "0.0.0.0:8443", &["tls", "tcp"], 1),
            endpoint(3, "off", "0.0.0.0:9443", &["wss"], 0),
            endpoint(4, "bad-listen", "0.0.0.0", &["wss"], 1),
        ];
        assert!(
            invite_methods(&rows).is_empty(),
            "没有可声明方式时应由调用方拒绝发码"
        );
    }

    #[test]
    fn port_hint_joins_endpoints_in_order() {
        let rows = vec![
            endpoint(1, "second", "0.0.0.0:8443", &["wss"], 1),
            endpoint(2, "first", "0.0.0.0:8024", &["wss"], 1),
            endpoint(3, "bad", "0.0.0.0", &["wss"], 1),
            endpoint(4, "off", "0.0.0.0:8099", &["wss"], 0),
        ];
        assert_eq!(
            port_hint(&rows, "example.com").as_deref(),
            Some("example.com:8024,8443")
        );
        assert_eq!(port_hint(&[], "example.com"), None);
        assert_eq!(listen_port("0.0.0.0"), None);
    }
}
