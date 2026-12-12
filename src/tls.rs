//! Self-signed identities and fingerprint pinning. No CA, no PKI: each side generates a key
//! pair and a self-signed certificate, and the peer pins the SHA-256 of the certificate.
//! TLS 1.3 only, rustls defaults (the `tls12` feature is not compiled in).

use crate::util::{set_mode, sha_bytes};
use base64::Engine;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig, SignatureScheme,
};
use std::path::Path;
use std::sync::Arc;

/// ALPN value that turns a TLS connection to the pool into a member's outbound tunnel.
pub const TUNNEL_ALPN: &[u8] = b"barnraise-tunnel/1";

/// Install the ring provider as the process default (reqwest needs one). Safe to call often.
pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = (*provider()).clone().install_default();
    });
}

/// The ring provider. rustls marks its default suite list deprecated only because it lacks
/// post-quantum key exchange; TLS 1.3 with X25519/P-256 is what this tool promises.
#[allow(deprecated)]
pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Lower-case hex SHA-256 of a DER certificate.
pub fn fingerprint(der: &[u8]) -> String {
    sha_bytes(der)
}

pub fn valid_fp(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A key pair plus its self-signed certificate.
#[derive(Clone)]
pub struct Identity {
    pub cert_pem: String,
    key_pem: String,
    pub cert: CertificateDer<'static>,
    pub fp: String,
}

impl Identity {
    /// New key pair and self-signed certificate valid for `sans` (names or IP addresses).
    pub fn generate(sans: &[String]) -> Result<Identity, String> {
        let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
        let params = rcgen::CertificateParams::new(sans.to_vec()).map_err(|e| e.to_string())?;
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        Identity::from_pem(&cert.pem(), &key.serialize_pem())
    }

    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Identity, String> {
        let cert = CertificateDer::from_pem_slice(cert_pem.as_bytes())
            .map_err(|e| format!("bad certificate: {e}"))?;
        PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
            .map_err(|e| format!("bad private key: {e}"))?;
        let fp = fingerprint(&cert);
        Ok(Identity {
            cert_pem: cert_pem.into(),
            key_pem: key_pem.into(),
            cert,
            fp,
        })
    }

    pub fn load(dir: &Path, prefix: &str) -> Option<Identity> {
        let c = std::fs::read_to_string(dir.join(format!("{prefix}-cert.pem"))).ok()?;
        let k = std::fs::read_to_string(dir.join(format!("{prefix}-key.pem"))).ok()?;
        Identity::from_pem(&c, &k).ok()
    }

    /// Write `<prefix>-cert.pem` and `<prefix>-key.pem`, mode 600.
    pub fn save(&self, dir: &Path, prefix: &str) -> std::io::Result<()> {
        for (suffix, body) in [("cert", &self.cert_pem), ("key", &self.key_pem)] {
            let p = dir.join(format!("{prefix}-{suffix}.pem"));
            let _ = std::fs::remove_file(&p);
            std::fs::write(&p, body)?;
            set_mode(&p, 0o600);
        }
        Ok(())
    }

    pub fn load_or_create(dir: &Path, prefix: &str, sans: &[String]) -> Result<Identity, String> {
        if let Some(i) = Identity::load(dir, prefix) {
            return Ok(i);
        }
        let i = Identity::generate(sans)?;
        i.save(dir, prefix)
            .map_err(|e| format!("cannot write {prefix} certificate: {e}"))?;
        Ok(i)
    }

    /// `sha256//<base64>` public-key pin, the format of `curl --pinnedpubkey`.
    pub fn spki_pin(&self) -> Option<String> {
        use rcgen::PublicKeyData;
        let key = rcgen::KeyPair::from_pem(&self.key_pem).ok()?;
        let d = <sha2::Sha256 as sha2::Digest>::digest(key.subject_public_key_info());
        Some(format!(
            "sha256//{}",
            base64::engine::general_purpose::STANDARD.encode(d)
        ))
    }

    fn chain(&self) -> Vec<CertificateDer<'static>> {
        vec![self.cert.clone()]
    }

    fn key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes()).expect("validated at construction")
    }
}

/// Subject alternative names for a fresh certificate: loopback plus this machine's LAN address.
pub fn default_sans() -> Vec<String> {
    let mut v = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    v.extend(crate::util::lan_ip());
    v
}

/// Which certificate fingerprints a verifier accepts.
pub type Allow = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub fn allow_one(fp: &str) -> Allow {
    let fp = fp.to_string();
    Arc::new(move |x| crate::util::same(x, &fp))
}

struct Pin {
    allow: Allow,
    provider: Arc<CryptoProvider>,
    mandatory: bool,
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pin")
    }
}

fn pinned(p: &Pin, cert: &CertificateDer<'_>) -> Result<(), Error> {
    if (p.allow)(&fingerprint(cert)) {
        Ok(())
    } else {
        Err(Error::General(
            "certificate fingerprint is not pinned".into(),
        ))
    }
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        pinned(self, end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

impl ClientCertVerifier for Pin {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        pinned(self, end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }
}

/// Client side: accept only a server whose certificate matches `allow`; present `identity`
/// as the client certificate when given (mutual TLS).
pub fn client_config(
    allow: Allow,
    identity: Option<&Identity>,
    alpn: &[&[u8]],
) -> Result<ClientConfig, String> {
    let provider = provider();
    let verifier = Arc::new(Pin {
        allow,
        provider: provider.clone(),
        mandatory: true,
    });
    let b = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut c = match identity {
        Some(i) => b
            .with_client_auth_cert(i.chain(), i.key())
            .map_err(|e| e.to_string())?,
        None => b.with_no_client_auth(),
    };
    c.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Ok(c)
}

/// How a TLS server treats client certificates.
pub enum ClientAuth {
    /// Ordinary API clients: no certificate asked for.
    None,
    /// A certificate is optional, but if one is offered it must match (the pool's API port,
    /// where members may open a tunnel).
    Optional(Allow),
    /// A matching certificate is required (an agent).
    Required(Allow),
}

pub fn server_config(
    identity: &Identity,
    auth: ClientAuth,
    alpn: &[&[u8]],
) -> Result<ServerConfig, String> {
    let provider = provider();
    let b = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?;
    let b = match auth {
        ClientAuth::None => b.with_no_client_auth(),
        ClientAuth::Optional(allow) => b.with_client_cert_verifier(Arc::new(Pin {
            allow,
            provider,
            mandatory: false,
        })),
        ClientAuth::Required(allow) => b.with_client_cert_verifier(Arc::new(Pin {
            allow,
            provider,
            mandatory: true,
        })),
    };
    let mut c = b
        .with_single_cert(identity.chain(), identity.key())
        .map_err(|e| e.to_string())?;
    c.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
    Ok(c)
}

/// A `reqwest` client that talks to one pinned HTTPS server (the pool's API port).
/// The fingerprint of the certificate a server presents, whatever it is. Only for the first
/// contact of a short-code join, where the code (not the certificate) is what is trusted.
pub async fn peer_fingerprint(host: &str, port: u16) -> Result<String, String> {
    init();
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let s2 = seen.clone();
    let allow: Allow = Arc::new(move |fp| {
        *s2.lock().unwrap_or_else(|e| e.into_inner()) = fp.to_string();
        true
    });
    let cfg = client_config(allow, None, &[b"http/1.1"])?;
    let tcp = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| "timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let name =
        rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp),
    )
    .await
    .map_err(|_| "timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let fp = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
    valid_fp(&fp)
        .then_some(fp)
        .ok_or_else(|| "no certificate".into())
}

pub fn pinned_reqwest(pool_fp: &str, connect: f64, read: f64) -> Result<reqwest::Client, String> {
    init();
    let cfg = client_config(allow_one(pool_fp), None, &[b"http/1.1"])?;
    reqwest::Client::builder()
        .no_proxy()
        .use_preconfigured_tls(cfg)
        .connect_timeout(std::time::Duration::from_secs_f64(connect))
        .read_timeout(std::time::Duration::from_secs_f64(read))
        .build()
        .map_err(|e| e.to_string())
}

/// A `reqwest` client that presents `own` as its client certificate and trusts exactly one
/// server certificate (an agent's local control port).
pub fn pinned_reqwest_mtls(
    server_fp: &str,
    own: &Identity,
    connect: f64,
    read: f64,
) -> Result<reqwest::Client, String> {
    let cfg = client_config(allow_one(server_fp), Some(own), &[b"http/1.1"])?;
    reqwest::Client::builder()
        .no_proxy()
        .use_preconfigured_tls(cfg)
        .connect_timeout(std::time::Duration::from_secs_f64(connect))
        .read_timeout(std::time::Duration::from_secs_f64(read))
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_roundtrip_and_pin_format() {
        let i = Identity::generate(&default_sans()).unwrap();
        assert!(valid_fp(&i.fp));
        let d = tempfile::tempdir().unwrap();
        i.save(d.path(), "x").unwrap();
        let j = Identity::load(d.path(), "x").unwrap();
        assert_eq!(i.fp, j.fp);
        assert!(i.spki_pin().unwrap().starts_with("sha256//"));
        // curl's --pinnedpubkey hashes the certificate's SubjectPublicKeyInfo, so the pin must hash
        // bytes that appear verbatim inside the certificate (a private-key encoding never does).
        {
            use base64::Engine;
            use rcgen::PublicKeyData;
            let spki = rcgen::KeyPair::from_pem(&i.key_pem)
                .unwrap()
                .subject_public_key_info();
            let cert = i.cert.as_ref();
            assert!(cert.windows(spki.len()).any(|w| w == spki.as_slice()));
            let want = <sha2::Sha256 as sha2::Digest>::digest(&spki);
            let pin = i.spki_pin().unwrap();
            let got = base64::engine::general_purpose::STANDARD
                .decode(pin.trim_start_matches("sha256//"))
                .unwrap();
            assert_eq!(got.as_slice(), want.as_slice());
        }
        let other = Identity::generate(&default_sans()).unwrap();
        assert_ne!(i.fp, other.fp);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(d.path().join("x-key.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(m, 0o600);
        }
    }

    #[test]
    fn fingerprints_are_validated() {
        assert!(!valid_fp("abc") && !valid_fp(&"G".repeat(64)) && !valid_fp(&"A".repeat(64)));
        assert!(valid_fp(&"a".repeat(64)));
    }
}
