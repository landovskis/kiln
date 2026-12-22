//! The roots Kiln's HTTPS clients trust. By default the built-in Mozilla list; when `SSL_CERT_FILE` names a PEM bundle,
//! its certificates instead, as OpenSSL reads that variable. A TLS-terminating proxy (a sandbox's, a company's) is
//! trusted that way. A variable that names no readable file, or a file with no certificate, leaves the built-in list.

use ureq::config::ConfigBuilder;
use ureq::tls::{Certificate, RootCerts, TlsConfig};
use ureq::typestate::AgentScope;

/// The certificates of a PEM bundle; `None` when it holds none. Other PEM items are skipped.
pub fn certificates(pem: &[u8]) -> Option<Vec<Certificate<'static>>> {
    let certs: Vec<_> = ureq::tls::parse_pem(pem)
        .filter_map(|item| match item {
            Ok(ureq::tls::PemItem::Certificate(cert)) => Some(cert),
            _ => None,
        })
        .collect();
    (!certs.is_empty()).then_some(certs)
}

/// `builder`, trusting the bundle `SSL_CERT_FILE` names when it is set and holds a certificate.
pub fn trusted(builder: ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope> {
    trusted_from(builder, std::env::var_os("SSL_CERT_FILE").and_then(|f| std::fs::read(f).ok()).as_deref())
}

fn trusted_from(builder: ConfigBuilder<AgentScope>, pem: Option<&[u8]>) -> ConfigBuilder<AgentScope> {
    match pem.and_then(certificates) {
        Some(certs) => builder.tls_config(TlsConfig::builder().root_certs(RootCerts::new_with_certs(&certs)).build()),
        None => builder,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A self-signed test root, made for these tests only.
    pub(crate) const ROOT: &str = r"-----BEGIN CERTIFICATE-----
MIIBiTCCAS+gAwIBAgIUCTyIfiymHK8EcQv2zzEf8wprUmYwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwOa2lsbiB0ZXN0IHJvb3QwIBcNMjYxMjE4MjA0MTU4WhgPMjEy
NjExMjQyMDQxNThaMBkxFzAVBgNVBAMMDmtpbG4gdGVzdCByb290MFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAE33aDRe1Yba0nXFWpUsNJUYLDImJGQaYgv5YQsr1K
uvYZBBxAyJy+HOM9c8dyf0GQvXK9vF4zdxwIB5T2xuIOCqNTMFEwHQYDVR0OBBYE
FHGDZGCI0ltbnjWRJl9KGFIX4u43MB8GA1UdIwQYMBaAFHGDZGCI0ltbnjWRJl9K
GFIX4u43MA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgHO+DWY48
5zsyyoxVJ8eZE7U5nm9L1ePqH63B2FaJbKgCIQDBunngrOxMMiI243AJSbbF+nZo
terSFnHk8pzZhQ4hYQ==
-----END CERTIFICATE-----";

    #[test]
    fn a_bundle_s_certificates_are_read_and_the_rest_is_skipped() {
        let bundle = format!("# a comment\n{ROOT}\nnot pem at all\n{ROOT}\n");
        assert_eq!(certificates(bundle.as_bytes()).map(|c| c.len()), Some(2));
    }

    #[test]
    fn a_bundle_with_no_certificate_is_none() {
        assert!(certificates(b"").is_none());
        assert!(certificates(b"just text\n").is_none());
    }

    #[test]
    fn the_builder_trusts_the_bundle_only_when_it_has_a_certificate() {
        let roots = |pem: Option<&[u8]>| trusted_from(ureq::Agent::config_builder(), pem).build().tls_config().root_certs().clone();
        assert!(matches!(roots(None), RootCerts::WebPki));
        assert!(matches!(roots(Some(b"nothing")), RootCerts::WebPki));
        assert!(matches!(roots(Some(ROOT.as_bytes())), RootCerts::Specific(_)));
    }
}
