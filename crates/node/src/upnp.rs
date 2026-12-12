//! Opt-in UPnP IGD port mapping for the P2P listener (`--upnp`).
//!
//! A node behind a home router cannot accept inbound peers until the router
//! forwards the P2P TCP port. With `--upnp` this module asks the router's UPnP
//! Internet Gateway Device to forward exactly that one port, renews the lease
//! while the node runs and removes the mapping on shutdown. The RPC, read-only
//! RPC, explorer and Stratum listeners are never mapped.
//!
//! UPnP is optional and best effort: every failure is logged in one line and the
//! node keeps running without it.

use anyhow::Result;
use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{AddPortError, PortMappingProtocol, RemovePortError, SearchOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;
use tokio::sync::watch;

/// Lease requested from the gateway. It is renewed every [`RENEW_INTERVAL`], so
/// the mapping stays up while the node runs and lapses within an hour after it
/// stops, even when the delete request cannot be delivered.
pub const MAPPING_LEASE_SECS: u32 = 3600;

/// Renewal interval: half the lease, so a single missed renewal is not fatal.
pub const RENEW_INTERVAL: Duration = Duration::from_secs(1800);

/// Description shown in the router's port forwarding list. Short and stable, so
/// the operator recognises the entry.
pub const MAPPING_DESCRIPTION: &str = "Pearlite P2P";

/// Cap on gateway discovery, so a network without UPnP delays nothing for long.
pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Cap on the best-effort delete at shutdown: exiting must not wait on a gateway.
const DELETE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long [`MappingTask::stop`] waits for the task to drop the mapping.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// Probed to learn which local address routes to the internet. A UDP connect
/// sends no packets; it only selects the outgoing interface.
const ROUTE_PROBE: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);

/// What the P2P bind address means for UPnP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    /// The listener is on this LAN address.
    Map(Ipv4Addr),
    /// The listener accepts any IPv4 address, so the LAN address must be probed.
    Probe,
    /// Loopback listener: no router can forward to it.
    Loopback,
    /// Port 0: the operating system assigns the port, so there is nothing stable
    /// to forward.
    EphemeralPort,
    /// Not a usable IPv4 listener address.
    NotIpv4,
}

/// Handle to the background mapping task.
pub struct MappingTask {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl MappingTask {
    /// Start maintaining a mapping for `bind`'s port in the background.
    ///
    /// Must be called inside a Tokio runtime. Call [`MappingTask::stop`] when
    /// the node shuts down, so the mapping is removed instead of expiring.
    pub fn start(bind: SocketAddr) -> Self {
        let (shutdown, rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            // UPnP is optional: a failure may only warn, never end the node.
            if let Err(err) = maintain_mapping(bind, rx).await {
                eprintln!("UPnP: {err}");
            }
        });
        Self { shutdown, task }
    }

    /// Ask the task to delete the mapping and wait briefly for it.
    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(STOP_GRACE, self.task).await;
    }
}

/// Parse a `--p2p` value (`ip:port`, or a host name with a port) into the address
/// the listener binds. `None` when it is not a usable address, in which case the
/// listener itself reports the error.
pub fn parse_bind_addr(value: &str) -> Option<SocketAddr> {
    if let Ok(addr) = value.parse::<SocketAddr>() {
        return Some(addr);
    }
    value.to_socket_addrs().ok()?.next()
}

/// Map `bind`'s port through the router until `shutdown` is set.
///
/// Errors are returned for the caller to log; the node keeps running either way.
pub async fn maintain_mapping(bind: SocketAddr, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let local_ip = match decide(bind) {
        Target::Loopback => {
            println!("UPnP: P2P listener is loopback-only, skipping");
            return Ok(());
        }
        Target::EphemeralPort => {
            println!("UPnP: P2P listener has no fixed port, skipping");
            return Ok(());
        }
        Target::NotIpv4 => {
            println!("UPnP: P2P listener is not on an IPv4 LAN address, skipping");
            return Ok(());
        }
        Target::Map(ip) => ip,
        Target::Probe => match probe_lan_ip().await {
            Some(ip) => ip,
            None => {
                println!("UPnP: cannot determine this host's LAN address, skipping");
                return Ok(());
            }
        },
    };
    if *shutdown.borrow() {
        return Ok(());
    }

    let gateway = match discover_gateway().await {
        Ok(gateway) => gateway,
        Err(why) => {
            println!("UPnP: no gateway found ({why}), continuing without UPnP");
            return Ok(());
        }
    };
    let local_addr = mapping_addr(local_ip, bind.port());
    if let Err(err) = add_mapping(&gateway, local_addr).await {
        eprintln!("UPnP: could not map the P2P port ({err}), continuing without UPnP");
        return Ok(());
    }
    println!(
        "UPnP: mapped P2P TCP port {} -> {} (lease {MAPPING_LEASE_SECS} s)",
        local_addr.port(),
        local_addr.port()
    );

    loop {
        tokio::select! {
            // Renew well before the lease runs out; the same mapping is replaced.
            _ = tokio::time::sleep(RENEW_INTERVAL) => {
                if let Err(err) = add_mapping(&gateway, local_addr).await {
                    eprintln!("UPnP: mapping renew failed ({err}), retrying later");
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    // Best effort: a gateway that stopped answering must not hold up exit.
    let _ = tokio::time::timeout(DELETE_TIMEOUT, remove_mapping(&gateway, local_addr)).await;
    Ok(())
}

/// Decide what a listener address means for UPnP, without doing any I/O.
fn decide(bind: SocketAddr) -> Target {
    let ip = bind.ip();
    if ip.is_loopback() {
        return Target::Loopback;
    }
    if bind.port() == 0 {
        return Target::EphemeralPort;
    }
    match ip {
        IpAddr::V4(v4) if v4.is_unspecified() => Target::Probe,
        IpAddr::V4(v4) if usable_lan_ipv4(v4) => Target::Map(v4),
        _ => Target::NotIpv4,
    }
}

/// A LAN address an IGD mapping can point at.
fn usable_lan_ipv4(ip: Ipv4Addr) -> bool {
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast())
}

/// The single mapping this module creates: the P2P port forwarded to the same
/// port on this host's LAN address.
fn mapping_addr(local_ip: Ipv4Addr, port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(local_ip), port)
}

/// Ask the kernel which local address routes to the internet. Connecting a UDP
/// socket sends no packets; it only selects the outgoing interface.
async fn probe_lan_ip() -> Option<Ipv4Addr> {
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .ok()?;
    socket.connect((ROUTE_PROBE, 80)).await.ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if usable_lan_ipv4(ip) => Some(ip),
        _ => None,
    }
}

/// Find the router's IGD, giving up after [`DISCOVERY_TIMEOUT`].
async fn discover_gateway() -> std::result::Result<Gateway<Tokio>, String> {
    let search = search_gateway(SearchOptions::default());
    match tokio::time::timeout(DISCOVERY_TIMEOUT, search).await {
        Ok(Ok(gateway)) => Ok(gateway),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("discovery timed out".to_string()),
    }
}

/// Add (or renew) the single TCP mapping for the P2P port.
async fn add_mapping(
    gateway: &Gateway<Tokio>,
    local_addr: SocketAddr,
) -> std::result::Result<(), AddPortError> {
    gateway
        .add_port(
            PortMappingProtocol::TCP,
            local_addr.port(),
            local_addr,
            MAPPING_LEASE_SECS,
            MAPPING_DESCRIPTION,
        )
        .await
}

/// Delete the single TCP mapping for the P2P port.
async fn remove_mapping(
    gateway: &Gateway<Tokio>,
    local_addr: SocketAddr,
) -> std::result::Result<(), RemovePortError> {
    gateway
        .remove_port(PortMappingProtocol::TCP, local_addr.port())
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn bind(ip: &str, port: u16) -> SocketAddr {
        SocketAddr::new(ip.parse().expect("test address"), port)
    }

    #[test]
    fn flag_defaults_to_off() {
        let cli = crate::Cli::try_parse_from(["node", "run"]).expect("run parses");
        assert!(matches!(
            cli.command,
            crate::Commands::Run { upnp: false, .. }
        ));
        let cli = crate::Cli::try_parse_from(["node", "pool"]).expect("pool parses");
        assert!(matches!(
            cli.command,
            crate::Commands::Pool { upnp: false, .. }
        ));
    }

    #[test]
    fn flag_can_be_enabled() {
        let cli = crate::Cli::try_parse_from(["node", "run", "--upnp"]).expect("--upnp parses");
        assert!(matches!(
            cli.command,
            crate::Commands::Run { upnp: true, .. }
        ));
    }

    #[test]
    fn loopback_listeners_are_skipped() {
        assert_eq!(decide(bind("127.0.0.1", 9333)), Target::Loopback);
        assert_eq!(decide(bind("127.0.0.5", 9333)), Target::Loopback);
        assert_eq!(decide(bind("::1", 9333)), Target::Loopback);
        // Loopback wins over an ephemeral port: there is nothing to forward.
        assert_eq!(decide(bind("127.0.0.1", 0)), Target::Loopback);
    }

    #[test]
    fn wildcard_listener_probes_the_lan_address() {
        assert_eq!(decide(bind("0.0.0.0", 9333)), Target::Probe);
    }

    #[test]
    fn concrete_lan_listener_maps_its_own_address() {
        let ip = Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(decide(SocketAddr::from((ip, 9333))), Target::Map(ip));
    }

    #[test]
    fn ephemeral_and_non_ipv4_listeners_are_skipped() {
        assert_eq!(decide(bind("0.0.0.0", 0)), Target::EphemeralPort);
        assert_eq!(decide(bind("::", 9333)), Target::NotIpv4);
        assert_eq!(decide(bind("2001:db8::1", 9333)), Target::NotIpv4);
        assert_eq!(decide(bind("255.255.255.255", 9333)), Target::NotIpv4);
    }

    #[test]
    fn mapping_uses_the_p2p_port_and_a_short_stable_description() {
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let addr = mapping_addr(ip, 9333);
        assert_eq!(addr.port(), 9333);
        assert_eq!(addr.ip(), IpAddr::V4(ip));
        assert_eq!(MAPPING_DESCRIPTION, "Pearlite P2P");
        assert_eq!(MAPPING_LEASE_SECS, 3600);
        // Renew before the lease lapses, and keep the description IGD-sized.
        assert!(RENEW_INTERVAL.as_secs() < u64::from(MAPPING_LEASE_SECS));
        assert!(MAPPING_DESCRIPTION.len() <= 32);
    }

    #[test]
    fn only_usable_lan_addresses_are_mapped() {
        assert!(usable_lan_ipv4(Ipv4Addr::new(192, 168, 1, 20)));
        assert!(usable_lan_ipv4(Ipv4Addr::new(10, 0, 0, 7)));
        assert!(!usable_lan_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!usable_lan_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!usable_lan_ipv4(Ipv4Addr::new(169, 254, 1, 2)));
        assert!(!usable_lan_ipv4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!usable_lan_ipv4(Ipv4Addr::BROADCAST));
    }

    #[test]
    fn bind_address_parsing() {
        let addr = parse_bind_addr("127.0.0.1:9333").expect("loopback parses");
        assert!(addr.ip().is_loopback());
        assert_eq!(addr.port(), 9333);

        let addr = parse_bind_addr("0.0.0.0:9333").expect("wildcard parses");
        assert!(addr.ip().is_unspecified());

        assert_eq!(parse_bind_addr("127.0.0.1"), None);
        assert_eq!(parse_bind_addr("no port here"), None);
    }
}
