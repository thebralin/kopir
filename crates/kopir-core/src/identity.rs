//! Долгоживущая личность устройства: самоподписанный Ed25519-сертификат.
//! ID устройства — BLAKE3 от DER сертификата. Никаких CA: доверие даёт только сопряжение.

use crate::{err, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::path::Path;

pub struct Identity {
    pub id: String,
    pub cert: CertificateDer<'static>,
    pub key: Vec<u8>,
}

impl Identity {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        let cert_path = dir.join("identity.crt");
        let key_path = dir.join("identity.key");
        if let (Ok(c), Ok(k)) = (std::fs::read(&cert_path), std::fs::read(&key_path)) {
            return Ok(Self::from_parts(c, k));
        }
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .map_err(|e| crate::Error::Msg(format!("ключ: {e}")))?;
        let params = rcgen::CertificateParams::new(vec![crate::tls::SERVER_NAME.to_string()])
            .map_err(|e| crate::Error::Msg(format!("сертификат: {e}")))?;
        let cert = match params.self_signed(&kp) {
            Ok(c) => c,
            Err(e) => return err(format!("сертификат: {e}")),
        };
        let c = cert.der().to_vec();
        let k = kp.serialize_der();
        std::fs::create_dir_all(dir)?;
        write_private(&key_path, &k)?;
        std::fs::write(&cert_path, &c)?;
        Ok(Self::from_parts(c, k))
    }

    fn from_parts(cert: Vec<u8>, key: Vec<u8>) -> Self {
        Self { id: fingerprint(&cert), cert: CertificateDer::from(cert), key }
    }

    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()))
    }
}

pub fn fingerprint(cert_der: &[u8]) -> String {
    blake3::hash(cert_der).to_hex().to_string()
}

/// Читаемый кусок ID для сверки глазами: `A1B2-C3D4`.
pub fn short_id(id: &str) -> String {
    let s = id.to_uppercase();
    format!("{}-{}", &s[..4.min(s.len())], &s[4.min(s.len())..8.min(s.len())])
}

#[cfg(unix)]
pub(crate) fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p)?;
    f.write_all(data)?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(p, data)?;
    Ok(())
}
