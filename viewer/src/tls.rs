//! TLS that pins the host's self-signed certificate by fingerprint.
//!
//! The host has one long-lived self-signed certificate; the six digit pairing
//! code shown on both screens is derived from its SHA-256. The first time a
//! host is seen the viewer shows that code and the user confirms it matches
//! the one on the PC; from then on the fingerprint is pinned automatically.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{ring::default_provider, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Six digits shown on both screens while pairing.
pub fn pairing_code(fingerprint: &[u8; 32]) -> String {
    let n = u32::from_be_bytes([
        fingerprint[0],
        fingerprint[1],
        fingerprint[2],
        fingerprint[3],
    ]);
    format!("{:06}", n % 1_000_000)
}

/// A stable random id the host uses to remember this viewer, hex encoded.
pub fn device_id() -> String {
    let path = dirs::config_dir().map(|d| d.join("extendo-viewer").join("device_id"));
    if let Some(path) = &path {
        if let Ok(s) = fs::read_to_string(path) {
            let s = s.trim().to_string();
            if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return s;
            }
        }
    }
    // No stored id: derive one from entropy available to every process
    // (clock, pid, memory addresses) and store it.
    let mut hasher = Sha256::new();
    hasher.update(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos().to_be_bytes());
    hasher.update(std::process::id().to_be_bytes());
    hasher.update(&std::fs::read_to_string("/proc/self/stat").unwrap_or_default().into_bytes());
    if let Ok(environ) = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")) {
        hasher.update(environ.as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    if let Some(path) = &path {
        let _ = fs::create_dir_all(path.parent().unwrap());
        let _ = fs::write(path, &hex);
    }
    hex
}

pub fn fingerprint_of(cert: &CertificateDer<'_>) -> [u8; 32] {
    Sha256::digest(cert.as_ref()).into()
}

/// Fingerprints of hosts the user confirmed, persisted on disk.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    pinned: Vec<String>,
}

impl TrustStore {
    fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("extendo-viewer").join("trusted.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn is_trusted(&self, fingerprint: &[u8; 32]) -> bool {
        let hex: String = fingerprint.iter().map(|b| format!("{b:02x}")).collect();
        self.pinned.iter().any(|p| p == &hex)
    }

    pub fn trust(&mut self, fingerprint: &[u8; 32]) -> Result<()> {
        let hex: String = fingerprint.iter().map(|b| format!("{b:02x}")).collect();
        if !self.pinned.contains(&hex) {
            self.pinned.push(hex);
        }
        let Some(path) = Self::path() else {
            anyhow::bail!("no config folder");
        };
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

/// Remembers the certificate the last handshake saw.
#[derive(Debug, Default, Clone)]
pub struct SeenFingerprint(pub Arc<Mutex<Option<[u8; 32]>>>);

#[derive(Debug)]
struct PinnedVerifier(SeenFingerprint);

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.0 .0.lock().unwrap() = Some(fingerprint_of(end_entity));
        // Trust is decided by the UI against the recorded fingerprint.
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
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
        ]
    }
}

/// Builds a client config that accepts the host's self-signed certificate
/// and records its fingerprint for the UI to pin.
pub fn new_client_config() -> Result<(Arc<ClientConfig>, SeenFingerprint)> {
    let seen = SeenFingerprint::default();
    let provider: Arc<CryptoProvider> = Arc::new(default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("tls protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier(seen.clone())))
        .with_no_client_auth();
    Ok((Arc::new(config), seen))
}
