use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub struct DeviceIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
    pub fingerprint: String,
}

impl DeviceIdentity {
    pub fn generate(common_name: &str) -> Result<Self, rcgen::Error> {
        let certified = rcgen::generate_simple_self_signed(vec![common_name.to_string()])?;
        let cert_der = certified.cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            certified.key_pair.serialize_der(),
        ));
        let fingerprint = cert_fingerprint(cert_der.as_ref());
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    pub fn load_or_generate(dir: &Path, common_name: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let cert_path = dir.join("device_cert.der");
        let key_path = dir.join("device_key.der");
        if let (Ok(cert_bytes), Ok(key_bytes)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            let fingerprint = cert_fingerprint(&cert_bytes);
            return Ok(Self {
                cert_der: CertificateDer::from(cert_bytes),
                key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes)),
                fingerprint,
            });
        }

        let generated = Self::generate(common_name)?;
        std::fs::create_dir_all(dir)?;
        std::fs::write(&cert_path, generated.cert_der.as_ref())?;
        std::fs::write(&key_path, generated.key_der.secret_der())?;
        Ok(generated)
    }
}

pub fn cert_fingerprint(der: &[u8]) -> String {
    let hash = Sha256::digest(der);
    hash.iter()
        .take(12)
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[derive(Debug)]
pub struct PeerCertVerifier {
    expected_fingerprint: Option<String>,
    observed_fingerprint: Mutex<Option<String>>,
}

impl PeerCertVerifier {
    pub fn new(expected_fingerprint: Option<String>) -> Arc<Self> {
        let expected_fingerprint = expected_fingerprint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Arc::new(Self {
            expected_fingerprint,
            observed_fingerprint: Mutex::new(None),
        })
    }

    pub fn observed_fingerprint(&self) -> Option<String> {
        self.observed_fingerprint.lock().ok().and_then(|g| g.clone())
    }
}

impl ServerCertVerifier for PeerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = cert_fingerprint(end_entity.as_ref());
        if let Some(expected) = &self.expected_fingerprint
            && !actual.eq_ignore_ascii_case(expected)
        {
            return Err(rustls::Error::General(format!(
                "fingerprint mismatch: expected {expected}, got {actual}"
            )));
        }
        if let Ok(mut guard) = self.observed_fingerprint.lock() {
            *guard = Some(actual);
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ED25519,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_device_identity_across_reloads() {
        let dir = std::env::temp_dir().join(format!(
            "desksplice-id-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = DeviceIdentity::load_or_generate(&dir, "test-node").unwrap();
        let second = DeviceIdentity::load_or_generate(&dir, "test-node").unwrap();
        assert_eq!(first.fingerprint, second.fingerprint);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_fingerprint_does_not_reject_valid_cert() {
        let id = DeviceIdentity::generate("lan-peer").unwrap();
        let server_name = ServerName::try_from("desksplice.local").unwrap();

        let empty_verifier = PeerCertVerifier::new(Some(String::new()));
        assert!(
            empty_verifier
                .verify_server_cert(&id.cert_der, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );
        assert_eq!(
            empty_verifier.observed_fingerprint().as_deref(),
            Some(id.fingerprint.as_str())
        );

        let blank_verifier = PeerCertVerifier::new(Some("   ".into()));
        assert!(
            blank_verifier
                .verify_server_cert(&id.cert_der, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );
        assert_eq!(
            blank_verifier.observed_fingerprint().as_deref(),
            Some(id.fingerprint.as_str())
        );

        let mismatch_verifier = PeerCertVerifier::new(Some("00:11:22:33".into()));
        assert!(
            mismatch_verifier
                .verify_server_cert(&id.cert_der, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );
        assert_eq!(mismatch_verifier.observed_fingerprint(), None);
    }
}
