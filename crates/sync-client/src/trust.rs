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

/// Canonical PEM of DER certificates: `CERTIFICATE` blocks only, 64-column
/// base64, LF line ends. This, not the operator's raw bytes, is what gets
/// stored, so nothing outside the validated certificates can reach the state
/// directory.
pub fn canonical_pem(certs: &[Vec<u8>]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for der in certs {
        let mut b64 = Vec::with_capacity(der.len().div_ceil(3) * 4);
        for chunk in der.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= chunk.len() {
                    b64.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]);
                } else {
                    b64.push(b'=');
                }
            }
        }
        out.extend_from_slice(b"-----BEGIN CERTIFICATE-----\n");
        for line in b64.chunks(64) {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        out.extend_from_slice(b"-----END CERTIFICATE-----\n");
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    const CA_A: &[u8] = include_bytes!("../tests/fixtures/test-ca-a.pem");
    const CA_B: &[u8] = include_bytes!("../tests/fixtures/test-ca-b.pem");
    /// `openssl x509 -fingerprint -sha256` of the A fixture, lower-case hex.
    const CA_A_SHA256: &str = "b692a4d6ffabbf6533d96966a5d5f50578aa67ee0ad0e8da31407267287a9aed";

    /// A block with a private-key label, assembled at run time so no private
    /// key marker is spelled out in the repository. The body is not a key.
    fn key_block(label: &str) -> String {
        let marker = format!("{label} KEY");
        format!("-----BEGIN {marker}-----\nAAAA\n-----END {marker}-----\n")
    }

    fn cat(parts: &[&[u8]]) -> Vec<u8> {
        parts.concat()
    }

    #[test]
    fn canonical_pem_drops_everything_but_the_certificates() {
        let mut noisy = b"junk before\nQUJDREVGRw==\n".to_vec();
        noisy.extend_from_slice(CA_A);
        noisy.extend_from_slice(b"\ntrailing junk with no marker\n");
        let certs = parse_ca_pem(&noisy).unwrap();
        let out = canonical_pem(&certs);
        let text = std::str::from_utf8(&out).unwrap();
        assert!(!text.contains("junk") && !text.contains("QUJDREVGRw"));
        assert!(text.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert!(text
            .lines()
            .all(|l| l.len() <= 64 || l.starts_with("-----")));
        // Round trip: same DER, hence same fingerprint.
        assert_eq!(parse_ca_pem(&out).unwrap(), certs);
    }

    #[test]
    fn one_certificate_is_accepted_with_its_fingerprint() {
        let certs = parse_ca_pem(CA_A).unwrap();
        assert_eq!(certs.len(), 1);
        assert_eq!(fingerprint_hex(&certs[0]), CA_A_SHA256);
    }

    #[test]
    fn several_certificates_are_accepted_in_file_order() {
        let certs = parse_ca_pem(&cat(&[CA_A, b"\n", CA_B])).unwrap();
        assert_eq!(certs.len(), 2);
        assert_eq!(fingerprint_hex(&certs[0]), CA_A_SHA256);
        assert_ne!(certs[0], certs[1]);
    }

    #[test]
    fn a_private_key_or_any_other_block_is_refused() {
        for label in ["PRIVATE", "RSA PRIVATE", "EC PRIVATE", "ENCRYPTED PRIVATE"] {
            let key = key_block(label);
            assert_eq!(
                parse_ca_pem(key.as_bytes()).unwrap_err(),
                CaError::NotCertificatesOnly,
                "{label}"
            );
            // A key hidden after a good certificate is refused too.
            assert_eq!(
                parse_ca_pem(&cat(&[CA_A, key.as_bytes()])).unwrap_err(),
                CaError::NotCertificatesOnly,
                "{label} after a certificate"
            );
        }
        let other = b"-----BEGIN X509 CRL-----\nAAAA\n-----END X509 CRL-----\n";
        assert_eq!(
            parse_ca_pem(other).unwrap_err(),
            CaError::NotCertificatesOnly
        );
    }

    #[test]
    fn empty_oversize_garbage_and_malformed_input_is_refused() {
        assert_eq!(parse_ca_pem(b"").unwrap_err(), CaError::Empty);
        assert_eq!(parse_ca_pem(b" \n\t\r\n").unwrap_err(), CaError::Empty);
        assert_eq!(
            parse_ca_pem(&vec![b'x'; MAX_CA_PEM_BYTES + 1]).unwrap_err(),
            CaError::TooLarge
        );
        assert_eq!(
            parse_ca_pem(b"hello, this is not a certificate\n").unwrap_err(),
            CaError::NoCertificates
        );
        assert_eq!(
            parse_ca_pem(b"-----BEGIN CERTIFICATE-----\n!!!!\n-----END CERTIFICATE-----\n")
                .unwrap_err(),
            CaError::Malformed
        );
        // No end marker.
        assert_eq!(
            parse_ca_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n").unwrap_err(),
            CaError::Malformed
        );
        // Well-formed PEM whose body is not an X.509 certificate.
        assert_eq!(
            parse_ca_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n")
                .unwrap_err(),
            CaError::InvalidCertificate
        );
    }

    #[test]
    fn more_than_the_bound_is_refused() {
        let many = CA_A.repeat(MAX_CA_CERTS + 1);
        assert_eq!(parse_ca_pem(&many).unwrap_err(), CaError::TooMany);
        assert_eq!(
            parse_ca_pem(&CA_A.repeat(MAX_CA_CERTS)).unwrap().len(),
            MAX_CA_CERTS
        );
    }

    #[test]
    fn errors_never_carry_the_content() {
        let key = key_block("PRIVATE");
        let text = parse_ca_pem(key.as_bytes()).unwrap_err().to_string();
        assert!(!text.contains("AAAA") && !text.contains("BEGIN"));
    }

    #[test]
    fn the_root_store_is_the_webpki_roots_plus_the_extras() {
        let plain = root_store(&[]).unwrap();
        assert_eq!(plain.roots.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(!plain.roots.is_empty());

        let extras = parse_ca_pem(&cat(&[CA_A, CA_B])).unwrap();
        let with = root_store(&extras).unwrap();
        assert_eq!(with.roots.len(), plain.roots.len() + 2);
        // The default roots are untouched and come first.
        assert_eq!(
            with.roots[0].subject.as_ref(),
            webpki_roots::TLS_SERVER_ROOTS[0].subject.as_ref()
        );
        // The extras are appended, not substituted.
        let last = &with.roots[with.roots.len() - 1];
        let first_extra = &with.roots[plain.roots.len()];
        assert_ne!(last.subject.as_ref(), first_extra.subject.as_ref());
    }

    #[test]
    fn an_unusable_extra_root_is_an_error_not_a_silent_skip() {
        assert_eq!(
            root_store(&[vec![0u8; 8]]).unwrap_err(),
            CaError::InvalidCertificate
        );
        assert!(tls_config(&[vec![0u8; 8]]).is_err());
    }

    #[test]
    fn the_tls_configuration_builds_with_and_without_extras() {
        assert!(tls_config(&[]).is_ok());
        let extras = parse_ca_pem(CA_A).unwrap();
        assert!(tls_config(&extras).is_ok());
    }
}
