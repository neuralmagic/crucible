//! OpenSSL FIPS mode status and startup self-test.

use crate::CryptoError;
use crate::aead::{KEY_LEN, NONCE_LEN, open_aes_256_gcm, seal_aes_256_gcm};
use crate::hmac::hmac_sha256;

pub fn enabled() -> bool {
    unsafe { openssl_sys::EVP_default_properties_is_fips_enabled(std::ptr::null_mut()) == 1 }
}

pub fn smoke_test() -> Result<(), CryptoError> {
    let mut key = [0u8; KEY_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    crate::fill_random(&mut key)?;
    crate::fill_random(&mut nonce)?;

    let sealed = seal_aes_256_gcm(&key, &nonce, b"fips-smoke", b"crucible")?;
    let opened = open_aes_256_gcm(&key, &nonce, b"fips-smoke", &sealed)?;
    if opened != b"crucible" {
        return Err(CryptoError::FipsSelfTest(
            "AES-256-GCM round-trip mismatch".to_string(),
        ));
    }

    let tag = hmac_sha256(&key, b"crucible")?;
    let digest = crate::sha256(&tag);
    if digest == [0u8; 32] {
        return Err(CryptoError::FipsSelfTest(
            "SHA-256 produced an all-zero digest".to_string(),
        ));
    }
    Ok(())
}

pub fn verify_fips_enabled() -> Result<(), CryptoError> {
    if !enabled() {
        return Err(CryptoError::FipsSelfTest(format!(
            "OpenSSL FIPS provider is not enabled (linked OpenSSL: {})",
            openssl::version::version()
        )));
    }
    smoke_test()
}

#[cfg(test)]
mod tests {
    use crate::fips::smoke_test;

    #[test]
    fn fips_smoke_test_passes_on_system_openssl() {
        smoke_test().unwrap();
    }
}
