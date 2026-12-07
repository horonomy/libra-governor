//! Operator-supplied extra trust anchors for the one enrolled endpoint
//! (ADR-0028 D11).
//!
//! The client always trusts the webpki (Mozilla) roots. A self-hosted control
//! plane behind a private CA is reachable only if the operator adds that CA, so
//! `sync enroll --ca-file` stores one or more certificates and the client trusts
//! the webpki roots PLUS those certificates. They never replace the defaults, and
//! certificate name verification stays on. The client only ever talks to the
//! enrolled endpoint, so the extra roots apply to that destination alone.
//!
//! The PEM must hold certificates only: any other label (a private key above
//! all) is refused, so a mistaken `--ca-file` can never copy a key into the
//! state directory.

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::RootCertStore;
use sha2::{Digest, Sha256};

/// Largest PEM accepted, at enrolment and when the daemon reads it back.
pub const MAX_CA_PEM_BYTES: usize = 64 * 1024;
/// Most certificates one enrolment may add.
pub const MAX_CA_CERTS: usize = 16;

/// Why a CA bundle was refused. Never carries any of its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CaError {
    #[error("the CA file is empty")]
    Empty,
    #[error("the CA file is over {MAX_CA_PEM_BYTES} bytes")]
    TooLarge,
    #[error(
        "the CA file holds something other than certificates (a private key or another PEM block)"
    )]
    NotCertificatesOnly,
    #[error("the CA file is not valid PEM")]
    Malformed,
    #[error("the CA file holds no certificate")]
    NoCertificates,
    #[error("the CA file holds more than {MAX_CA_CERTS} certificates")]
    TooMany,
    #[error("a certificate in the CA file cannot be used as a trust anchor")]
    InvalidCertificate,
}

/// Parse and validate a CA bundle: one or more `CERTIFICATE` blocks and nothing
/// else. Text outside the blocks (comments, `openssl -text` headers) is ignored.
/// Returns the DER of each certificate, in file order.
pub fn parse_ca_pem(pem: &[u8]) -> Result<Vec<Vec<u8>>, CaError> {
    if pem.len() > MAX_CA_PEM_BYTES {
        return Err(CaError::TooLarge);
    }
    if pem.iter().all(u8::is_ascii_whitespace) {
        return Err(CaError::Empty);
    }
    // The PEM reader silently skips blocks it does not know, so every block
    // header is checked here first: only `CERTIFICATE` may appear.
    for line in pem.split(|b| *b == b'\n') {
        let line = trim_ascii(line);
        if let Some(rest) = line.strip_prefix(b"-----BEGIN ") {
            match rest.strip_suffix(b"-----") {
                Some(b"CERTIFICATE") => {}
                Some(_) => return Err(CaError::NotCertificatesOnly),
                None => return Err(CaError::Malformed),
            }
        }
    }
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(pem) {
        let der = item.map_err(|_| CaError::Malformed)?;
        if certs.len() == MAX_CA_CERTS {
            return Err(CaError::TooMany);
        }
        certs.push(der.as_ref().to_vec());
    }
    if certs.is_empty() {
        return Err(CaError::NoCertificates);
    }
    // Each must parse as a trust anchor, or the connector would fail later.
    let mut probe = RootCertStore::empty();
    for der in &certs {
        probe
            .add(CertificateDer::from(der.clone()))
            .map_err(|_| CaError::InvalidCertificate)?;
    }
    Ok(certs)
}

fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = s.split_last() {
        if last.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// SHA-256 of a certificate's DER, lower-case hex: what `sync status` shows.
pub fn fingerprint_hex(der: &[u8]) -> String {
    libra_governor_domain::sync_record::hex(&Sha256::digest(der))
}

/// The webpki roots plus `extra` (DER certificates).
pub fn root_store(extra: &[Vec<u8>]) -> Result<RootCertStore, CaError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|_| CaError::InvalidCertificate)?;
    }
    Ok(roots)
}

/// The TLS client configuration: those roots, the safe default protocol
/// versions, no client certificate. Certificate name checks stay on (this is
/// rustls' default verifier over the roots above).
pub(crate) fn tls_config(extra: &[Vec<u8>]) -> Result<rustls::ClientConfig, CaError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| CaError::InvalidCertificate)?;
    Ok(builder
        .with_root_certificates(root_store(extra)?)
        .with_no_client_auth())
}
