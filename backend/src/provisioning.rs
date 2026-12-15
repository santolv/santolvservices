use crate::{installer::write_new, permissions};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Persisted TLS material. The CA private key is deliberately NOT part of this state:
/// `tls-state.json` holds only certificates and the leaf key, so the signing key never
/// rests on disk in the state file.
#[derive(Serialize, Deserialize)]
struct Material {
    host: String,
    ca_certificate: String,
    certificate: String,
    key: String,
}

pub fn tls_material(root: &Path, origin: &str) -> Result<(PathBuf, PathBuf)> {
    let u = url::Url::parse(origin)?;
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.origin().ascii_serialization() != origin
    {
        return Err("a canonical HTTPS origin is required".into());
    }
    let host = u
        .host_str()
        .ok_or("HTTPS origin requires hostname")?
        .trim_matches(['[', ']'])
        .to_owned();
    permissions::private_directory(root)?;
    let state = root.join("tls-state.json");
    // Reuse a complete persisted state as-is (no CA key is needed to serve the existing
    // leaf). An absent or incomplete state — including legacy files that carried a CA
    // key — regenerates a fresh CA and leaf instead of failing.
    let loaded = if state.exists() {
        serde_json::from_slice::<Material>(&fs::read(&state)?)
            .ok()
            .filter(|m| {
                !m.ca_certificate.is_empty() && !m.certificate.is_empty() && !m.key.is_empty()
            })
    } else {
        None
    };
    let (material, fresh) = match loaded {
        Some(material) => (material, false),
        None => {
            let now = time::OffsetDateTime::now_utc();
            let ca_key = KeyPair::generate()?;
            let mut params = CertificateParams::new(Vec::<String>::new())?;
            params
                .distinguished_name
                .push(DnType::CommonName, "SantolvDrive local CA");
            params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let permitted = match host.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(ip)) => {
                    GeneralSubtree::IpAddress(CidrSubnet::V4(ip.octets(), [255; 4]))
                }
                Ok(std::net::IpAddr::V6(ip)) => {
                    GeneralSubtree::IpAddress(CidrSubnet::V6(ip.octets(), [255; 16]))
                }
                Err(_) => GeneralSubtree::DnsName(host.clone()),
            };
            params.name_constraints = Some(NameConstraints {
                permitted_subtrees: vec![permitted],
                excluded_subtrees: vec![],
            });
            params.not_before = now - time::Duration::minutes(5);
            params.not_after = now + time::Duration::days(3650);
            let ca = params.self_signed(&ca_key)?;
            let issuer = Issuer::new(params, ca_key);
            let key = KeyPair::generate()?;
            let mut leaf = CertificateParams::new(vec![host.clone()])?;
            leaf.distinguished_name
                .push(DnType::CommonName, host.clone());
            leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            // shortcut: local leaves expire after one year; add in-process renewal before unattended long-term deployments.
            leaf.not_before = now - time::Duration::minutes(5);
            leaf.not_after = now + time::Duration::days(365);
            let certificate = leaf.signed_by(&key, &issuer)?;
            let material = Material {
                host: host.clone(),
                ca_certificate: ca.pem(),
                certificate: certificate.pem(),
                key: key.serialize_pem(),
            };
            (material, true)
        }
    };
    if fresh {
        fs::write(&state, serde_json::to_vec_pretty(&material)?)?;
    }
    if material.host != host {
        return Err("existing TLS identity preserved; change domain through an explicit certificate migration".into());
    }
    let cert = root.join("certificate.pem");
    let key = root.join("private-key.pem");
    let ca_file = root.join("local-ca.pem");
    if fresh {
        // A regenerated identity replaces the files of the incomplete previous one.
        fs::write(&cert, material.certificate.as_bytes())?;
        fs::write(&key, material.key.as_bytes())?;
        fs::write(&ca_file, material.ca_certificate.as_bytes())?;
    } else {
        write_new(&cert, material.certificate.as_bytes())?;
        write_new(&key, material.key.as_bytes())?;
        write_new(&ca_file, material.ca_certificate.as_bytes())?;
    }
    crate::tls::config(&cert, &key)?;
    Ok((cert, key))
}
#[cfg(test)]
mod tests {
    #[test]
    fn local_ca_validates_domain_and_rejects_other_names() {
        use tokio_rustls::rustls::{
            self,
            client::danger::ServerCertVerifier,
            pki_types::{CertificateDer, UnixTime, pem::PemObject},
        };
        let t = tempfile::tempdir().unwrap();
        let (cert, _) = super::tls_material(t.path(), "https://localhost:8443").unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(t.path().join("local-ca.pem")).unwrap())
            .unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            std::sync::Arc::new(roots),
            std::sync::Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap();
        let cert = CertificateDer::from_pem_file(cert).unwrap();
        assert!(
            verifier
                .verify_server_cert(
                    &cert,
                    &[],
                    &"localhost".try_into().unwrap(),
                    &[],
                    UnixTime::now()
                )
                .is_ok()
        );
        assert!(
            verifier
                .verify_server_cert(
                    &cert,
                    &[],
                    &"other.example.com".try_into().unwrap(),
                    &[],
                    UnixTime::now()
                )
                .is_err()
        );
        // The CA private key is never persisted: the state file holds certificates and
        // exactly one private key (the leaf's).
        let state = std::fs::read_to_string(t.path().join("tls-state.json")).unwrap();
        assert!(!state.contains("ca_key"), "{state}");
        assert_eq!(state.matches("BEGIN PRIVATE KEY").count(), 1, "{state}");
    }
    #[test]
    fn generated_identity_is_valid_and_stable() {
        let t = tempfile::tempdir().unwrap();
        let (c, k) = super::tls_material(t.path(), "https://localhost:8443").unwrap();
        let cert = std::fs::read(&c).unwrap();
        let key = std::fs::read(&k).unwrap();
        super::tls_material(t.path(), "https://localhost:8443").unwrap();
        assert_eq!(std::fs::read(c).unwrap(), cert);
        assert_eq!(std::fs::read(k).unwrap(), key);
        assert!(super::tls_material(t.path(), "https://other.example.com").is_err());
        assert!(t.path().join("local-ca.pem").exists());
        // An incomplete persisted state regenerates a fresh identity instead of failing.
        std::fs::write(t.path().join("tls-state.json"), b"{}").unwrap();
        let (c2, _) = super::tls_material(t.path(), "https://localhost:8443").unwrap();
        assert!(
            std::fs::read(c2)
                .unwrap()
                .starts_with(b"-----BEGIN CERTIFICATE-----")
        );
    }
}
