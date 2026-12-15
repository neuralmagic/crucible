//! System OpenSSL 3 cryptographic boundary for Crucible binaries.
//!
//! All symmetric, digest, MAC, CSPRNG, JWT, and X.509 signing operations route through the
//! dynamically linked system `libcrypto.so.3` so RHEL FIPS mode enforces algorithm policy.

pub mod aead;
#[cfg(feature = "aws")]
pub mod aws;
pub mod fips;
#[cfg(feature = "gcp")]
pub mod gcp;
pub mod hmac;
#[cfg(feature = "jwt")]
pub mod jwt;
#[cfg(feature = "spiffe-mtls")]
pub mod spiffe_mtls;
#[cfg(feature = "tonic-mtls")]
pub mod tonic_mtls;
#[cfg(feature = "rcgen")]
pub mod x509;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("system CSPRNG failed: {0}")]
    Random(#[source] openssl::error::ErrorStack),
    #[error("AES-256-GCM key must be {expected} bytes, got {got}")]
    KeyLength { expected: usize, got: usize },
    #[error("AES-256-GCM operation failed: {0}")]
    Aead(#[source] openssl::error::ErrorStack),
    #[error("ciphertext is shorter than the {tag_len}-byte authentication tag")]
    CiphertextTooShort { tag_len: usize },
    #[error("HMAC-SHA256 operation failed: {0}")]
    Hmac(#[source] openssl::error::ErrorStack),
    #[error("OpenSSL FIPS self-test failed: {0}")]
    FipsSelfTest(String),
}

pub fn fill_random(buf: &mut [u8]) -> Result<(), CryptoError> {
    openssl::rand::rand_bytes(buf).map_err(CryptoError::Random)
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    openssl::sha::sha256(data)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && openssl::memcmp::eq(a, b)
}

#[cfg(test)]
mod tests {
    use crate::{constant_time_eq, fill_random, sha256};

    #[test]
    fn random_fills_distinct_buffers() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        fill_random(&mut a).unwrap();
        fill_random(&mut b).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn sha256_matches_standard_vector() {
        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn constant_time_eq_distinguishes_length_and_content() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
    }
}
