//! HMAC-SHA256 backed by system OpenSSL.

use crate::CryptoError;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<[u8; 32], CryptoError> {
    let pkey = PKey::hmac(key).map_err(CryptoError::Hmac)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey).map_err(CryptoError::Hmac)?;
    signer.update(data).map_err(CryptoError::Hmac)?;
    let tag = signer.sign_to_vec().map_err(CryptoError::Hmac)?;
    let mut out = [0u8; 32];
    if tag.len() != out.len() {
        return Err(CryptoError::FipsSelfTest(format!(
            "unexpected HMAC-SHA256 tag length {}",
            tag.len()
        )));
    }
    out.copy_from_slice(&tag);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::hmac::hmac_sha256;

    #[test]
    fn hmac_sha256_matches_rfc_4231_case_2() {
        let tag = hmac_sha256(b"Jefe", b"what do ya want for nothing?").unwrap();
        let hex: String = tag.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }
}
