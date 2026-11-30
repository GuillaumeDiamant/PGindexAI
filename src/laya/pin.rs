//! SPKI-pinned TLS verification for the Laya decision channel (v0.4.0).
//!
//! The daemon talks to `laya-tls-proxy` over TLS on `127.0.0.1:8443`. Trusting
//! the system CA store here would be meaningless: any locally-issued or
//! locally-trusted certificate would be accepted, which gives no protection
//! against a responder impersonating the proxy. Instead we **pin** the proxy's
//! exact SubjectPublicKeyInfo (SPKI): a connection is trusted only if the
//! SHA-256 of the peer's SPKI equals the configured fingerprint
//! (`laya.tls_pinned_spki_sha256`, 64 hex characters).
//!
//! This is the standard pinning model (cf. `curl --pinnedpubkey`): it
//! authenticates the *key*, not a name or a chain. The certificate's issuer,
//! validity period and subject are deliberately *not* consulted. The TLS
//! handshake signatures are still validated against that same key (delegated
//! to rustls), so a party that does not hold the proxy's private key cannot
//! complete the handshake even if it somehow presents a certificate.
//!
//! The fingerprint is computed identically on both sides:
//!
//! ```sh
//! # install.sh (from the proxy certificate)
//! openssl x509 -in cert.pem -noout -pubkey \
//!   | openssl pkey -pubin -outform der \
//!   | openssl dgst -sha256
//! ```
//!
//! The value hashed here is the RFC 5280 `subjectPublicKeyInfo` SEQUENCE —
//! the same DER bytes the openssl chain emits.

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use std::sync::Arc;

/// Parse a 64-character hex string (SPKI SHA-256 fingerprint) into 32 bytes.
///
/// Accepts upper- or lower-case hex. Any other length or a non-hex pair is
/// rejected with a descriptive error (fail-fast at config load, not at the
/// first handshake).
pub fn parse_spki_sha256_hex(input: &str) -> Result<[u8; 32], String> {
    let s = input.trim();
    if s.len() != 64 {
        return Err(format!(
            "SPKI SHA-256 must be exactly 64 hex characters (got {})",
            s.len()
        ));
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = &s[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(pair, 16)
            .map_err(|_| format!("SPKI SHA-256 has a non-hex pair `{pair}` at byte {i}"))?;
    }
    Ok(out)
}

/// A rustls [`ServerCertVerifier`] that trusts a peer **only** when its
/// SubjectPublicKeyInfo matches the pinned SHA-256 fingerprint.
#[derive(Debug)]
pub struct SpkiPinnedVerifier {
    pinned_spki_sha256: [u8; 32],
    sig_algs: WebPkiSupportedAlgorithms,
}

impl SpkiPinnedVerifier {
    /// Build a verifier from a parsed 32-byte SPKI SHA-256 fingerprint.
    pub fn new(pinned_spki_sha256: [u8; 32]) -> Self {
        // Signature-verification algorithms from the `ring` crypto provider —
        // the same provider `ClientConfig::builder()` resolves from crate
        // features. `WebPkiSupportedAlgorithms` is `Copy`, so it can be
        // stored by value.
        let sig_algs = rustls::crypto::ring::default_provider().signature_verification_algorithms;
        Self {
            pinned_spki_sha256,
            sig_algs,
        }
    }
}

impl ServerCertVerifier for SpkiPinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        // Parse the end-entity certificate (validates it is well-formed X.509)
        // and extract the RFC 5280 SubjectPublicKeyInfo DER — the exact bytes
        // the install-side openssl chain hashes.
        let cert = ParsedCertificate::try_from(end_entity).map_err(|_| {
            TlsError::General(
                "pinned-verifier: end-entity certificate is not well-formed X.509".into(),
            )
        })?;
        let spki = cert.subject_public_key_info();
        let digest = ring::digest::digest(&ring::digest::SHA256, spki.as_ref());
        let mut actual = [0u8; 32];
        actual.copy_from_slice(digest.as_ref());

        if constant_time_eq(&actual, &self.pinned_spki_sha256) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "pinned-verifier: SPKI SHA-256 of the presented certificate does not match \
                 `laya.tls_pinned_spki_sha256` — a different key is presenting the certificate"
                    .into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.sig_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.sig_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.sig_algs.supported_schemes()
    }
}

/// Build a rustls [`ClientConfig`] that trusts **only** the pinned SPKI —
/// no CA store, no hostname trust. This is what the daemon injects into
/// reqwest via `use_preconfigured_tls`.
pub fn pinned_client_config(pinned_spki_sha256: [u8; 32]) -> ClientConfig {
    ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(SpkiPinnedVerifier::new(pinned_spki_sha256)))
        .with_no_client_auth()
}

/// Constant-time byte comparison — avoids a timing oracle on the pin.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
pub(crate) mod testcert {
    //! Self-contained test-certificate generator (no fixtures, no network).
    //!
    //! Builds a minimal, well-formed X.509 **v3** certificate around a fresh
    //! ring P-256 keypair and returns the SHA-256 of its RFC 5280
    //! `subjectPublicKeyInfo` — the same value the daemon would pin. The
    //! certificate signature is a real ECDSA-SHA256 over the TBSCertificate,
    //! so the cert is structurally valid for any consumer (rustls client or
    //! server side). webpki (rustls) only accepts v3 end-entity certificates,
    //! hence the explicit `version = 2` field.
    //!
    //! DER notes (RFC 5280, minimal v3):
    //! ```text
    //! TBSCertificate ::= SEQUENCE {
    //!     version         [0] EXPLICIT INTEGER (2),
    //!     serialNumber    INTEGER,
    //!     signature       AlgorithmIdentifier,   -- ecdsa-with-SHA256
    //!     issuer          Name,                  -- CN "Laya Test"
    //!     validity        Validity,
    //!     subject         Name,
    //!     subjectPublicKeyInfo SPKI             -- P-256
    //! }
    //! ```

    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_ASN1_SIGNING};

    const EC_PUBLIC_KEY_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]; // 1.2.840.10045.2.1
    const P256_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]; // 1.2.840.10045.3.1.7
    const ECDSA_SHA256_OID: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02]; // 1.2.840.10045.4.3.2
    const CN_OID: &[u8] = &[0x55, 0x04, 0x03]; // 2.5.4.3

    fn der_len(n: usize) -> Vec<u8> {
        if n < 0x80 {
            vec![n as u8]
        } else if n <= 0xFF {
            vec![0x81, n as u8]
        } else {
            vec![0x82, (n >> 8) as u8, n as u8]
        }
    }

    fn der(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend(der_len(content.len()));
        v.extend(content);
        v
    }

    /// A SEQUENCE built by concatenating already-encoded DER parts.
    fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut content = Vec::new();
        for part in parts {
            content.extend_from_slice(part);
        }
        der(0x30, &content)
    }

    /// Returns `(certificate DER, PKCS#8 private-key DER, SPKI SHA-256 pin)`.
    pub fn generate() -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .expect("generate P-256 keypair");
        let pkcs8: Vec<u8> = doc.as_ref().to_vec();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, &rng)
            .expect("load keypair");
        // 65-byte uncompressed point (0x04 || X || Y)
        let point: Vec<u8> = key.public_key().as_ref().to_vec();

        // SubjectPublicKeyInfo — the exact DER hashed into the pin.
        let alg = der_seq(&[der(0x06, EC_PUBLIC_KEY_OID), der(0x06, P256_OID)]);
        let mut bits = vec![0u8];
        bits.extend_from_slice(&point);
        let spki = der_seq(&[alg, der(0x03, &bits)]);
        let pin = {
            let d = ring::digest::digest(&ring::digest::SHA256, &spki);
            let mut b = [0u8; 32];
            b.copy_from_slice(d.as_ref());
            b
        };

        // Name: SEQUENCE { SET { SEQUENCE { OID cn, UTF8String "Laya Test" } } }
        let rdn = der_seq(&[der(0x06, CN_OID), der(0x0c, b"Laya Test")]);
        let name = der_seq(&[der(0x31, &rdn)]);

        // Validity window (GeneralizedTime, Zulu)
        let validity = der_seq(&[der(0x18, b"20200101000000Z"), der(0x18, b"20350101000000Z")]);

        // TBSCertificate (v3: explicit `version [0] INTEGER 2`, required by webpki)
        let sig_alg = der_seq(&[der(0x06, ECDSA_SHA256_OID)]);
        let version3 = der(0xA0, &[0x02, 0x01, 0x02]);
        let tbs = der_seq(&[
            version3,
            der(0x02, &[0u8, 1]), // serial = 1
            sig_alg.clone(),
            name.clone(),
            validity,
            name,
            spki,
        ]);

        // Sign the TBSCertificate (SHA-256 + ECDSA, ASN.1 DER signature)
        let sig = key.sign(&rng, &tbs).expect("sign TBSCertificate");

        // Certificate ::= SEQUENCE { tbs, sigAlg, BIT STRING signature }
        let mut sig_bits = vec![0u8];
        sig_bits.extend_from_slice(sig.as_ref());
        let cert = der_seq(&[tbs, sig_alg, der(0x03, &sig_bits)]);

        (cert, pkcs8, pin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_roundtrip() {
        let bytes = [0u8; 32];
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(parse_spki_sha256_hex(&hex).unwrap(), bytes);

        let mixed = [0xab; 32];
        let hex: String = mixed.iter().map(|b| format!("{b:02X}")).collect();
        assert_eq!(parse_spki_sha256_hex(&hex).unwrap(), mixed);
    }

    #[test]
    fn parse_hex_rejects_bad_input() {
        assert!(parse_spki_sha256_hex("abc").is_err(), "too short");
        assert!(parse_spki_sha256_hex(&"zz".repeat(32)).is_err(), "non-hex");
        assert!(parse_spki_sha256_hex(&"a".repeat(63)).is_err(), "63 chars");
        assert!(parse_spki_sha256_hex(&"a".repeat(65)).is_err(), "65 chars");
        // 64 chars but one non-hex pair
        let mut s = "a".repeat(64);
        s.pop();
        s.push('g');
        assert!(parse_spki_sha256_hex(&s).is_err(), "non-hex pair");
    }

    /// The verifier must ACCEPT a certificate whose SPKI hashes to the pin
    /// and REJECT any other — pinning is key-based, names are irrelevant.
    #[test]
    fn verifier_accepts_matching_pin_rejects_others() {
        let (cert, _pkcs8, pin) = testcert::generate();
        let cert_der = CertificateDer::from(cert);
        let name = ServerName::try_from("localhost").unwrap();

        let ok = SpkiPinnedVerifier::new(pin);
        assert!(
            ok.verify_server_cert(&cert_der, &[], &name, &[], UnixTime::now())
                .is_ok(),
            "a matching SPKI pin must be accepted"
        );

        let other = SpkiPinnedVerifier::new([0xff; 32]);
        let err = other
            .verify_server_cert(&cert_der, &[], &name, &[], UnixTime::now())
            .expect_err("a different pin must be rejected");
        assert!(
            err.to_string().contains("does not match"),
            "mismatch must be reported as a pin mismatch, got: {err}"
        );

        // A different key (hence a different SPKI) is a different pin:
        // two independently generated certificates can never share a pin.
        let (cert2, _pkcs82, pin2) = testcert::generate();
        assert_ne!(
            pin, pin2,
            "distinct P-256 keys must yield distinct SPKI pins"
        );
        let _ = cert2;
    }

    /// End-to-end handshake: a rustls **server** (TlsAcceptor, the same
    /// construction laya-tls-proxy uses) versus a **reqwest client** wired
    /// with `use_preconfigured_tls` + the pinned verifier. This proves the
    /// whole path — including the reqwest downcast of the preconfigured
    /// `ClientConfig` (a version mismatch would surface here as an
    /// "unknown TLS backend" at runtime, not at compile time).
    #[tokio::test]
    async fn handshake_accepts_pinned_key_and_rejects_other() {
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::server::TlsAcceptor;

        let (cert, pkcs8, pin) = testcert::generate();
        let cert_der = CertificateDer::from(cert);
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8));

        // `with_single_cert` also verifies key/cert SPKI match — our
        // hand-built cert must pass that check as well.
        let server_cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("server config with matching key/cert");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

        let server = tokio::spawn(async move {
            let mut done = 0u32;
            while done < 2 {
                let (tcp, _) = match listener.accept().await {
                    Ok(c) => c,
                    Err(_) => break,
                };
                match acceptor.accept(tcp).await {
                    Ok(mut stream) => {
                        let mut buf = vec![0u8; 8192];
                        let _ = stream.read(&mut buf).await;
                        let resp =
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";
                        let _ = stream.write_all(resp).await;
                        let _ = stream.flush().await;
                    }
                    Err(_) => {
                        // The bad-pin client aborts the handshake: expected.
                    }
                }
                done += 1;
            }
        });

        // Correct pin → handshake completes, 200 OK.
        let good = reqwest::Client::builder()
            .use_preconfigured_tls(pinned_client_config(pin))
            .build()
            .expect("client with pinned TLS must build");
        let res = good
            .get(format!("https://{addr}/"))
            .send()
            .await
            .expect("a pinned handshake must succeed");
        assert_eq!(res.status().as_u16(), 200);
        assert_eq!(res.text().await.unwrap(), "OK");

        // A foreign pin → the TLS handshake must FAIL (fail-closed).
        let bad = reqwest::Client::builder()
            .use_preconfigured_tls(pinned_client_config([0xff; 32]))
            .build()
            .expect("client with wrong pin must still build");
        let err = bad
            .get(format!("https://{addr}/"))
            .send()
            .await
            .expect_err("a foreign SPKI must be rejected");
        assert!(
            err.is_connect(),
            "a pin mismatch must surface as a connection-level error, got: {err}"
        );

        let _ = server.await;
    }
}
