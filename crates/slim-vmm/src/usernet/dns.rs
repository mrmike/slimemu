//! Host DNS upstream discovery (`/etc/resolv.conf`) and concurrent UDP DNS forwarder.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tracing::debug;

const RESOLV_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const DNS_UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
const FALLBACK_UPSTREAMS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
    IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
];

struct CachedServers {
    servers: Vec<IpAddr>,
    fetched_at: Instant,
}

/// Discovers upstream DNS resolvers from host `/etc/resolv.conf` and forwards guest DNS queries.
pub struct DnsResolver {
    cache: RwLock<CachedServers>,
}

impl Default for DnsResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl DnsResolver {
    pub fn new() -> Self {
        let initial = read_host_nameservers();
        Self {
            cache: RwLock::new(CachedServers {
                servers: initial,
                fetched_at: Instant::now(),
            }),
        }
    }

    /// Return current upstream DNS IP list, refreshing from `/etc/resolv.conf` every 30 seconds.
    pub fn upstreams(&self) -> Vec<IpAddr> {
        {
            let guard = self.cache.read().expect("dns cache lock poisoned");
            if guard.fetched_at.elapsed() < RESOLV_REFRESH_INTERVAL {
                return guard.servers.clone();
            }
        }
        let fresh = read_host_nameservers();
        let mut guard = self.cache.write().expect("dns cache lock poisoned");
        guard.servers = fresh.clone();
        guard.fetched_at = Instant::now();
        fresh
    }

    /// Preferred upstream resolver (prefers IPv4 when available for TCP port-53 forwarding).
    pub fn primary_upstream(&self) -> IpAddr {
        let list = self.upstreams();
        list.iter()
            .copied()
            .find(|ip| ip.is_ipv4())
            .or_else(|| list.first().copied())
            .unwrap_or(FALLBACK_UPSTREAMS[0])
    }

    /// Forward a raw DNS UDP query packet to upstream host resolvers and return the reply bytes.
    pub async fn forward_udp_query(&self, query: &[u8]) -> Option<Vec<u8>> {
        if query.len() < 12 || query.len() > 4096 {
            return None;
        }
        let upstreams = self.upstreams();
        for server in upstreams {
            let bind_addr: SocketAddr = match server {
                IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            };
            let target = SocketAddr::new(server, 53);
            let sock = match UdpSocket::bind(bind_addr).await {
                Ok(s) => s,
                Err(err) => {
                    debug!(%target, error = %err, "failed to bind upstream DNS socket");
                    continue;
                }
            };
            if sock.send_to(query, target).await.is_err() {
                continue;
            }
            let mut resp = vec![0u8; 4096];
            if let Ok(Ok((n, _peer))) =
                tokio::time::timeout(DNS_UPSTREAM_TIMEOUT, sock.recv_from(&mut resp)).await
            {
                resp.truncate(n);
                return Some(resp);
            }
        }
        None
    }
}

/// Parse `nameserver <ip>` lines from `/etc/resolv.conf` contents, deduplicated with IPv4/IPv6.
pub fn parse_resolv_conf(contents: &str) -> Vec<IpAddr> {
    let mut servers = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.split(['#', ';']).next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword != "nameserver" {
            continue;
        }
        let Some(addr_str) = parts.next() else {
            continue;
        };
        // Strip IPv6 zone index (e.g. `fe80::1%en0`) if present.
        let clean = addr_str.split('%').next().unwrap_or(addr_str);
        if let Ok(ip) = clean.parse::<IpAddr>() {
            if !ip.is_unspecified() && !servers.contains(&ip) {
                servers.push(ip);
            }
        }
    }
    if servers.is_empty() {
        servers.extend_from_slice(&FALLBACK_UPSTREAMS);
    }
    servers
}

fn read_host_nameservers() -> Vec<IpAddr> {
    match std::fs::read_to_string("/etc/resolv.conf") {
        Ok(contents) => parse_resolv_conf(&contents),
        Err(_) => FALLBACK_UPSTREAMS.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_resolv_conf_extracts_valid_upstreams_and_falls_back() {
        let parsed = parse_resolv_conf(
            r#"
# macOS / Linux resolver
nameserver 0.0.0.0
nameserver 192.168.1.1
nameserver 2001:4860:4860::8888 # google v6
nameserver fe80::1%en0
nameserver 192.168.1.1
domain local
"#,
        );
        assert_eq!(
            parsed,
            vec![
                "192.168.1.1".parse::<IpAddr>().unwrap(),
                "2001:4860:4860::8888".parse::<IpAddr>().unwrap(),
                "fe80::1".parse::<IpAddr>().unwrap(),
            ]
        );

        let fallback = parse_resolv_conf("# empty resolv.conf\n");
        assert_eq!(fallback, FALLBACK_UPSTREAMS);
    }
}
