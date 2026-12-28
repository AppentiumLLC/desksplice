use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use thiserror::Error;
use tokio::sync::mpsc;

pub const SERVICE_TYPE: &str = "_desksplice._udp.local.";

pub fn local_lan_ip() -> Option<IpAddr> {
    for probe in ["8.8.8.8:80", "1.1.1.1:80", "192.168.1.1:80", "10.0.0.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
            && !local.ip().is_loopback()
        {
            return Some(local.ip());
        }
    }
    None
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("mdns error: {0}")]
    Mdns(#[from] mdns_sd::Error),
}

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub name: String,
    pub device_id: String,
    pub fingerprint: String,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
}

pub struct LanDiscovery {
    daemon: ServiceDaemon,
}

impl LanDiscovery {
    pub fn new() -> Result<Self, DiscoveryError> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
        })
    }

    pub fn advertise(
        &self,
        device_id: &str,
        name: &str,
        port: u16,
        fingerprint: &str,
    ) -> Result<(), DiscoveryError> {
        // Use a DeskSplice-scoped mDNS host so mdns-sd never collides with macOS mDNSResponder's OS hostname.
        let host = mdns_host_name(device_id);
        let mut props = HashMap::new();
        props.insert("id".to_string(), device_id.to_string());
        let fp = fingerprint.trim();
        if !fp.is_empty() {
            props.insert("fp".to_string(), fp.to_string());
        }
        let info = ServiceInfo::new(SERVICE_TYPE, name, &host, "", port, props)?.enable_addr_auto();
        self.daemon.register(info)?;
        Ok(())
    }

    pub fn browse(&self) -> Result<mpsc::Receiver<DiscoveredPeer>, DiscoveryError> {
        let receiver = self.daemon.browse(SERVICE_TYPE)?;
        let (tx, rx) = mpsc::channel(32);

        std::thread::Builder::new()
            .name("desksplice-mdns".into())
            .spawn(move || {
                while let Ok(event) = receiver.recv() {
                    let ServiceEvent::ServiceResolved(info) = event else {
                        continue;
                    };
                    let device_id = info
                        .get_property_val_str("id")
                        .unwrap_or_default()
                        .to_string();
                    let fingerprint = info
                        .get_property_val_str("fp")
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let peer = DiscoveredPeer {
                        name: info.get_fullname().to_string(),
                        device_id,
                        fingerprint,
                        addresses: info.get_addresses().iter().copied().collect(),
                        port: info.get_port(),
                    };
                    if tx.blocking_send(peer).is_err() {
                        break;
                    }
                }
            })
            .ok();

        Ok(rx)
    }
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

fn mdns_host_name(device_id: &str) -> String {
    let short_id: String = device_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    if short_id.is_empty() {
        "desksplice-node.local.".to_string()
    } else {
        format!("desksplice-{short_id}.local.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mdns_host_is_scoped_away_from_os_hostname() {
        let host = mdns_host_name("a1b2c3d4-e5f6-7890");
        assert_eq!(host, "desksplice-a1b2c3d4e5f6.local.");
        assert!(host.starts_with("desksplice-"));
        assert!(host.ends_with(".local."));
    }
}
