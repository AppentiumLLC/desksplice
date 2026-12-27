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
        let host_label: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let host_label = host_label.trim_matches('-');
        let host = if host_label.is_empty() {
            "desksplice.local.".to_string()
        } else {
            format!("{host_label}.local.")
        };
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
