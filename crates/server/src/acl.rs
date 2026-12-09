//! 隧道级来源地址过滤（CIDR）。
//!
//! 与 `security` 里的全局策略不同，这里判断的是「**这一条隧道**允许谁来连」：
//! 把内网服务暴露到公网时，运维通常只希望自己的办公网或跳板机能访问。
//!
//! 规则语义（刻意从简，避免出现「以为拦住了其实没拦」的歧义）：
//! - `deny` 优先，命中即拒绝；
//! - `allow` 为空表示不限来源；
//! - `allow` 非空时，来源必须落在其中；
//! - 不支持域名、通配符与取反，写错就是解析错误，不做「尽力猜测」。

use std::net::IpAddr;

/// 一条隧道生效的来源规则
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Acl {
    allow: Vec<Net>,
    deny: Vec<Net>,
    /// 「拒绝一切」：规则解析失败时的兜底，保证配置写错不会退化成放行
    deny_all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Acl {
    /// 从两段逗号分隔的 CIDR 构造；空串表示该侧不设规则
    pub fn parse(allow: &str, deny: &str) -> Result<Self, String> {
        Ok(Self {
            allow: parse_list(allow, "allow_cidrs")?,
            deny: parse_list(deny, "deny_cidrs")?,
            deny_all: false,
        })
    }

    /// 拒绝一切来源
    ///
    /// 用于「规则存在但解析不了」的场景（手工改库、旧版本遗留数据）。宁可断掉，
    /// 也不能让一条被以为「已限制来源」的隧道实际对全网开放。
    pub fn deny_all() -> Self {
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
            deny_all: true,
        }
    }

    /// 该来源是否允许接入
    pub fn permits(&self, peer: IpAddr) -> bool {
        if self.deny_all {
            return false;
        }
        let peer = normalize(peer);
        if self.deny.iter().any(|net| net.contains(peer)) {
            return false;
        }
        if self.allow.is_empty() {
            return true;
        }
        self.allow.iter().any(|net| net.contains(peer))
    }
}

fn parse_list(text: &str, field: &str) -> Result<Vec<Net>, String> {
    let mut out = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        out.push(Net::parse(item).map_err(|err| format!("{field} 里的 {item} 无法解析：{err}"))?);
    }
    Ok(out)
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

impl Net {
    fn parse(text: &str) -> Result<Self, String> {
        let (addr_text, prefix_text) = match text.split_once('/') {
            Some((addr, prefix)) => (addr, Some(prefix)),
            None => (text, None),
        };
        let addr: IpAddr = addr_text
            .parse()
            .map_err(|_| "既不是 IPv4 也不是 IPv6 地址".to_string())?;
        let addr = normalize(addr);
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_text {
            Some(text) => text
                .parse::<u8>()
                .map_err(|_| format!("前缀长度 {text} 不是数字"))
                .and_then(|value| {
                    if value > max {
                        Err(format!("前缀长度 {value} 超出 {max}"))
                    } else {
                        Ok(value)
                    }
                })?,
            None => max,
        };
        Ok(Self { addr, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => matches_bits(
                u32::from(net) as u128,
                u32::from(ip) as u128,
                self.prefix,
                32,
            ),
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                matches_bits(u128::from(net), u128::from(ip), self.prefix, 128)
            }
            _ => false,
        }
    }
}

fn matches_bits(net: u128, ip: u128, prefix: u8, width: u8) -> bool {
    // 掩码必须在**地址族自己的宽度**里移位：v4 的 /8 是 `0xFF000000`，
    // 若按 128 位移位会得到 0，于是「任何地址都匹配」——这正是 e2e 抓到的 bug。
    // /0 必须单独处理：`<< 128` 在 Rust 里是溢出，debug 下会直接 panic
    if prefix == 0 {
        return true;
    }
    let full: u128 = match width {
        32 => u32::MAX as u128,
        _ => u128::MAX,
    };
    if prefix >= width {
        return (net & full) == (ip & full);
    }
    let mask = (full << (width as u32 - prefix as u32)) & full;
    (net & mask) == (ip & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn empty_rules_allow_everything() {
        let acl = Acl::parse("", "").unwrap();
        assert!(acl.permits(ip("203.0.113.9")));
        assert!(acl.permits(ip("10.0.0.1")));
    }

    /// 回归：v4 掩码若按 128 位移位会退化成 0（放行所有人），这个断言曾经漏掉
    #[test]
    fn ipv4_mask_is_computed_in_32_bits() {
        let acl = Acl::parse("10.0.0.0/8", "").unwrap();
        assert!(acl.permits(ip("10.1.2.3")));
        assert!(!acl.permits(ip("127.0.0.1")), "回环地址不在 10.0.0.0/8 内");
        assert!(!acl.permits(ip("192.168.1.1")));
    }

    #[test]
    fn allowlist_only_lets_listed_networks_in() {
        let acl = Acl::parse("10.0.0.0/8, 192.168.1.0/24", "").unwrap();
        assert!(acl.permits(ip("10.9.9.9")));
        assert!(acl.permits(ip("192.168.1.55")));
        assert!(!acl.permits(ip("192.168.2.1")));
        assert!(!acl.permits(ip("203.0.113.9")));
    }

    #[test]
    fn deny_wins_over_allow() {
        let acl = Acl::parse("10.0.0.0/8", "10.1.2.3").unwrap();
        assert!(acl.permits(ip("10.1.2.4")));
        assert!(!acl.permits(ip("10.1.2.3")), "deny 必须优先于 allow");
    }

    #[test]
    fn single_address_without_prefix_is_host_route() {
        let acl = Acl::parse("203.0.113.9", "").unwrap();
        assert!(acl.permits(ip("203.0.113.9")));
        assert!(!acl.permits(ip("203.0.113.10")));
    }

    #[test]
    fn full_prefix_matches_exactly() {
        let acl = Acl::parse("0.0.0.0/0", "").unwrap();
        assert!(acl.permits(ip("1.2.3.4")), "/0 应匹配任意 v4");
        let v6 = Acl::parse("::/0", "").unwrap();
        assert!(v6.permits(ip("2001:db8::1")), "/0 应匹配任意 v6");
    }

    #[test]
    fn ipv6_prefix_and_family_isolation() {
        let acl = Acl::parse("2001:db8::/32", "").unwrap();
        assert!(acl.permits(ip("2001:db8:1::1")));
        assert!(!acl.permits(ip("2001:db9::1")));
        assert!(!acl.permits(ip("10.0.0.1")), "跨地址族不应匹配");
    }

    #[test]
    fn v4_mapped_v6_peer_matches_v4_rules() {
        // 双栈监听时对端常以 ::ffff:a.b.c.d 出现，规则是 v4 写的
        let acl = Acl::parse("127.0.0.1/32", "").unwrap();
        assert!(acl.permits(ip("::ffff:127.0.0.1")));
    }

    #[test]
    fn rejects_garbage_instead_of_guessing() {
        assert!(Acl::parse("10.0.0.0/33", "").is_err());
        assert!(Acl::parse("not-an-ip", "").is_err());
        assert!(Acl::parse("10.0.0.0/", "").is_err());
        assert!(Acl::parse("2001:db8::/129", "").is_err());
    }

    /// 解析失败时的兜底必须是「全拒」而不是「全放」——后者等于静默失效
    #[test]
    fn deny_all_rejects_every_source() {
        let acl = Acl::deny_all();
        assert!(!acl.permits(ip("127.0.0.1")));
        assert!(!acl.permits(ip("10.0.0.1")));
        assert!(!acl.permits(ip("2001:db8::1")));
    }
}
