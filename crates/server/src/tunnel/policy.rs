//! 隧道来源策略：来源 CIDR、来源国家、每方向限速与 PROXY protocol 注入模式。
//!
//! 与 [`crate::client_policy`]（客户端准入策略）不是一回事：那份管「哪个客户端能接入、
//! 能用什么承载与隧道类型」，这份管「一条隧道放不放行某个来源地址、限多少速率」。
//!
//! 刻意做成「可原地更新」而不是随监听重建：改一条 CIDR 就断掉在途连接没有任何
//! 道理，而重建监听还要冒一次 bind 失败的风险。

use std::net::IpAddr;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// 隧道级运行期策略：来源过滤与限速
pub(crate) struct SourcePolicy {
    acl: StdMutex<Option<crate::acl::Acl>>,
    raw: StdMutex<(String, String)>,
    countries: StdMutex<crate::geo::CountryRule>,
    raw_countries: StdMutex<(String, String)>,
    /// 每方向限速（字节/秒），0 = 不限
    rate_bps: AtomicU64,
    /// PROXY protocol 注入模式（`ProxyMode` 的 u8 值）
    proxy: AtomicU8,
}

impl SourcePolicy {
    pub(crate) fn new(
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> Self {
        Self {
            acl: StdMutex::new(Some(parse_acl_or_deny(allow, deny))),
            raw: StdMutex::new((allow.to_string(), deny.to_string())),
            countries: StdMutex::new(parse_countries_or_deny(allow_countries, deny_countries)),
            raw_countries: StdMutex::new((allow_countries.to_string(), deny_countries.to_string())),
            rate_bps: AtomicU64::new(rate_bps_of(rate_kbps).unwrap_or(0)),
            proxy: AtomicU8::new(parse_proxy_mode(proxy_proto).as_u8()),
        }
    }

    /// 规则为空时返回 `true`，调用方不必先查 is_open
    ///
    /// 这里**不克隆规则**：UDP 每个包都会走一遍（见 `udp::run`），克隆两个 `Vec`
    /// 等于给高 pps 场景加一份无谓的分配。锁只覆盖纯内存判定，写侧（配置变更）极少。
    ///
    /// `pub(crate)` 是为了让 UDP 数据面也能复用同一份判定：UDP 没有 accept 环节，
    /// 只能在建会话（收第一个包）时按来源判断。
    pub(crate) fn permits(&self, ip: IpAddr) -> bool {
        let guard = self.acl.lock().unwrap_or_else(|err| err.into_inner());
        match guard.as_ref() {
            Some(acl) => acl.permits(ip),
            None => true,
        }
    }

    /// 国家黑白名单；两列都空时直接放行，不查 Geo 库
    ///
    /// 这里**不克隆规则**：UDP 每个包都会走一遍，克隆两个 `Vec` 等于给高 pps 场景
    /// 加一份无谓的分配。锁只覆盖纯内存判定，写侧（配置变更）极少，不会成为热点。
    pub(crate) fn permits_country(&self, ip: IpAddr, geo: &crate::geo::GeoStore) -> bool {
        self.countries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .permits(ip, geo)
    }

    pub(crate) fn rate_bps(&self) -> Option<u64> {
        match self.rate_bps.load(Ordering::Relaxed) {
            0 => None,
            value => Some(value),
        }
    }

    /// 当前 PROXY protocol 注入模式（数据面每次建流读一次，纯原子读）
    pub(crate) fn proxy_mode(&self) -> frl_proto::stream::ProxyMode {
        frl_proto::stream::ProxyMode::from_u8(self.proxy.load(Ordering::Relaxed))
            .unwrap_or_default()
    }

    /// 热更新；返回策略是否真的变了（来源规则 / 国家名单 / 限速 / PROXY 模式）
    ///
    /// 调用方用这个返回值决定要不要落配置快照：只改国家名单或限速同样是配置变更，
    /// 不回快照的话「回滚到上一版」会悄悄丢掉这些字段。
    pub(crate) fn apply(
        &self,
        allow: &str,
        deny: &str,
        allow_countries: &str,
        deny_countries: &str,
        rate_kbps: i64,
        proxy_proto: &str,
    ) -> bool {
        let new_rate = rate_bps_of(rate_kbps).unwrap_or(0);
        let rate_changed = self.rate_bps.swap(new_rate, Ordering::Relaxed) != new_rate;
        // 模式变了必须触发广播：客户端要拿到新的 TunnelDef 才会通过注入前的核对
        let new_proxy = parse_proxy_mode(proxy_proto).as_u8();
        let proxy_changed = self.proxy.swap(new_proxy, Ordering::Relaxed) != new_proxy;

        let acl_changed = {
            let mut raw = self.raw.lock().unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow && raw.1 == deny {
                false
            } else {
                *self.acl.lock().unwrap_or_else(|err| err.into_inner()) =
                    Some(parse_acl_or_deny(allow, deny));
                *raw = (allow.to_string(), deny.to_string());
                true
            }
        };

        let geo_changed = {
            let mut raw = self
                .raw_countries
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if raw.0 == allow_countries && raw.1 == deny_countries {
                false
            } else {
                *self.countries.lock().unwrap_or_else(|err| err.into_inner()) =
                    parse_countries_or_deny(allow_countries, deny_countries);
                *raw = (allow_countries.to_string(), deny_countries.to_string());
                true
            }
        };

        rate_changed || acl_changed || geo_changed || proxy_changed
    }
}

/// 解析来源规则；解析失败一律退化成「全部拒绝」并打错误日志
///
/// 写库前已校验过（`store::add_tunnel_full` / `set_tunnel_net_policy`），这里仍是
/// 必要的第二道：手工改库、降级回旧版本留下的数据都可能带非法规则，而「静默放行」
/// 恰恰是安全策略最不能接受的失效方式。
fn parse_acl_or_deny(allow: &str, deny: &str) -> crate::acl::Acl {
    match crate::acl::Acl::parse(allow, deny) {
        Ok(acl) => acl,
        Err(err) => {
            tracing::error!(allow, deny, %err, "来源规则无法解析，已按「拒绝所有来源」处理");
            crate::acl::Acl::deny_all()
        }
    }
}

/// 国家规则的兜底与 CIDR 一致：解析失败按「拒绝一切」处理
fn parse_countries_or_deny(allow: &str, deny: &str) -> crate::geo::CountryRule {
    match crate::geo::CountryRule::parse(allow, deny) {
        Ok(rule) => rule,
        Err(err) => {
            tracing::error!(
                allow_countries = allow,
                deny_countries = deny,
                %err,
                "来源国家规则无法解析，已按「拒绝所有来源」处理"
            );
            crate::geo::CountryRule::deny_all()
        }
    }
}

fn rate_bps_of(rate_kbps: i64) -> Option<u64> {
    frl_transport::kbps_to_bps(rate_kbps)
}

/// 解析 PROXY 模式；非法值退化为 `none`（写库前已校验，这里防手工改库）
fn parse_proxy_mode(value: &str) -> frl_proto::stream::ProxyMode {
    match frl_proto::stream::ProxyMode::parse(value) {
        Some(mode) => mode,
        None => {
            tracing::error!(proxy_proto = value, "PROXY 模式非法，已按「不注入」处理");
            frl_proto::stream::ProxyMode::None
        }
    }
}
