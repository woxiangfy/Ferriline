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

/// 规则值类型统一用 [`frl_proto::rule::IpNet`]（仓库唯一的 CIDR 解析/归一化实现）
pub(crate) use frl_proto::rule::IpNet as Net;

/// 一条隧道生效的来源规则
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Acl {
    allow: Vec<Net>,
    deny: Vec<Net>,
    /// 「拒绝一切」：规则解析失败时的兜底，保证配置写错不会退化成放行
    deny_all: bool,
}

/// 来源判定的结论
///
/// 必须保持 `Copy`：它被 [`crate::tunnel::tcp::Gate`] 按值携带，而 `Gate` 也是 `Copy`
/// （`admit()` 里先 `reason()` 再 `match`，两处都按值用）。所以拒绝时只能带 `Net`
/// 这样的值类型，文案留到真正写库时再 `Display`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AclVerdict {
    Allow,
    /// 命中 `deny` 列表里的这一条
    Deny {
        hit: Net,
    },
    /// `allow` 非空且未覆盖该来源
    NotAllowed,
    /// 规则解析失败时的兜底（宁可全拒，也不能退化成全放）
    DenyAll,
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

    /// 该来源是否允许接入（`check` 的布尔简化）
    ///
    /// 生产路径统一走 [`Acl::check`]：拒绝记录需要「命中哪一条」，而它已经判过一次判定，
    /// 不该为了拿文案再扫一遍规则表。这个入口只给用例——R1/R2 时期那批用例钉的正是
    /// 这条语义，保留它们逐字不动，改造才有可比性。
    #[cfg(test)]
    fn permits(&self, peer: IpAddr) -> bool {
        matches!(self.check(peer), AclVerdict::Allow)
    }

    /// 判定来源，并带出「被哪一条规则拦下」
    ///
    /// 拒绝记录要答得出「谁、被哪一条规则拒的」，只返回 `bool` 的话这两个事实都丢了，
    /// 调用方再想拿回来就得重查一遍规则表。
    ///
    /// `::ffff:1.2.3.4` 由 [`Net::contains`] 归成 v4，否则按 v4 写的规则在
    /// 双栈监听下会重新开始漏判（`v4_mapped_v6_peer_matches_v4_rules` 是它的回归点）。
    pub(crate) fn check(&self, peer: IpAddr) -> AclVerdict {
        if self.deny_all {
            return AclVerdict::DenyAll;
        }
        if let Some(hit) = self.deny.iter().find(|net| net.contains(peer)) {
            return AclVerdict::Deny { hit: *hit };
        }
        if self.allow.is_empty() {
            return AclVerdict::Allow;
        }
        if self.allow.iter().any(|net| net.contains(peer)) {
            AclVerdict::Allow
        } else {
            AclVerdict::NotAllowed
        }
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
        assert_eq!(acl.check(ip("10.0.0.1")), AclVerdict::DenyAll);
    }

    /// 拒绝记录要写「命中哪一条规则」，所以 `check` 必须带出具体那一项
    #[test]
    fn check_reports_the_rule_that_denied() {
        let acl = Acl::parse("10.0.0.0/8", "10.9.0.0/16").unwrap();
        match acl.check(ip("10.9.1.2")) {
            AclVerdict::Deny { hit } => assert_eq!(hit.to_string(), "10.9.0.0/16"),
            other => panic!("deny 未命中: {other:?}"),
        }
        assert_eq!(acl.check(ip("10.1.2.3")), AclVerdict::Allow);
        assert_eq!(acl.check(ip("203.0.113.9")), AclVerdict::NotAllowed);

        // 双栈监听：v4-mapped 地址归一化后仍要命中 v4 规则，且文案是 v4 形式
        match acl.check(ip("::ffff:10.9.1.2")) {
            AclVerdict::Deny { hit } => assert_eq!(hit.to_string(), "10.9.0.0/16"),
            other => panic!("v4-mapped 未命中 v4 规则: {other:?}"),
        }
        // 没有规则时一律放行（UDP 侧同样依赖这个语义）
        assert_eq!(
            Acl::parse("", "").unwrap().check(ip("203.0.113.9")),
            AclVerdict::Allow
        );
    }
}
