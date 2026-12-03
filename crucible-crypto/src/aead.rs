//! AES-256-GCM authenticated encryption backed by system OpenSSL.

use crate::CryptoError;
use openssl::symm::{Cipher, decrypt_aead, encrypt_aead};

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;

pub fn seal_aes_256_gcm(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if key.len() != KEY_LEN {
        return Err(CryptoError::KeyLength {
            expected: KEY_LEN,
            got: key.len(),
        });
    }
    let mut tag = [0u8; TAG_LEN];
    let mut out = encrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(nonce),
        aad,
        plaintext,
        &mut tag,
    )
    .map_err(CryptoError::Aead)?;
    out.extend_from_slice(&tag);
    Ok(out)
}

pub fn open_aes_256_gcm(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if key.len() != KEY_LEN {
        return Err(CryptoError::KeyLength {
            expected: KEY_LEN,
            got: key.len(),
        });
    }
    if ciphertext_and_tag.len() < TAG_LEN {
        return Err(CryptoError::CiphertextTooShort { tag_len: TAG_LEN });
    }
    let split = ciphertext_and_tag.len() - TAG_LEN;
    let (ciphertext, tag) = ciphertext_and_tag.split_at(split);
    decrypt_aead(
        Cipher::aes_256_gcm(),
        key,
        Some(nonce),
        aad,
        ciphertext,
        tag,
    )
    .map_err(CryptoError::Aead)
}

#[cfg(test)]
mod tests {
    use crate::aead::{KEY_LEN, NONCE_LEN, open_aes_256_gcm, seal_aes_256_gcm};

    #[test]
    fn aes_256_gcm_round_trips_and_checks_aad() {
        let key = [0x11u8; KEY_LEN];
        let nonce = [0x22u8; NONCE_LEN];
        let sealed = seal_aes_256_gcm(&key, &nonce, b"aad", b"hello").unwrap();
        assert_eq!(
            open_aes_256_gcm(&key, &nonce, b"aad", &sealed).unwrap(),
            b"hello"
        );
        assert!(open_aes_256_gcm(&key, &nonce, b"other", &sealed).is_err());
    }
}
