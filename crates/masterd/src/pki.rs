//! The lab's certificate authority.
//!
//! The master holds a private CA. It signs the master's own TLS certificate
//! and one client certificate per node; a node's certificate common name is
//! its node id. Agents trust only this CA, and the master only accepts agent
//! connections with a certificate it signed.

use anyhow::{bail, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
};
use std::path::Path;

const CA_CERT: &str = "ca.pem";
const CA_KEY: &str = "ca.key";
const SERVER_CERT: &str = "server.pem";
const SERVER_KEY: &str = "server.key";

pub struct Pki {
    ca_cert: rcgen::Certificate,
    ca_key: KeyPair,
    pub ca_pem: String,
    pub server_pem: String,
    pub server_key_pem: String,
}

/// Creates the CA and the master's server certificate in `dir`.
/// `names` are the DNS names and IP addresses agents use to reach the master.
pub fn init(dir: &Path, names: &[String]) -> Result<()> {
    if dir.join(CA_KEY).exists() {
        bail!("{} already exists; refusing to replace the CA", dir.join(CA_KEY).display());
    }
    std::fs::create_dir_all(dir)?;

    let ca_key = KeyPair::generate()?;
    let mut ca = CertificateParams::new(Vec::<String>::new())?;
    ca.distinguished_name = dn("BlankOn Labs CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca.self_signed(&ca_key)?;

    let server_key = KeyPair::generate()?;
    let mut all = vec![blankonlabs_proto::MASTER_TLS_NAME.to_string()];
    all.extend(names.iter().filter(|n| *n != blankonlabs_proto::MASTER_TLS_NAME).cloned());
    let mut server = CertificateParams::new(all)?;
    server.distinguished_name = dn("BlankOn Labs master");
    server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let server_cert = server.signed_by(&server_key, &ca_cert, &ca_key)?;

    write_private(&dir.join(CA_KEY), &ca_key.serialize_pem())?;
    std::fs::write(dir.join(CA_CERT), ca_cert.pem())?;
    write_private(&dir.join(SERVER_KEY), &server_key.serialize_pem())?;
    std::fs::write(dir.join(SERVER_CERT), server_cert.pem())?;
    Ok(())
}

fn write_private(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    f.write_all(content.as_bytes())?;
    Ok(())
}

fn dn(cn: &str) -> DistinguishedName {
    let mut d = DistinguishedName::new();
    d.push(DnType::CommonName, cn);
    d
}

fn read(dir: &Path, name: &str) -> Result<String> {
    let p = dir.join(name);
    std::fs::read_to_string(&p).with_context(|| format!("reading {} (run `blankonlabs-masterd init`?)", p.display()))
}

pub fn load(dir: &Path) -> Result<Pki> {
    let ca_pem = read(dir, CA_CERT)?;
    let ca_key = KeyPair::from_pem(&read(dir, CA_KEY)?)?;
    // rcgen signs with a Certificate value; rebuilding it from the stored
    // CA certificate keeps the same subject and key.
    let ca_cert = CertificateParams::from_ca_cert_pem(&ca_pem)?.self_signed(&ca_key)?;
    let server_pem = read(dir, SERVER_CERT)?;
    let server_key_pem = read(dir, SERVER_KEY)?;
    let mut pki = Pki { ca_cert, ca_key, ca_pem, server_pem, server_key_pem };

    // Agents check the name "blankonlabs-master", whatever address they use. A CA
    // made before that gets a new server certificate (same key) once.
    let mut names = pki.server_names();
    if !names.iter().any(|n| n == blankonlabs_proto::MASTER_TLS_NAME) {
        names.insert(0, blankonlabs_proto::MASTER_TLS_NAME.to_string());
        let key = KeyPair::from_pem(&pki.server_key_pem)?;
        let mut server = CertificateParams::new(names)?;
        server.distinguished_name = dn("BlankOn Labs master");
        server.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        pki.server_pem = server.signed_by(&key, &pki.ca_cert, &pki.ca_key)?.pem();
        let tmp = dir.join(".server.pem.tmp");
        std::fs::write(&tmp, &pki.server_pem)?;
        std::fs::rename(&tmp, dir.join(SERVER_CERT))?;
    }
    Ok(pki)
}

impl Pki {
    /// Checks that a CSR parses, without signing it.
    pub fn check_csr(csr_pem: &str) -> Result<()> {
        CertificateSigningRequestParams::from_pem(csr_pem).context("invalid certificate request")?;
        Ok(())
    }

    /// Signs a node's CSR. Only the node's public key is taken from the
    /// request; the subject (the node id) and usages are set here.
    pub fn sign_node(&self, csr_pem: &str, node_id: &str) -> Result<String> {
        let mut csr = CertificateSigningRequestParams::from_pem(csr_pem).context("invalid certificate request")?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name = dn(node_id);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        csr.params = params;
        Ok(csr.signed_by(&self.ca_cert, &self.ca_key)?.pem())
    }
}

/// Common names of teacher certificates start with this; node ids never do.
pub const TEACHER_CN_PREFIX: &str = "teacher:";

impl Pki {
    /// A new key and client certificate for a teacher using the app from
    /// another computer: (certificate PEM, PKCS#8 key PEM). The key is made
    /// here because it goes into a connection file the admin hands over.
    pub fn issue_teacher(&self, name: &str) -> Result<(String, String)> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.distinguished_name = dn(&format!("{TEACHER_CN_PREFIX}{name}"));
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.signed_by(&key, &self.ca_cert, &self.ca_key)?;
        Ok((cert.pem(), key.serialize_pem()))
    }
}

/// SHA-256 of a certificate (DER), hex: how the master recognises a
/// teacher's certificate (removing the teacher forgets it).
pub fn cert_fingerprint(der: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect()
}

/// The teacher name in a verified client certificate, if it is a teacher's.
pub fn teacher_from_cert(der: &[u8]) -> Option<String> {
    node_id_from_cert(der)?.strip_prefix(TEACHER_CN_PREFIX).map(str::to_string)
}

impl Pki {
    /// DNS names and IP addresses in the master's certificate.
    pub fn server_names(&self) -> Vec<String> {
        use rustls_pki_types::pem::PemObject;
        let Ok(der) = rustls_pki_types::CertificateDer::from_pem_slice(self.server_pem.as_bytes()) else {
            return Vec::new();
        };
        let Ok((_, cert)) = x509_parser::parse_x509_certificate(&der) else { return Vec::new() };
        let Ok(Some(san)) = cert.subject_alternative_name() else { return Vec::new() };
        san.value
            .general_names
            .iter()
            .filter_map(|n| match n {
                x509_parser::extensions::GeneralName::DNSName(d) => Some(d.to_string()),
                x509_parser::extensions::GeneralName::IPAddress(b) => match b.len() {
                    4 => Some(std::net::Ipv4Addr::from(<[u8; 4]>::try_from(*b).ok()?).to_string()),
                    16 => Some(std::net::Ipv6Addr::from(<[u8; 16]>::try_from(*b).ok()?).to_string()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }
}

/// The node id (common name) from a client certificate rustls already verified.
pub fn node_id_from_cert(der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
    let cn = cert.subject().iter_common_name().next()?;
    cn.as_str().ok().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::CertificateDer;

    #[test]
    fn signs_node_certificates_with_node_id() {
        let dir = tempfile::tempdir().unwrap();
        init(dir.path(), &["10.0.2.2".into(), "localhost".into()]).unwrap();
        let pki = load(dir.path()).unwrap();

        let node_key = KeyPair::generate().unwrap();
        let mut req = CertificateParams::new(Vec::<String>::new()).unwrap();
        req.distinguished_name = dn("pc-test"); // ignored by the master
        let csr = req.serialize_request(&node_key).unwrap().pem().unwrap();
        Pki::check_csr(&csr).unwrap();

        let cert_pem = pki.sign_node(&csr, "node-1234").unwrap();
        let der = CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap();
        assert_eq!(node_id_from_cert(&der).as_deref(), Some("node-1234"));
        assert!(init(dir.path(), &[]).is_err(), "must not overwrite an existing CA");
        assert_eq!(pki.server_names(), vec!["blankonlabs-master".to_string(), "10.0.2.2".to_string(), "localhost".to_string()]);

        let (cert, key) = pki.issue_teacher("budi").unwrap();
        assert!(key.contains("BEGIN PRIVATE KEY"));
        let der = CertificateDer::from_pem_slice(cert.as_bytes()).unwrap();
        assert_eq!(teacher_from_cert(&der).as_deref(), Some("budi"));
        assert_eq!(teacher_from_cert(&CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap()), None);
        assert_eq!(cert_fingerprint(&der).len(), 64);
    }
}
