//! OpenSSL-backed P-256 [`rcgen::SigningKey`] for X.509 certificate minting without `ring` or
//! `aws-lc-rs`.

use foreign_types::ForeignType;
use openssl::asn1::{Asn1Integer, Asn1Time};
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey, PointConversionForm};
use openssl::error::ErrorStack;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::sign::Signer;
use openssl::x509::extension::{
    BasicConstraints as X509BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName,
};
use openssl::x509::{X509, X509Builder, X509NameBuilder};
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
    /// The P-384 key a PKCS#8 PEM [`Self::serialize_pem`] produced holds.
    pub fn from_pem(pem: &str) -> Result<Self, rcgen::Error> {
        let ec = PKey::private_key_from_pem(pem.as_bytes())
            .and_then(|pkey| pkey.ec_key())
            .map_err(|_| rcgen::Error::CouldNotParseKeyPair)?;
        if ec.group().curve_name() != Some(Nid::SECP384R1) {
            return Err(rcgen::Error::CouldNotParseKeyPair);
        }
        let mut ctx = BigNumContext::new().map_err(|_| rcgen::Error::CouldNotParseKeyPair)?;
        let public_uncompressed = ec
            .public_key()
            .to_bytes(ec.group(), PointConversionForm::UNCOMPRESSED, &mut ctx)
            .map_err(|_| rcgen::Error::CouldNotParseKeyPair)?;
        let pkey = PKey::from_ec_key(ec).map_err(|_| rcgen::Error::CouldNotParseKeyPair)?;
        Ok(Self {
            pkey,
            public_uncompressed,
        })
    }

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

fn random_x509_serial() -> Result<Asn1Integer, ErrorStack> {
    let mut bytes = [0u8; 16];
    openssl::rand::rand_bytes(&mut bytes)?;
    bytes[0] &= 0x7f;
    bytes[0] |= 0x01;
    let bn = BigNum::from_slice(&bytes)?;
    bn.to_asn1_integer()
}

fn generate_ml_dsa_65_key() -> Result<Option<PKey<Private>>, ErrorStack> {
    struct CtxGuard(*mut openssl_sys::EVP_PKEY_CTX);
    impl Drop for CtxGuard {
        fn drop(&mut self) {
            unsafe { openssl_sys::EVP_PKEY_CTX_free(self.0) };
        }
    }
    unsafe {
        let ctx = openssl_sys::EVP_PKEY_CTX_new_from_name(
            std::ptr::null_mut(),
            c"ML-DSA-65".as_ptr(),
            std::ptr::null_mut(),
        );
        if ctx.is_null() {
            let _ = ErrorStack::get();
            return Ok(None);
        }
        let _guard = CtxGuard(ctx);
        if openssl_sys::EVP_PKEY_keygen_init(ctx) <= 0 {
            return Err(ErrorStack::get());
        }
        let mut raw: *mut openssl_sys::EVP_PKEY = std::ptr::null_mut();
        if openssl_sys::EVP_PKEY_keygen(ctx, &mut raw) <= 0 || raw.is_null() {
            return Err(ErrorStack::get());
        }
        Ok(Some(PKey::from_ptr(raw)))
    }
}

fn sign_x509_pure(cert: &mut X509, key: &PKey<Private>) -> Result<(), ErrorStack> {
    unsafe {
        let ret = openssl_sys::X509_sign(cert.as_ptr(), key.as_ptr(), std::ptr::null());
        if ret <= 0 {
            return Err(ErrorStack::get());
        }
    }
    Ok(())
}

/// An ML-DSA-65 certificate authority backed by OpenSSL 3.5+ native post-quantum X.509 signing.
pub struct MlDsaCa {
    cert: X509,
    key: PKey<Private>,
}

impl MlDsaCa {
    pub fn generate(common_name: &str) -> Result<Option<Self>, ErrorStack> {
        let Some(key) = generate_ml_dsa_65_key()? else {
            return Ok(None);
        };
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_nid(Nid::COMMONNAME, common_name)?;
        let name = name.build();

        let mut builder = X509Builder::new()?;
        builder.set_version(2)?;
        let serial = random_x509_serial()?;
        builder.set_serial_number(&serial)?;
        builder.set_subject_name(&name)?;
        builder.set_issuer_name(&name)?;
        builder.set_pubkey(&key)?;
        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(365)?;
        builder.set_not_before(&not_before)?;
        builder.set_not_after(&not_after)?;
        builder.append_extension(
            X509BasicConstraints::new()
                .critical()
                .ca()
                .pathlen(0)
                .build()?,
        )?;
        builder.append_extension(
            KeyUsage::new()
                .critical()
                .key_cert_sign()
                .crl_sign()
                .build()?,
        )?;

        let mut cert = builder.build();
        sign_x509_pure(&mut cert, &key)?;
        Ok(Some(Self { cert, key }))
    }

    pub fn cert(&self) -> &X509 {
        &self.cert
    }

    pub fn pem(&self) -> Result<String, ErrorStack> {
        let bytes = self.cert.to_pem()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub fn mint_server_leaf(&self, host: &str) -> Result<(X509, PKey<Private>), ErrorStack> {
        let key = generate_ml_dsa_65_key()?.ok_or_else(ErrorStack::get)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_nid(Nid::COMMONNAME, host)?;
        let name = name.build();

        let mut builder = X509Builder::new()?;
        builder.set_version(2)?;
        let serial = random_x509_serial()?;
        builder.set_serial_number(&serial)?;
        builder.set_subject_name(&name)?;
        builder.set_issuer_name(self.cert.subject_name())?;
        builder.set_pubkey(&key)?;
        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(365)?;
        builder.set_not_before(&not_before)?;
        builder.set_not_after(&not_after)?;
        builder.append_extension(X509BasicConstraints::new().critical().build()?)?;
        builder.append_extension(KeyUsage::new().critical().digital_signature().build()?)?;
        builder.append_extension(ExtendedKeyUsage::new().server_auth().build()?)?;
        let san = SubjectAlternativeName::new()
            .dns(host)
            .build(&builder.x509v3_context(Some(&self.cert), None))?;
        builder.append_extension(san)?;

        let mut cert = builder.build();
        sign_x509_pure(&mut cert, &self.key)?;
        Ok((cert, key))
    }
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

    #[test]
    fn ml_dsa_65_ca_mints_and_verifies_leaf_when_openssl_supports_it() {
        let Some(ca) = crate::x509::MlDsaCa::generate("test ml-dsa CA").unwrap() else {
            return;
        };
        let (leaf, _key) = ca.mint_server_leaf("api.github.com").unwrap();
        let ca_pub = ca.cert().public_key().unwrap();
        assert!(leaf.verify(&ca_pub).unwrap());
        let sig_nid = leaf.signature_algorithm().object().nid();
        let sig_name = sig_nid.short_name().unwrap_or("");
        assert!(
            sig_name.to_ascii_lowercase().contains("ml-dsa-65"),
            "unexpected signature algorithm: {sig_name}"
        );
    }
}
