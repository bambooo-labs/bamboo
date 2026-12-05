// SPDX-License-Identifier: Elastic-2.0
//! Per-address rate limits for requests that cost bucket reads or writes
//! before the caller is known: unknown bearer tokens and OAuth client
//! registration. A valid token is never limited.
//!
//! Each address has a small budget that refills over time (a token bucket).
//! IPv6 addresses are grouped by /64, since one client can rotate through
//! the addresses of its own network. Behind a reverse proxy every request
//! comes from the proxy's address, so the limits are shared.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Most addresses tracked; beyond this, full (idle) budgets are forgotten.
const MAX_TRACKED: usize = 50_000;

/// A token bucket per address.
#[derive(Debug)]
pub struct Limiter {
    burst: f64,
    per_sec: f64,
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

/// The key an address is limited under (IPv6 by /64).
pub fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

impl Limiter {
    /// `burst` requests at once, then one more every `every`.
    pub fn new(burst: u32, every: Duration) -> Self {
        Limiter {
            burst: f64::from(burst.max(1)),
            per_sec: 1.0 / every.as_secs_f64().max(1e-6),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn with_level<T>(&self, ip: IpAddr, f: impl FnOnce(&mut f64) -> T) -> T {
        let now = Instant::now();
        let mut map = match self.buckets.lock() {
            Ok(m) => m,
            Err(poisoned) => poisoned.into_inner(),
        };
        if map.len() >= MAX_TRACKED {
            let (burst, rate) = (self.burst, self.per_sec);
            map.retain(|_, (level, at)| {
                *level + now.duration_since(*at).as_secs_f64() * rate < burst
            });
            if map.len() >= MAX_TRACKED {
                map.clear();
            }
        }
        let entry = map.entry(key(ip)).or_insert((self.burst, now));
        let refill = now.duration_since(entry.1).as_secs_f64() * self.per_sec;
        entry.0 = (entry.0 + refill).min(self.burst);
        entry.1 = now;
        f(&mut entry.0)
    }

    /// Is there budget left for `ip` (without spending it)?
    pub fn allows(&self, ip: IpAddr) -> bool {
        self.with_level(ip, |level| *level >= 1.0)
    }

    /// Spend one unit for `ip`; `false` if none was left.
    pub fn take(&self, ip: IpAddr) -> bool {
        self.with_level(ip, |level| {
            if *level >= 1.0 {
                *level -= 1.0;
                true
            } else {
                false
            }
        })
    }

    /// Spend one unit if any is left (for recording a failure).
    pub fn charge(&self, ip: IpAddr) {
        let _ = self.take(ip);
    }
}

/// Request quotas per team (`[[gateway.team_quotas]]`): each team has a
/// budget of `requests_per_minute` that refills evenly over the minute,
/// shared by everyone whose token names the team.
#[derive(Debug)]
pub struct TeamQuotas {
    /// team -> (per minute, level, last refill)
    teams: Mutex<HashMap<String, (f64, f64, Instant)>>,
}

impl TeamQuotas {
    /// `None` when no quota is configured.
    pub fn new(quotas: &[bamboo_core::config::TeamQuota]) -> Option<Self> {
        let now = Instant::now();
        let teams: HashMap<_, _> = quotas
            .iter()
            .filter(|q| q.requests_per_minute > 0)
            .map(|q| {
                let rpm = f64::from(q.requests_per_minute);
                (q.team.clone(), (rpm, rpm, now))
            })
            .collect();
        (!teams.is_empty()).then(|| TeamQuotas {
            teams: Mutex::new(teams),
        })
    }

    /// Spend one request from the quota of every team in `teams` that has
    /// one. Nothing is spent unless every quota has room; on refusal the
    /// first team that is out of budget is returned.
    pub fn take<'a>(&self, teams: impl IntoIterator<Item = &'a String>) -> Result<(), String> {
        let now = Instant::now();
        let mut map = match self.teams.lock() {
            Ok(m) => m,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut hit = Vec::new();
        for t in teams {
            if let Some((rpm, level, at)) = map.get_mut(t) {
                *level = (*level + now.duration_since(*at).as_secs_f64() * *rpm / 60.0).min(*rpm);
                *at = now;
                if *level < 1.0 {
                    return Err(t.clone());
                }
                hit.push(t);
            }
        }
        for t in hit {
            if let Some((_, level, _)) = map.get_mut(t) {
                *level -= 1.0;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_quotas_are_shared_and_all_or_nothing() {
        use bamboo_core::config::TeamQuota;
        assert!(TeamQuotas::new(&[]).is_none());
        let q = TeamQuotas::new(&[
            TeamQuota {
                team: "a".into(),
                requests_per_minute: 2,
            },
            TeamQuota {
                team: "b".into(),
                requests_per_minute: 1,
            },
        ])
        .unwrap();
        let (a, b, c) = ("a".to_string(), "b".to_string(), "c".to_string());
        assert!(q.take([&c]).is_ok(), "no quota for c");
        assert!(q.take([&a, &b]).is_ok());
        assert_eq!(q.take([&a, &b]), Err("b".into()));
        assert!(q.take([&a]).is_ok(), "a was not charged by the refusal");
        assert_eq!(q.take([&a]), Err("a".into()));
    }

    #[test]
    fn budgets_refill_and_are_per_address() {
        let l = Limiter::new(3, Duration::from_millis(50));
        let a: IpAddr = "203.0.113.7".parse().unwrap();
        let b: IpAddr = "203.0.113.8".parse().unwrap();
        assert!(l.take(a) && l.take(a) && l.take(a));
        assert!(!l.take(a) && !l.allows(a));
        assert!(l.allows(b), "another address has its own budget");
        std::thread::sleep(Duration::from_millis(70));
        assert!(l.take(a), "refilled");
    }

    #[test]
    fn ipv6_is_limited_per_network() {
        let l = Limiter::new(1, Duration::from_secs(3600));
        let one: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let same_net: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let other_net: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert!(l.take(one));
        assert!(!l.take(same_net), "same /64");
        assert!(l.take(other_net));
        let mapped: IpAddr = "::ffff:198.51.100.1".parse().unwrap();
        assert_eq!(key(mapped), "198.51.100.1".parse::<IpAddr>().unwrap());
    }
}
