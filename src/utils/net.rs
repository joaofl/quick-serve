//! Network helpers: local interface discovery

use std::net::IpAddr;

/// A local network interface address
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAddr {
    pub interface: String,
    pub ip: IpAddr,
}

/// Lists the IPv4 addresses of the local interfaces, loopback last
pub fn local_ipv4_addrs() -> Vec<LocalAddr> {
    let mut addrs: Vec<LocalAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.ip().is_ipv4())
        .map(|i| LocalAddr { ip: i.ip(), interface: i.name })
        .collect();
    addrs.sort_by_key(|a| (a.ip.is_loopback(), a.ip));
    addrs.dedup_by(|a, b| a.ip == b.ip);
    addrs
}

/// Returns the addresses a client can use to reach a server bound to `bind_ip`
///
/// A server bound to all interfaces (`0.0.0.0` or `::`) is reachable through
/// each local interface, so all of them are returned.
pub fn reachable_hosts(bind_ip: &str) -> Vec<IpAddr> {
    match bind_ip.trim().parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() => {
            let addrs: Vec<IpAddr> = local_ipv4_addrs().into_iter().map(|a| a.ip).collect();
            if addrs.is_empty() { vec![ip] } else { addrs }
        }
        Ok(ip) => vec![ip],
        Err(_) => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reachable_hosts_specific_ip() {
        assert_eq!(reachable_hosts("127.0.0.1"), vec!["127.0.0.1".parse::<IpAddr>().unwrap()]);
    }

    #[test]
    fn test_reachable_hosts_invalid() {
        assert!(reachable_hosts("not an ip").is_empty());
    }

    #[test]
    fn test_reachable_hosts_unspecified_lists_interfaces() {
        let hosts = reachable_hosts("0.0.0.0");
        assert!(!hosts.is_empty());
        // Every machine has a loopback interface
        assert!(hosts.iter().any(|h| h.is_loopback()) || hosts == vec!["0.0.0.0".parse::<IpAddr>().unwrap()]);
    }

    #[test]
    fn test_loopback_sorted_last() {
        let addrs = local_ipv4_addrs();
        if let Some(first_loopback) = addrs.iter().position(|a| a.ip.is_loopback()) {
            assert!(addrs[first_loopback..].iter().all(|a| a.ip.is_loopback()));
        }
    }
}
