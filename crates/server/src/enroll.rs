//! 接入码生成：把 token、有序端点、证书 pin 打包成一条字符串（ADR-010）。

use frl_proto::invite::{Invite, InviteEndpoint};

use crate::store::CarrierRow;

/// 端点排序：按「最易穿透且默认安全」的顺序尝试（顺序由 `frl_proto::carrier` 统一定义）
fn carrier_rank(name: &str) -> u8 {
    frl_proto::carrier::rank(name)
}

/// 从 `host:port` 中取出端口
fn port_of(listen: &str) -> Option<u16> {
    listen.rsplit_once(':')?.1.parse::<u16>().ok()
}

/// 生成接入码；`public_host` 是服务端对外可达的主机名或 IP
pub fn build_invite(
    public_host: &str,
    carriers: &[CarrierRow],
    pin: &str,
    token: &str,
    name: &str,
) -> String {
    let mut enabled: Vec<&CarrierRow> = carriers.iter().filter(|row| row.enabled != 0).collect();
    enabled.sort_by_key(|row| (carrier_rank(&row.name), row.name.clone()));

    let endpoints: Vec<InviteEndpoint> = enabled
        .into_iter()
        .filter_map(|row| {
            let port = port_of(&row.listen)?;
            let mut endpoint =
                InviteEndpoint::new(row.name.clone(), format!("{public_host}:{port}"));
            if let Some(path) = row.path.clone() {
                endpoint = endpoint.with_path(path);
            }
            Some(endpoint)
        })
        .collect();

    let mut invite = Invite::new(token, endpoints, pin);
    invite.name = Some(name.to_string());
    invite.encode()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carrier(name: &str, enabled: i64, listen: &str) -> CarrierRow {
        CarrierRow {
            name: name.to_string(),
            enabled,
            listen: listen.to_string(),
            secure: if matches!(name, "tls" | "wss" | "quic") {
                1
            } else {
                0
            },
            path: None,
        }
    }

    #[test]
    fn secure_carrier_first_and_disabled_skipped() {
        let rows = vec![
            carrier("tcp", 1, "0.0.0.0:8025"),
            carrier("tls", 1, "0.0.0.0:8024"),
            carrier("quic", 0, "0.0.0.0:8027"),
        ];
        let pin = frl_proto::invite::format_pin(&[0u8; 32]);
        let text = build_invite("ferriline.example.com", &rows, &pin, "tok", "laptop");
        let invite = Invite::parse(&text).unwrap();
        assert_eq!(invite.endpoints.len(), 2);
        assert_eq!(invite.endpoints[0].carrier, "tls");
        assert_eq!(invite.endpoints[0].addr, "ferriline.example.com:8024");
        assert_eq!(invite.endpoints[1].carrier, "tcp");
        assert_eq!(invite.name.as_deref(), Some("laptop"));
        assert_eq!(invite.token, "tok");
    }
}
