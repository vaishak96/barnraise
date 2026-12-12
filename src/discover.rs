//! LAN discovery over mDNS (optional `mdns` feature). Announcements carry no secrets.

pub const AGENT_TYPE: &str = "_barnraise._tcp.local.";
pub const POOL_TYPE: &str = "_barnraise-pool._tcp.local.";

#[derive(Debug, Clone, serde::Serialize)]
pub struct Seen {
    pub name: String,
    pub host: String,
    pub port: u16,
}

pub fn available() -> bool {
    cfg!(feature = "mdns")
}

/// Keeps an announcement alive; dropping it withdraws the service.
pub struct Announcement {
    #[cfg(feature = "mdns")]
    daemon: mdns_sd::ServiceDaemon,
    #[cfg(feature = "mdns")]
    fullname: String,
}

impl Drop for Announcement {
    fn drop(&mut self) {
        #[cfg(feature = "mdns")]
        {
            let _ = self.daemon.unregister(&self.fullname);
            let _ = self.daemon.shutdown();
        }
    }
}

#[cfg(feature = "mdns")]
fn stype(kind: &str) -> &'static str {
    if kind == "agent" {
        AGENT_TYPE
    } else {
        POOL_TYPE
    }
}

/// Announce a service on the LAN. `None` without the feature or on a loopback host.
#[cfg(feature = "mdns")]
pub fn announce(
    kind: &str,
    name: &str,
    host: &str,
    port: u16,
    props: &[(&str, &str)],
) -> Option<Announcement> {
    use mdns_sd::{ServiceDaemon, ServiceInfo};
    if host.starts_with("127.") {
        return None;
    }
    let daemon = ServiceDaemon::new().ok()?;
    let props: Vec<(String, String)> = props
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let info = ServiceInfo::new(
        stype(kind),
        name,
        &format!("{name}.local."),
        host,
        port,
        &props[..],
    )
    .ok()?;
    let fullname = info.get_fullname().to_string();
    daemon.register(info).ok()?;
    Some(Announcement { daemon, fullname })
}

#[cfg(not(feature = "mdns"))]
pub fn announce(_: &str, _: &str, _: &str, _: u16, _: &[(&str, &str)]) -> Option<Announcement> {
    None
}

/// List services of this kind visible on the LAN right now (blocks for `seconds`).
#[cfg(feature = "mdns")]
pub fn browse(kind: &str, seconds: f64) -> Vec<Seen> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    use std::time::{Duration, Instant};
    let Ok(daemon) = ServiceDaemon::new() else {
        return vec![];
    };
    let Ok(rx) = daemon.browse(stype(kind)) else {
        return vec![];
    };
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    let mut found: Vec<Seen> = vec![];
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(i)) => {
                let Some(ip) = i.get_addresses_v4().into_iter().next() else {
                    continue;
                };
                let name = i.get_fullname().split('.').next().unwrap_or("").to_string();
                found.retain(|s| s.name != name);
                found.push(Seen {
                    name,
                    host: ip.to_string(),
                    port: i.get_port(),
                });
            }
            Ok(ServiceEvent::ServiceRemoved(_, full)) => {
                let name = full.split('.').next().unwrap_or("").to_string();
                found.retain(|s| s.name != name);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.shutdown();
    found
}

#[cfg(not(feature = "mdns"))]
pub fn browse(_: &str, _: f64) -> Vec<Seen> {
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_never_announced() {
        assert!(announce("agent", "x", "127.0.0.1", 8742, &[]).is_none());
    }
}
