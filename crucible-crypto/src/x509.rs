//! OpenSSL-backed P-256 [`rcgen::SigningKey`] for X.509 certificate minting without `ring` or
//! `aws-lc-rs`.

use openssl::bn::BigNumContext;
use openssl::ec::{EcGroup, EcKey, PointConversionForm};
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::sign::Signer;
use rcgen::{
    PKCS_ECDSA_P256_SHA256, PKCS_ECDSA_P384_SHA384, PublicKeyData, SerialNumber,
    SignatureAlgorithm, SigningKey,
};

/// A freshly generated ECDSA P-256 key pair backed by system OpenSSL.
pub struct OpenSslP256KeyPair {
    pkey: PKey<Private>,
    public_uncompressed: Vec<u8>,
}

impl OpenSslP256KeyPair {
    pub fn generate() -> Result<Self, rcgen::Error> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let ec = EcKey::generate(&group).map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let mut ctx = BigNumContext::new().map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let public_uncompressed = ec
            .public_key()
            .to_bytes(&group, PointConversionForm::UNCOMPRESSED, &mut ctx)
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let pkey = PKey::from_ec_key(ec).map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        Ok(Self {
            pkey,
            public_uncompressed,
        })
    }

    pub fn serialize_pem(&self) -> Result<String, rcgen::Error> {
        let bytes = self
            .pkey
            .private_key_to_pem_pkcs8()
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        String::from_utf8(bytes).map_err(|_| rcgen::Error::KeyGenerationUnavailable)
    }

    pub fn serialize_der(&self) -> Result<Vec<u8>, rcgen::Error> {
        self.pkey
            .private_key_to_pkcs8()
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)
    }

    pub fn as_pkey(&self) -> &PKey<Private> {
        &self.pkey
    }
}

impl PublicKeyData for OpenSslP256KeyPair {
    fn der_bytes(&self) -> &[u8] {
        &self.public_uncompressed
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}

impl SigningKey for OpenSslP256KeyPair {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut signer = Signer::new(MessageDigest::sha256(), &self.pkey)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        signer
            .update(msg)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        signer
            .sign_to_vec()
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

/// A freshly generated ECDSA P-384 key pair backed by system OpenSSL, used for private PKI
/// (run gateway mTLS and `crucible-git` MITM CAs/leaves) to avoid 256-bit ECC anchors.
pub struct OpenSslP384KeyPair {
    pkey: PKey<Private>,
    public_uncompressed: Vec<u8>,
}

impl OpenSslP384KeyPair {
    pub fn generate() -> Result<Self, rcgen::Error> {
        let group = EcGroup::from_curve_name(Nid::SECP384R1)
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let ec = EcKey::generate(&group).map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let mut ctx = BigNumContext::new().map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let public_uncompressed = ec
            .public_key()
            .to_bytes(&group, PointConversionForm::UNCOMPRESSED, &mut ctx)
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        let pkey = PKey::from_ec_key(ec).map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        Ok(Self {
            pkey,
            public_uncompressed,
        })
    }

    pub fn serialize_pem(&self) -> Result<String, rcgen::Error> {
        let bytes = self
            .pkey
            .private_key_to_pem_pkcs8()
            .map_err(|_| rcgen::Error::KeyGenerationUnavailable)?;
        String::from_utf8(bytes).map_err(|_| rcgen::Error::KeyGenerationUnavailable)
    }

    pub fn as_pkey(&self) -> &PKey<Private> {
        &self.pkey
    }
}

impl PublicKeyData for OpenSslP384KeyPair {
    fn der_bytes(&self) -> &[u8] {
        &self.public_uncompressed
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P384_SHA384
    }
}

impl SigningKey for OpenSslP384KeyPair {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut signer = Signer::new(MessageDigest::sha384(), &self.pkey)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        signer
            .update(msg)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        signer
            .sign_to_vec()
            .map_err(|_| rcgen::Error::RemoteKeyError)
    }
}

pub fn random_serial_number() -> Result<SerialNumber, rcgen::Error> {
    let mut bytes = [0u8; 16];
    crate::fill_random(&mut bytes).map_err(|_| rcgen::Error::RemoteKeyError)?;
    bytes[0] &= 0x7f;
    bytes[0] |= 0x01;
    Ok(SerialNumber::from_slice(&bytes))
}

#[cfg(test)]
mod tests {
    use crate::x509::{OpenSslP256KeyPair, OpenSslP384KeyPair, random_serial_number};
    use openssl::x509::X509;
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa};

    #[test]
    fn openssl_p256_key_pair_mints_ca_and_leaf_verified_by_openssl() {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca_params.serial_number = Some(random_serial_number().unwrap());
        let ca_key = OpenSslP256KeyPair::generate().unwrap();
        let ca = CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();

        let mut leaf_params = CertificateParams::new(vec!["example.internal".to_string()]).unwrap();
        leaf_params.serial_number = Some(random_serial_number().unwrap());
        let leaf_key = OpenSslP256KeyPair::generate().unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &ca).unwrap();

        let ca_x509 = X509::from_pem(ca.pem().as_bytes()).unwrap();
        let leaf_x509 = X509::from_pem(leaf.pem().as_bytes()).unwrap();
        let ca_pub = ca_x509.public_key().unwrap();
        assert!(leaf_x509.verify(&ca_pub).unwrap());
    }

    #[test]
    fn openssl_p384_key_pair_mints_ca_and_leaf_verified_by_openssl() {
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        ca_params.serial_number = Some(random_serial_number().unwrap());
        let ca_key = OpenSslP384KeyPair::generate().unwrap();
        let ca = CertifiedIssuer::self_signed(ca_params, ca_key).unwrap();

        let mut leaf_params = CertificateParams::new(vec!["api.github.com".to_string()]).unwrap();
        leaf_params.serial_number = Some(random_serial_number().unwrap());
        let leaf_key = OpenSslP384KeyPair::generate().unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &ca).unwrap();

        let ca_x509 = X509::from_pem(ca.pem().as_bytes()).unwrap();
        let leaf_x509 = X509::from_pem(leaf.pem().as_bytes()).unwrap();
        let ca_pub = ca_x509.public_key().unwrap();
        assert!(leaf_x509.verify(&ca_pub).unwrap());
    }
}
