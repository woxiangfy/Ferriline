//! fail2ban 与探测限流。
//!
//! 按 IP 维护两个滑动窗口（鉴权失败、未完成鉴权的建连），与 [`super::Security`] 的
//! 策略取值解耦：策略是「值」，这里是「计数与状态」。执行点在 `bridge` 的接入路径。

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::Settings;

/// fail2ban 与探测限流
#[derive(Debug)]
pub struct AbuseGuard {
    inner: Mutex<HashMap<IpAddr, Window>>,
    /// 是否存在尚未过期的封禁：为 `false` 时 `is_blocked` 直接返回，不取全局锁。
    /// 没有封禁的常态下（绝大多数准入）这就是整个判定成本。
    has_active_block: AtomicBool,
}

#[derive(Debug, Default)]
struct Window {
    /// 鉴权失败的时间点
    fails: VecDeque<Instant>,
    /// 探测请求（未完成鉴权的建连）时间点
    probes: VecDeque<Instant>,
    /// 封禁截止时间
    blocked_until: Option<Instant>,
}

impl AbuseGuard {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            has_active_block: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Window>> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// 是否处于封禁期
    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        if !self.has_active_block.load(Ordering::Acquire) {
            return false;
        }
        let mut map = self.lock();
        let Some(window) = map.get_mut(&ip) else {
            return false;
        };
        let now = Instant::now();
        match window.blocked_until {
            Some(until) if until > now => true,
            Some(_) => {
                window.blocked_until = None;
                false
            }
            None => false,
        }
    }

    /// 记一次鉴权失败；返回「本次是否刚刚触发封禁」
    pub fn record_failure(&self, ip: IpAddr, settings: &Settings) -> bool {
        if settings.fail_threshold == 0 {
            return false;
        }
        let now = Instant::now();
        let window_span = Duration::from_secs(settings.fail_window_secs as u64);
        let mut map = self.lock();
        let window = map.entry(ip).or_default();
        while window
            .fails
            .front()
            .is_some_and(|at| now.duration_since(*at) > window_span)
        {
            window.fails.pop_front();
        }
        window.fails.push_back(now);
        if window.fails.len() >= settings.fail_threshold as usize {
            window.fails.clear();
            window.blocked_until = Some(now + Duration::from_secs(settings.block_secs as u64));
            self.has_active_block.store(true, Ordering::Release);
            return true;
        }
        false
    }

    /// 探测限流：返回 false 表示本次建连应被拒绝
    pub fn allow_probe(&self, ip: IpAddr, settings: &Settings) -> bool {
        if settings.probe_rate_per_min == 0 {
            return true;
        }
        let now = Instant::now();
        let span = Duration::from_secs(60);
        let mut map = self.lock();
        let window = map.entry(ip).or_default();
        while window
            .probes
            .front()
            .is_some_and(|at| now.duration_since(*at) > span)
        {
            window.probes.pop_front();
        }
        if window.probes.len() >= settings.probe_rate_per_min as usize {
            return false;
        }
        window.probes.push_back(now);
        true
    }

    /// 清掉过期状态，避免长期运行时 HashMap 无限增长
    pub fn prune(&self, settings: &Settings) {
        let now = Instant::now();
        let span = Duration::from_secs(settings.fail_window_secs.max(60) as u64);
        let mut map = self.lock();
        map.retain(|_, window| {
            let blocked = window.blocked_until.is_some_and(|until| until > now);
            let recent_fails = window
                .fails
                .iter()
                .any(|at| now.duration_since(*at) <= span);
            let recent_probes = window
                .probes
                .iter()
                .any(|at| now.duration_since(*at) <= Duration::from_secs(60));
            blocked || recent_fails || recent_probes
        });
        let any_blocked = map
            .values()
            .any(|window| window.blocked_until.is_some_and(|until| until > now));
        self.has_active_block.store(any_blocked, Ordering::Release);
    }

    /// 已封禁 IP 数
    pub fn blocked_count(&self) -> usize {
        let now = Instant::now();
        let map = self.lock();
        map.values()
            .filter(|window| window.blocked_until.is_some_and(|until| until > now))
            .count()
    }

    /// 清空全部状态（策略热更新后调用）
    pub fn clear(&self) {
        self.lock().clear();
        self.has_active_block.store(false, Ordering::Release);
    }
}

impl Default for AbuseGuard {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::Preset;

    #[test]
    fn fail2ban_blocks_after_threshold() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.fail_threshold = 3;
        settings.block_secs = 600;
        let ip: IpAddr = "203.0.113.9".parse().unwrap();
        assert!(!guard.record_failure(ip, &settings));
        assert!(!guard.record_failure(ip, &settings));
        assert!(guard.record_failure(ip, &settings), "第 3 次应触发封禁");
        assert!(guard.is_blocked(ip));
        assert_eq!(guard.blocked_count(), 1);
        // 其它 IP 不受影响
        let other: IpAddr = "203.0.113.10".parse().unwrap();
        assert!(!guard.is_blocked(other));
    }

    #[test]
    fn fail2ban_can_be_disabled() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.fail_threshold = 0;
        let ip: IpAddr = "203.0.113.11".parse().unwrap();
        for _ in 0..10 {
            assert!(!guard.record_failure(ip, &settings));
        }
        assert!(!guard.is_blocked(ip));
    }

    /// 封禁状态与快路径标志必须同源：clear / prune 之后无封禁，is_blocked 直接放行
    #[test]
    fn block_fast_path_resets_on_clear_and_prune() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.fail_threshold = 1;
        settings.block_secs = 600;
        let ip: IpAddr = "203.0.113.12".parse().unwrap();
        // 无封禁时直接走快路径
        assert!(!guard.is_blocked(ip));
        assert!(guard.record_failure(ip, &settings));
        assert!(guard.is_blocked(ip));
        guard.clear();
        assert!(!guard.is_blocked(ip));
        assert_eq!(guard.blocked_count(), 0);

        // 过期封禁在 prune 时被清掉，快路径标志随之复位
        let mut zero = settings;
        zero.block_secs = 0;
        assert!(guard.record_failure(ip, &zero));
        assert!(!guard.is_blocked(ip), "0 秒封禁应立即过期");
        guard.prune(&zero);
        assert!(!guard.is_blocked(ip));
    }

    #[test]
    fn probe_limit_is_per_ip() {
        let guard = AbuseGuard::new();
        let mut settings = Preset::Balanced.baseline();
        settings.probe_rate_per_min = 2;
        let ip: IpAddr = "198.51.100.1".parse().unwrap();
        assert!(guard.allow_probe(ip, &settings));
        assert!(guard.allow_probe(ip, &settings));
        assert!(!guard.allow_probe(ip, &settings));
        let other: IpAddr = "198.51.100.2".parse().unwrap();
        assert!(guard.allow_probe(other, &settings));
    }
}
