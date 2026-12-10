//! 接入码生成：把 token、接入点列表、证书 pin 打包成一条字符串（ADR-010 / ADR-014 / ADR-015）。
//!
//! v2 起接入码只描述**接入点**（地址 + 该端口允许的方式），不写「用哪条承载」——
//! 那由服务端在端口上按连接内容协商。ADR-015 让方式跟着端点走，于是同一个 `host:port`
//! 会写两条端点：`x=tcp`（TLS / WSS / HTTP 升级 / 明文）与 `x=udp`（QUIC）。

use frl_proto::carrier;
use frl_proto::invite::{Invite, InviteEndpoint};

use crate::store::EndpointRow;

/// 从 `host:port` 中取出端口
fn port_of(listen: &str) -> Option<u16> {
    listen.rsplit_once(':')?.1.parse::<u16>().ok()
}

/// 生成接入码；`public_host` 是服务端对外可达的主机名或 IP
///
/// 只收接入点：写进接入码是「连哪个地址、这个地址接受哪些方式」，
/// 具体协商由服务端在端口上完成。tcp 条目排在前（绝大多数部署先通 TCP）。
pub fn build_invite(
    public_host: &str,
    endpoints: &[EndpointRow],
    pin: &str,
    token: &str,
    name: &str,
) -> String {
    let mut sorted: Vec<&EndpointRow> = endpoints.iter().filter(|row| row.enabled != 0).collect();
    sorted.sort_by(|a, b| a.listen.cmp(&b.listen));

    // 分两趟收集：tcp 条目整体排在 udp 前面
    let mut tcp_points: Vec<InviteEndpoint> = Vec::new();
    let mut udp_points: Vec<InviteEndpoint> = Vec::new();
    for row in sorted {
        let Some(port) = port_of(&row.listen) else {
            continue;
        };
        let addr = format!("{public_host}:{port}");
        let methods = carrier::normalize(&row.method_list());
        let tcp: Vec<String> = methods
            .iter()
            .filter(|method| !carrier::is_udp(method))
            .cloned()
            .collect();
        let udp: Vec<String> = methods
            .iter()
            .filter(|method| carrier::is_udp(method))
            .cloned()
            .collect();
        if !tcp.is_empty() {
            tcp_points.push(
                InviteEndpoint::point("tcp", addr.as_str())
                    .with_path(row.path.clone())
                    .with_methods(tcp),
            );
        }
        if !udp.is_empty() {
            udp_points.push(InviteEndpoint::point("udp", addr.as_str()).with_methods(udp));
        }
    }

    let points: Vec<InviteEndpoint> = tcp_points.into_iter().chain(udp_points).collect();
    let mut invite = Invite::new(token, points, pin);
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
            path: "/ws/a1b2c3d4e5f6".to_string(),
            methods: serde_json::to_string(methods).unwrap(),
            enabled,
        }
    }

    fn invite_of(rows: &[EndpointRow]) -> Invite {
        let pin = frl_proto::invite::format_pin(&[0u8; 32]);
        let text = build_invite("ferriline.example.com", rows, &pin, "tok", "laptop");
        Invite::parse(&text).unwrap()
    }

    #[test]
    fn one_port_serves_both_tcp_and_udp() {
        let rows = vec![endpoint(
            1,
            "default",
            "0.0.0.0:8024",
            &["wss", "tls", "quic"],
            1,
        )];
        let invite = invite_of(&rows);
        // 同一个端口两条端点：tcp 在前、udp 在后
        assert_eq!(invite.endpoints.len(), 2);
        assert_eq!(invite.endpoints[0].transport.as_deref(), Some("tcp"));
        assert_eq!(invite.endpoints[0].addr, "ferriline.example.com:8024");
        assert_eq!(
            invite.endpoints[0].methods.as_deref(),
            Some(&["wss".to_string(), "tls".to_string()][..])
        );
        assert_eq!(invite.endpoints[1].transport.as_deref(), Some("udp"));
        assert_eq!(invite.endpoints[1].addr, "ferriline.example.com:8024");
        assert_eq!(
            invite.endpoints[1].methods.as_deref(),
            Some(&["quic".to_string()][..])
        );
        // 路径按端点带上，客户端不用猜
        assert_eq!(
            invite.endpoints[0].path.as_deref(),
            Some("/ws/a1b2c3d4e5f6")
        );
        assert!(invite.endpoints[1].path.is_none());
        assert_eq!(invite.token, "tok");
        assert_eq!(invite.name.as_deref(), Some("laptop"));
    }

    #[test]
    fn only_udp_endpoint_has_no_tcp_entry() {
        let rows = vec![endpoint(1, "quic-only", "0.0.0.0:8443", &["quic"], 1)];
        let invite = invite_of(&rows);
        assert_eq!(invite.endpoints.len(), 1);
        assert_eq!(invite.endpoints[0].transport.as_deref(), Some("udp"));
    }

    #[test]
    fn disabled_endpoint_is_skipped() {
        let rows = vec![
            endpoint(1, "old", "0.0.0.0:8099", &["tls"], 0),
            endpoint(2, "live", "0.0.0.0:8024", &["tls"], 1),
        ];
        let invite = invite_of(&rows);
        assert_eq!(invite.endpoints.len(), 1);
        assert_eq!(invite.endpoints[0].addr, "ferriline.example.com:8024");
    }

    #[test]
    fn endpoint_without_methods_is_not_advertised() {
        // 勾不出任何方式 = 这个端口服务不了连接，写进接入码只会让客户端白试
        let rows = vec![endpoint(1, "empty", "0.0.0.0:8024", &[], 1)];
        let pin = frl_proto::invite::format_pin(&[0u8; 32]);
        let text = build_invite("ferriline.example.com", &rows, &pin, "tok", "laptop");
        assert_eq!(
            Invite::parse(&text),
            Err(frl_proto::invite::InviteError::MissingEndpoints)
        );
    }

    #[test]
    fn listen_without_port_is_skipped() {
        let rows = vec![endpoint(1, "bad", "0.0.0.0", &["tls"], 1)];
        let pin = frl_proto::invite::format_pin(&[0u8; 32]);
        let text = build_invite("ferriline.example.com", &rows, &pin, "tok", "laptop");
        assert_eq!(
            Invite::parse(&text),
            Err(frl_proto::invite::InviteError::MissingEndpoints)
        );
    }
}
