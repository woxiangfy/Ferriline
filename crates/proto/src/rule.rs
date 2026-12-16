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

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 一个 IP 网段（单 IP 就是 /32 或 /128）
///
/// 整个仓库唯一的 CIDR 解析实现：服务端隧道来源 ACL（拒绝日志按 `Display` 归因）、
/// 客户端 IP 白名单、目标白名单都走这里。解析时统一做两件归一化：
/// - `::ffff:a.b.c.d` 归成 IPv4，避免双栈监听下按 v4 写的规则漏判；
/// - 主机位清零，`10.9.1.2/16` 与 `10.9.0.0/16` 成为同一个值，日志文案与节流键
///   （`RejectKey` 按值 `Hash`）才不会把一条规则拆成两个窗口。
///
/// 构造后 `addr` 恒为主机位为 0 的规范值，等价写法 `Eq` / `Hash` / `Display` 全部一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
        let (addr_text, prefix_text) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let addr: IpAddr = addr_text
            .parse()
            .map_err(|_| format!("既不是 IPv4 也不是 IPv6 地址: {text}"))?;
        let addr = normalize(addr);
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_text {
            Some(bits) => bits
                .parse::<u8>()
                .map_err(|_| format!("前缀长度 {bits} 不是数字"))
                .and_then(|value| {
                    if value > max {
                        Err(format!("前缀长度 {value} 超出 {max}"))
                    } else {
                        Ok(value)
                    }
                })?,
            None => max,
        };
        Ok(Self {
            addr: clear_host_bits(addr, prefix),
            prefix,
        })
    }

    /// 是否包含该 IP（不同地址族不匹配）
    ///
    /// 入参同样先归一化：双栈监听下对端常以 `::ffff:a.b.c.d` 出现，规则是按 v4
    /// 写的，不归一会漏判（见 `v4_mapped_peer_matches_v4_rule`）。
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = normalize(ip);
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

    /// 无锁节流槽位用的紧凑编码：地址 16 字节（v4 占低 4 字节）+ 前缀长度
    ///
    /// UDP 的拒绝计数槽把键放进原子量（15 册阶段 3），需要从网段拿到逐字节形式；
    /// `parse` 已做过 normalize 与主机位清零，编码天然是规范值。
    pub fn octets_and_prefix(&self) -> ([u8; 16], u8) {
        let mut bytes = [0u8; 16];
        match self.addr {
            IpAddr::V4(v4) => bytes[..4].copy_from_slice(&v4.octets()),
            IpAddr::V6(v6) => bytes.copy_from_slice(&v6.octets()),
        }
        (bytes, self.prefix)
    }
}

impl std::fmt::Display for IpNet {
    /// 归一化的 `a.b.c.d/len`：`parse` 已 `normalize` 并清零主机位，输出天然是 v4 形式
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// 把 `::ffff:1.2.3.4` 归一成 v4，否则「按 v4 写的规则」在双栈监听下会漏判
fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// 主机位清零，得到规则的规范写法
fn clear_host_bits(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(Ipv4Addr::from(u32::from(v4) & v4_mask(prefix))),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & v6_mask(prefix))),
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

        assert!(IpNet::parse("not-an-ip").is_err());
        assert!(IpNet::parse("10.0.0.0/").is_err());
        assert!(IpNet::parse("2001:db8::/129").is_err());
    }

    /// 日志与记录里显示的是归一化后的 CIDR；`/0` 与主机路由都不能丢前缀
    #[test]
    fn net_display_is_normalized() {
        let display = |text: &str| IpNet::parse(text).unwrap().to_string();
        assert_eq!(display("10.0.0.0/8"), "10.0.0.0/8");
        assert_eq!(display("203.0.113.9"), "203.0.113.9/32");
        assert_eq!(display("2001:db8::/32"), "2001:db8::/32");
        assert_eq!(display("0.0.0.0/0"), "0.0.0.0/0");
        assert_eq!(display("::ffff:203.0.113.9/24"), "203.0.113.0/24");
        // 主机位必须清零：否则拒绝记录里写的是 `10.9.1.2/16`，运维拿它去配置里搜不到
        assert_eq!(display("10.9.1.2/16"), "10.9.0.0/16");
        assert_eq!(display("2001:db8:1234::9/48"), "2001:db8:1234::/48");
    }

    /// 同一条规则的两种写法必须等价：既影响 `Display`，也影响节流键（`Hash` / `Eq`）
    ///
    /// 不等价时，配置里同时出现 `10.9.0.0/16` 与 `10.9.1.2/16` 会得到两个
    /// `RejectKey`，各占一个 60s 窗口，同一规则被记成两行。
    #[test]
    fn equivalent_spellings_are_the_same_net() {
        assert_eq!(
            IpNet::parse("10.9.1.2/16").unwrap(),
            IpNet::parse("10.9.0.0/16").unwrap()
        );
        assert_eq!(
            IpNet::parse("::ffff:10.9.1.2/16").unwrap(),
            IpNet::parse("10.9.0.0/16").unwrap(),
            "v4-mapped 与 v4 也要归成同一个值"
        );
    }

    /// 双栈监听下对端常以 `::ffff:a.b.c.d` 出现，按 v4 写的白名单/隧道 ACL 必须命中
    #[test]
    fn v4_mapped_peer_matches_v4_rule() {
        let net = IpNet::parse("127.0.0.1/32").unwrap();
        assert!(net.contains("::ffff:127.0.0.1".parse().unwrap()));
        assert!(
            ip_allowed(
                &["10.0.0.0/8".to_string()],
                "::ffff:10.1.2.3".parse().unwrap()
            )
            .unwrap()
        );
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
