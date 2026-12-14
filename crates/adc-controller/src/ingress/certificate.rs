//! Checks that a certificate and a private key can serve TLS together.

use std::sync::Arc;

use rustls::crypto::aws_lc_rs::sign::any_supported_type;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use x509_parser::extensions::GeneralName;

/// Which of the two a refusal is about.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Certificate(String),
    Key(String),
}

/// The DNS names of the certificate when the chain parses and the key is an unencrypted private key
/// (PKCS#8, PKCS#1 or SEC1) of a supported algorithm that belongs to the first certificate.
pub fn check(certificate_pem: &str, key_pem: &str) -> Result<Vec<String>, Refusal> {
    let unreadable = || Refusal::Certificate("is not a PEM certificate chain".into());
    let chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(certificate_pem.as_bytes()).collect::<Result<_, _>>().map_err(|_| unreadable())?;
    let parsed: Vec<_> = chain.iter().map(|der| x509_parser::parse_x509_certificate(der).map(|(_, c)| c)).collect::<Result<_, _>>().map_err(|_| unreadable())?;
    let leaf = parsed.first().ok_or_else(unreadable)?;
    let names = match leaf.subject_alternative_name() {
        Ok(Some(san)) => san
            .value
            .general_names
            .iter()
            .filter_map(|name| match name {
                GeneralName::DNSName(dns) => Some((*dns).to_string()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };

    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).map_err(|_| Refusal::Key("is not an unencrypted PEM private key".into()))?;
    // The parser behind `any_supported_type` ignores bytes after the key, a gateway may not.
    let whole = x509_parser::der_parser::parse_der(key.secret_der()).is_ok_and(|(rest, _)| rest.is_empty());
    if !whole {
        return Err(Refusal::Key("is not one complete DER structure".into()));
    }
    let signing = any_supported_type(&key).map_err(|error| Refusal::Key(format!("is not a usable private key: {error}")))?;
    CertifiedKey::new(chain, Arc::clone(&signing))
        .keys_match()
        .map_err(|_| Refusal::Key("does not belong to the certificate in tls.crt".into()))?;
    Ok(names)
}
