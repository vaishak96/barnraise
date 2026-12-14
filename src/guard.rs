//! Per-address abuse limits for an internet-facing pool: a request rate limit, and a lockout
//! after repeated failed authentications (wrong API key, bad invite, failed TLS handshake).

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Requests per second per address; 0 turns the rate limit off.
    pub rate_per_sec: u32,
    /// Failed authentications within `fail_window` that trigger a lockout.
    pub max_fails: usize,
    pub fail_window: Duration,
    pub lockout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            rate_per_sec: 100,
            max_fails: 10,
            fail_window: Duration::from_secs(60),
            lockout: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Locked,
    RateLimited,
}

struct IpState {
    win_start: Instant,
    reqs: u32,
    fails: VecDeque<Instant>,
    locked_until: Option<Instant>,
}

pub struct Guard {
    limits: Limits,
    ips: Mutex<HashMap<IpAddr, IpState>>,
}

impl Guard {
    pub fn new(limits: Limits) -> Guard {
        Guard {
            limits,
            ips: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, ip: IpAddr) -> Verdict {
        self.check_at(ip, Instant::now())
    }

    /// Seconds until `ip` is served again after a refusal: what is left of the lockout, or of
    /// the one-second rate window; at least 1.
    pub fn retry_after(&self, ip: IpAddr) -> u64 {
        self.retry_after_at(ip, Instant::now())
    }

    pub fn fail(&self, ip: IpAddr) {
        self.fail_at(ip, Instant::now());
    }

    pub fn is_locked(&self, ip: IpAddr) -> bool {
        self.is_locked_at(ip, Instant::now())
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, IpState>> {
        self.ips.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn entry(map: &mut HashMap<IpAddr, IpState>, ip: IpAddr, now: Instant) -> &mut IpState {
        if map.len() > 50_000 {
            map.retain(|_, s| {
                s.locked_until.is_some_and(|t| t > now)
                    || s.fails
                        .back()
                        .is_some_and(|f| now.duration_since(*f) < Duration::from_secs(600))
            });
        }
        map.entry(ip).or_insert_with(|| IpState {
            win_start: now,
            reqs: 0,
            fails: VecDeque::new(),
            locked_until: None,
        })
    }

    pub fn is_locked_at(&self, ip: IpAddr, now: Instant) -> bool {
        self.map()
            .get(&ip)
            .and_then(|s| s.locked_until)
            .is_some_and(|t| t > now)
    }

    pub fn retry_after_at(&self, ip: IpAddr, now: Instant) -> u64 {
        let left = self.map().get(&ip).map_or(Duration::ZERO, |s| {
            match s.locked_until.filter(|t| *t > now) {
                Some(t) => t - now,
                None => (s.win_start + Duration::from_secs(1)).saturating_duration_since(now),
            }
        });
        left.as_secs_f64().ceil().max(1.0) as u64
    }

    pub fn check_at(&self, ip: IpAddr, now: Instant) -> Verdict {
        let mut m = self.map();
        let s = Self::entry(&mut m, ip, now);
        if s.locked_until.is_some_and(|t| t > now) {
            return Verdict::Locked;
        }
        if now.duration_since(s.win_start) >= Duration::from_secs(1) {
            (s.win_start, s.reqs) = (now, 0);
        }
        s.reqs = s.reqs.saturating_add(1);
        if self.limits.rate_per_sec > 0 && s.reqs > self.limits.rate_per_sec {
            Verdict::RateLimited
        } else {
            Verdict::Ok
        }
    }

    pub fn fail_at(&self, ip: IpAddr, now: Instant) {
        let mut m = self.map();
        let s = Self::entry(&mut m, ip, now);
        s.fails.push_back(now);
        while s
            .fails
            .front()
            .is_some_and(|f| now.duration_since(*f) > self.limits.fail_window)
        {
            s.fails.pop_front();
        }
        if s.fails.len() >= self.limits.max_fails {
            s.locked_until = Some(now + self.limits.lockout);
            s.fails.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip() -> IpAddr {
        "203.0.113.7".parse().unwrap()
    }

    #[test]
    fn lockout_after_repeated_failures_then_expires() {
        let g = Guard::new(Limits {
            max_fails: 3,
            lockout: Duration::from_secs(60),
            ..Default::default()
        });
        let t0 = Instant::now();
        for _ in 0..2 {
            g.fail_at(ip(), t0);
        }
        assert_eq!(g.check_at(ip(), t0), Verdict::Ok);
        g.fail_at(ip(), t0);
        assert_eq!(g.check_at(ip(), t0), Verdict::Locked);
        assert!(g.is_locked_at(ip(), t0));
        assert!(
            !g.is_locked_at("203.0.113.8".parse().unwrap(), t0),
            "other addresses are unaffected"
        );
        assert_eq!(g.check_at(ip(), t0 + Duration::from_secs(61)), Verdict::Ok);
    }

    #[test]
    fn retry_after_is_the_rest_of_the_lockout_or_of_the_window() {
        let g = Guard::new(Limits {
            max_fails: 1,
            rate_per_sec: 1,
            lockout: Duration::from_secs(300),
            ..Default::default()
        });
        let t0 = Instant::now();
        let other: IpAddr = "203.0.113.9".parse().unwrap();
        assert_eq!(g.check_at(other, t0), Verdict::Ok);
        assert_eq!(g.check_at(other, t0), Verdict::RateLimited);
        assert_eq!(g.retry_after_at(other, t0 + Duration::from_millis(400)), 1);
        g.fail_at(ip(), t0);
        assert_eq!(g.retry_after_at(ip(), t0 + Duration::from_secs(100)), 200);
        assert_eq!(g.retry_after_at(ip(), t0 + Duration::from_secs(400)), 1);
    }

    #[test]
    fn old_failures_age_out_of_the_window() {
        let g = Guard::new(Limits {
            max_fails: 3,
            fail_window: Duration::from_secs(10),
            ..Default::default()
        });
        let t0 = Instant::now();
        g.fail_at(ip(), t0);
        g.fail_at(ip(), t0);
        g.fail_at(ip(), t0 + Duration::from_secs(20));
        assert!(!g.is_locked_at(ip(), t0 + Duration::from_secs(20)));
    }

    #[test]
    fn rate_limit_counts_per_second() {
        let g = Guard::new(Limits {
            rate_per_sec: 3,
            ..Default::default()
        });
        let t0 = Instant::now();
        let v: Vec<_> = (0..5).map(|_| g.check_at(ip(), t0)).collect();
        assert_eq!(
            v,
            [
                Verdict::Ok,
                Verdict::Ok,
                Verdict::Ok,
                Verdict::RateLimited,
                Verdict::RateLimited
            ]
        );
        assert_eq!(
            g.check_at(ip(), t0 + Duration::from_millis(1100)),
            Verdict::Ok
        );
        let off = Guard::new(Limits {
            rate_per_sec: 0,
            ..Default::default()
        });
        assert!((0..1000).all(|_| off.check_at(ip(), t0) == Verdict::Ok));
    }
}
