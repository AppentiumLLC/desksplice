use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use thiserror::Error;
use tokio::sync::mpsc;

pub const SERVICE_TYPE: &str = "_desksplice._udp.local.";

pub fn local_lan_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    Some(sock.local_addr().ok()?.ip())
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

    pub fn advertise(&self, device_id: &str, name: &str, port: u16) -> Result<(), DiscoveryError> {
        let host = format!("{name}.local.");
        let mut props = HashMap::new();
        props.insert("id".to_string(), device_id.to_string());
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
                    let peer = DiscoveredPeer {
                        name: info.get_fullname().to_string(),
                        device_id,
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
