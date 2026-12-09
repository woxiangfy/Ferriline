//! 地址与目标规则匹配（服务端 IP 白名单、客户端目标白名单共用）。
//!
//! 支持的写法（设计文档 8.10）：
//!
//! | 写法 | 含义 |
//! | --- | --- |
//! | `10.0.0.0/8` | 目标解析为 IP 后命中该网段（不看端口） |
//! | `10.0.0.0/8:22` | 网段 + 端口 |
//! | `198.51.100.7` / `198.51.100.7:22` | 单个 IP（可带端口） |
//! | `[2001:db8::1]:22` | IPv6 带端口（方括号形式） |
//! | `127.0.0.1:22` / `127.0.0.1` | 主机字符串相等（可带端口） |
//! | `*.example.com` | 后缀通配，只匹配子域（不含裸域） |
//!
//! 解析失败一律视为「不匹配且需报错」：调用方必须把它当成拒绝，不能静默放行。

use std::net::IpAddr;

/// 一个 IP 网段（单 IP 就是 /32 或 /128）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    /// 解析 `10.0.0.0/8`、`198.51.100.7`、`2001:db8::/32`
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("IP 规则为空".to_string());
        }
        let (addr_text, prefix) = match text.split_once('/') {
            Some((addr, bits)) => {
                let prefix: u8 = bits.parse().map_err(|_| format!("网段前缀非法: {text}"))?;
                (addr, Some(prefix))
            }
            None => (text, None),
        };
        let addr: IpAddr = addr_text
            .parse()
            .map_err(|_| format!("IP 地址非法: {text}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            return Err(format!("网段前缀超出范围: {text}"));
        }
        Ok(Self { addr, prefix })
    }

    /// 是否包含该 IP（不同地址族不匹配）
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = v4_mask(self.prefix);
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = v6_mask(self.prefix);
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

fn v4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

fn v6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

/// 判断 IP 是否命中白名单；规则列表为空表示不限制
///
/// 先把全部规则解析完再匹配：任一条非法就返回 `Err`，宁可拒绝接入，
/// 也不要把「配置笔误」变成放行（也不能因为前一条命中就跳过后面非法规则的校验）。
pub fn ip_allowed(rules: &[String], ip: IpAddr) -> Result<bool, String> {
    if rules.is_empty() {
        return Ok(true);
    }
    let mut nets = Vec::with_capacity(rules.len());
    for rule in rules {
        nets.push(IpNet::parse(rule)?);
    }
    Ok(nets.iter().any(|net| net.contains(ip)))
}

/// 目标规则（`target_allowlist` 的一条）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRule {
    /// 主机部分：可能是 IP、网段或主机名（小写）
    host: String,
    /// 网段（host 为 CIDR 或单个 IP 时）
    net: Option<IpNet>,
    /// 端口（None 表示任意端口）
    port: Option<u16>,
    /// `*.example.com` 的后缀（以 `.` 开头）
    suffix: Option<String>,
}

impl TargetRule {
    /// 解析一条目标规则
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("目标规则为空".to_string());
        }
        let (host_part, port) = split_port(text)?;
        if host_part.is_empty() {
            return Err(format!("目标规则缺少主机: {text}"));
        }

        // 通配后缀：`*.example.com`
        if let Some(rest) = host_part.strip_prefix("*.") {
            if rest.is_empty() {
                return Err(format!("目标规则通配非法: {text}"));
            }
            return Ok(Self {
                host: host_part.to_ascii_lowercase(),
                net: None,
                port,
                suffix: Some(format!(".{}", rest.to_ascii_lowercase())),
            });
        }

        // IP / 网段
        if let Ok(net) = IpNet::parse(host_part) {
            return Ok(Self {
                host: host_part.to_ascii_lowercase(),
                net: Some(net),
                port,
                suffix: None,
            });
        }

        // 主机名：仅做字符串相等（不做 DNS 解析，避免规则随解析结果漂移）
        Ok(Self {
            host: host_part.to_ascii_lowercase(),
            net: None,
            port,
            suffix: None,
        })
    }

    /// 目标是否命中
    ///
    /// `host` 是隧道配置里写的目标主机（可能是 IP 也可能是域名）。
    pub fn matches(&self, host: &str, port: u16) -> bool {
        if let Some(expected) = self.port
            && expected != port
        {
            return false;
        }
        let host_lower = host.trim().to_ascii_lowercase();

        if let Some(net) = self.net {
            // 目标写成 IP 才可能命中网段；域名不做 DNS 解析
            return host_lower
                .parse::<IpAddr>()
                .map(|ip| net.contains(ip))
                .unwrap_or(false);
        }
        if let Some(suffix) = &self.suffix {
            return host_lower.ends_with(suffix.as_str()) && host_lower.len() > suffix.len();
        }
        self.host == host_lower
    }
}

/// 拆出可选的端口部分，其余原样返回
///
/// 只认「恰好一个冒号且尾部是数字」的形式，避免把 IPv6 地址当端口切。
fn split_port(text: &str) -> Result<(&str, Option<u16>), String> {
    // `[::1]:22`
    if let Some(rest) = text.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else {
            return Err(format!("IPv6 规则缺少 ]: {text}"));
        };
        if tail.is_empty() {
            return Ok((addr, None));
        }
        let Some(port_text) = tail.strip_prefix(':') else {
            return Err(format!("IPv6 规则端口非法: {text}"));
        };
        return Ok((addr, Some(parse_port(port_text)?)));
    }

    if text.matches(':').count() == 1
        && let Some((host, port_text)) = text.rsplit_once(':')
        && port_text.chars().all(|ch| ch.is_ascii_digit())
    {
        return Ok((host, Some(parse_port(port_text)?)));
    }
    Ok((text, None))
}

fn parse_port(text: &str) -> Result<u16, String> {
    let port: u16 = text.parse().map_err(|_| format!("端口非法: {text}"))?;
    if port == 0 {
        return Err("端口不能为 0".to_string());
    }
    Ok(port)
}

/// 判断目标是否在白名单内；空列表表示不限制
///
/// 与 [`ip_allowed`] 同一口径：先解析全部规则，任一条非法即 `Err`。
pub fn target_allowed(rules: &[String], host: &str, port: u16) -> Result<bool, String> {
    if rules.is_empty() {
        return Ok(true);
    }
    let mut parsed = Vec::with_capacity(rules.len());
    for rule in rules {
        parsed.push(TargetRule::parse(rule)?);
    }
    Ok(parsed.iter().any(|rule| rule.matches(host, port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipnet_matches_v4() {
        let net = IpNet::parse("10.0.0.0/8").unwrap();
        assert!(net.contains("10.1.2.3".parse().unwrap()));
        assert!(!net.contains("11.1.2.3".parse().unwrap()));

        let single = IpNet::parse("198.51.100.7").unwrap();
        assert!(single.contains("198.51.100.7".parse().unwrap()));
        assert!(!single.contains("198.51.100.8".parse().unwrap()));
    }

    #[test]
    fn ipnet_matches_v6_and_rejects_cross_family() {
        let net = IpNet::parse("2001:db8::/32").unwrap();
        assert!(net.contains("2001:db8::1".parse().unwrap()));
        assert!(!net.contains("2001:db9::1".parse().unwrap()));
        assert!(!net.contains("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn ip_allowed_empty_means_unrestricted() {
        assert!(ip_allowed(&[], "1.2.3.4".parse().unwrap()).unwrap());
        let rules = vec!["203.0.113.0/24".to_string()];
        assert!(ip_allowed(&rules, "203.0.113.9".parse().unwrap()).unwrap());
        assert!(!ip_allowed(&rules, "203.0.114.9".parse().unwrap()).unwrap());
    }

    #[test]
    fn invalid_ip_rule_is_error() {
        let rules = vec!["10.0.0.0/99".to_string()];
        assert!(ip_allowed(&rules, "10.0.0.1".parse().unwrap()).is_err());
    }

    #[test]
    fn invalid_rule_is_not_skipped_after_a_hit() {
        // F9：前一条已命中时，后面非法规则仍必须报错，不能被静默忽略
        let rules = vec!["203.0.113.0/24".to_string(), "10.0.0.0/99".to_string()];
        assert!(ip_allowed(&rules, "203.0.113.9".parse().unwrap()).is_err());

        let targets = vec!["127.0.0.1:22".to_string(), "10.0.0.1:0".to_string()];
        assert!(target_allowed(&targets, "127.0.0.1", 22).is_err());
    }

    #[test]
    fn target_rule_host_with_port() {
        let rule = TargetRule::parse("127.0.0.1:22").unwrap();
        assert!(rule.matches("127.0.0.1", 22));
        assert!(!rule.matches("127.0.0.1", 23));
        assert!(!rule.matches("127.0.0.2", 22));
    }

    #[test]
    fn target_rule_hostname_and_wildcard() {
        let rule = TargetRule::parse("db.internal").unwrap();
        assert!(rule.matches("DB.internal", 3306));
        let wildcard = TargetRule::parse("*.example.com").unwrap();
        assert!(wildcard.matches("api.example.com", 80));
        assert!(!wildcard.matches("example.com", 80));
    }

    #[test]
    fn target_rule_cidr_matches_only_literal_ip() {
        let rule = TargetRule::parse("10.0.0.0/8").unwrap();
        assert!(rule.matches("10.2.3.4", 1234));
        assert!(!rule.matches("localhost", 1234));

        let with_port = TargetRule::parse("10.0.0.0/8:22").unwrap();
        assert!(with_port.matches("10.2.3.4", 22));
        assert!(!with_port.matches("10.2.3.4", 23));
    }

    #[test]
    fn target_rule_ipv6_with_port() {
        let rule = TargetRule::parse("[2001:db8::1]:22").unwrap();
        assert!(rule.matches("2001:db8::1", 22));
        assert!(!rule.matches("2001:db8::1", 80));
        // 裸 IPv6 不应被当端口切分
        let bare = TargetRule::parse("2001:db8::1").unwrap();
        assert!(bare.matches("2001:db8::1", 443));
    }

    #[test]
    fn target_allowlist_empty_means_unrestricted() {
        assert!(target_allowed(&[], "10.0.0.1", 22).unwrap());
        let rules = vec!["127.0.0.1:22".to_string(), "10.0.0.0/8".to_string()];
        assert!(target_allowed(&rules, "127.0.0.1", 22).unwrap());
        assert!(target_allowed(&rules, "10.1.1.1", 3306).unwrap());
        assert!(!target_allowed(&rules, "192.168.1.1", 22).unwrap());
    }

    #[test]
    fn invalid_target_rule_is_error() {
        let rules = vec!["10.0.0.1:0".to_string()];
        assert!(target_allowed(&rules, "10.0.0.1", 22).is_err());
    }
}
