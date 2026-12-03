//! System OpenSSL 3 [`jsonwebtoken::crypto::CryptoProvider`].

use jsonwebtoken::crypto::{CryptoProvider, JwtSigner, JwtVerifier, KeyUtils};
use jsonwebtoken::errors::{self, Error, ErrorKind};
use jsonwebtoken::jwk::{EllipticCurve, ThumbprintHash};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, DecodingKeyKind, EncodingKey};
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey, EcPoint, PointConversionForm};
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{Id, PKey, Private, Public};
use openssl::rsa::{Padding, Rsa};
use openssl::sign::{RsaPssSaltlen, Signer, Verifier};
use signature::{Signer as SigSigner, Verifier as SigVerifier};

pub fn install_default() {
    let _ = DEFAULT_PROVIDER.install_default();
}

pub static DEFAULT_PROVIDER: CryptoProvider = CryptoProvider {
    signer_factory: new_signer,
    verifier_factory: new_verifier,
    key_utils: KeyUtils {
        rsa_pub_components_from_private_key,
        rsa_pub_components_from_public_key,
        ec_pub_components_from_private_key,
        ed_pub_components_from_private_key,
        compute_digest,
    },
};

fn sig_err<E: std::error::Error + Send + Sync + 'static>(err: E) -> signature::Error {
    signature::Error::from_source(err)
}

fn msg_err(msg: &'static str) -> signature::Error {
    signature::Error::from_source(std::io::Error::other(msg))
}

fn rsa_pub_components_from_private_key(der: &[u8]) -> errors::Result<(Vec<u8>, Vec<u8>)> {
    let pkey = parse_rsa_private(der)?;
    let rsa = pkey
        .rsa()
        .map_err(|e| ErrorKind::InvalidRsaKey(e.to_string()))?;
    Ok((rsa.n().to_vec(), rsa.e().to_vec()))
}

fn rsa_pub_components_from_public_key(der: &[u8]) -> errors::Result<(Vec<u8>, Vec<u8>)> {
    let rsa = parse_rsa_public(der)?;
    Ok((rsa.n().to_vec(), rsa.e().to_vec()))
}

fn ec_pub_components_from_private_key(
    der: &[u8],
    alg: Algorithm,
) -> errors::Result<(EllipticCurve, Vec<u8>, Vec<u8>)> {
    let (curve, coord_len) = match alg {
        Algorithm::ES256 => (EllipticCurve::P256, 32),
        Algorithm::ES384 => (EllipticCurve::P384, 48),
        _ => return Err(ErrorKind::InvalidEcdsaKey.into()),
    };
    let pkey = PKey::private_key_from_pkcs8(der)
        .or_else(|_| PKey::private_key_from_der(der))
        .map_err(|_| ErrorKind::InvalidEcdsaKey)?;
    let ec = pkey.ec_key().map_err(|_| ErrorKind::InvalidEcdsaKey)?;
    let mut ctx = BigNumContext::new().map_err(|_| ErrorKind::InvalidEcdsaKey)?;
    let bytes = ec
        .public_key()
        .to_bytes(ec.group(), PointConversionForm::UNCOMPRESSED, &mut ctx)
        .map_err(|_| ErrorKind::InvalidEcdsaKey)?;
    if bytes.len() != 1 + 2 * coord_len || bytes[0] != 4 {
        return Err(ErrorKind::InvalidEcdsaKey.into());
    }
    let (x, y) = bytes[1..].split_at(coord_len);
    Ok((curve, x.to_vec(), y.to_vec()))
}

fn ed_pub_components_from_private_key(
    der: &[u8],
    curve: &EllipticCurve,
) -> errors::Result<Vec<u8>> {
    match curve {
        EllipticCurve::Ed25519 => {
            let pkey = PKey::private_key_from_pkcs8(der)
                .or_else(|_| PKey::private_key_from_der(der))
                .map_err(|_| ErrorKind::InvalidEddsaKey)?;
            pkey.raw_public_key()
                .map_err(|_| ErrorKind::InvalidEddsaKey.into())
        }
        _ => Err(ErrorKind::InvalidAlgorithm.into()),
    }
}

fn compute_digest(data: &[u8], hash: ThumbprintHash) -> errors::Result<Vec<u8>> {
    let digest = match hash {
        ThumbprintHash::SHA256 => MessageDigest::sha256(),
        ThumbprintHash::SHA384 => MessageDigest::sha384(),
        ThumbprintHash::SHA512 => MessageDigest::sha512(),
        _ => return Err(ErrorKind::InvalidAlgorithm.into()),
    };
    openssl::hash::hash(digest, data)
        .map(|d| d.to_vec())
        .map_err(|_| ErrorKind::InvalidAlgorithm.into())
}

fn parse_rsa_private(der: &[u8]) -> errors::Result<PKey<Private>> {
    PKey::private_key_from_pkcs8(der)
        .or_else(|_| Rsa::private_key_from_der(der).and_then(PKey::from_rsa))
        .map_err(|e| ErrorKind::InvalidRsaKey(e.to_string()).into())
}

fn parse_rsa_public(der: &[u8]) -> errors::Result<Rsa<Public>> {
    Rsa::public_key_from_der_pkcs1(der)
        .or_else(|_| Rsa::public_key_from_der(der))
        .map_err(|e| ErrorKind::InvalidRsaKey(e.to_string()).into())
}

fn new_signer(algorithm: &Algorithm, key: &EncodingKey) -> Result<Box<dyn JwtSigner>, Error> {
    match algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            Ok(Box::new(HmacSigner::new(*algorithm, key)?))
        }
        Algorithm::ES256 | Algorithm::ES384 => Ok(Box::new(EcSigner::new(*algorithm, key)?)),
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => Ok(Box::new(RsaSigner::new(*algorithm, key)?)),
        Algorithm::EdDSA => Ok(Box::new(EdSigner::new(key)?)),
        _ => Err(ErrorKind::InvalidAlgorithm.into()),
    }
}

fn new_verifier(algorithm: &Algorithm, key: &DecodingKey) -> Result<Box<dyn JwtVerifier>, Error> {
    match algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            Ok(Box::new(HmacVerifier::new(*algorithm, key)?))
        }
        Algorithm::ES256 | Algorithm::ES384 => Ok(Box::new(EcVerifier::new(*algorithm, key)?)),
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => Ok(Box::new(RsaVerifier::new(*algorithm, key)?)),
        Algorithm::EdDSA => Ok(Box::new(EdVerifier::new(key)?)),
        _ => Err(ErrorKind::InvalidAlgorithm.into()),
    }
}

fn digest_for(alg: Algorithm) -> MessageDigest {
    match alg {
        Algorithm::HS256 | Algorithm::ES256 | Algorithm::RS256 | Algorithm::PS256 => {
            MessageDigest::sha256()
        }
        Algorithm::HS384 | Algorithm::ES384 | Algorithm::RS384 | Algorithm::PS384 => {
            MessageDigest::sha384()
        }
        _ => MessageDigest::sha512(),
    }
}

struct HmacSigner {
    alg: Algorithm,
    key: PKey<Private>,
}

impl HmacSigner {
    fn new(alg: Algorithm, key: &EncodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Hmac {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let pkey = PKey::hmac(key.as_bytes()).map_err(|_| ErrorKind::InvalidKeyFormat)?;
        Ok(Self { alg, key: pkey })
    }
}

impl SigSigner<Vec<u8>> for HmacSigner {
    fn try_sign(&self, msg: &[u8]) -> Result<Vec<u8>, signature::Error> {
        let mut signer = Signer::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        signer.update(msg).map_err(sig_err)?;
        signer.sign_to_vec().map_err(sig_err)
    }
}

impl JwtSigner for HmacSigner {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

struct HmacVerifier {
    alg: Algorithm,
    key: PKey<Private>,
}

impl HmacVerifier {
    fn new(alg: Algorithm, key: &DecodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Hmac {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let pkey = PKey::hmac(key.try_get_as_bytes()?).map_err(|_| ErrorKind::InvalidKeyFormat)?;
        Ok(Self { alg, key: pkey })
    }
}

impl SigVerifier<Vec<u8>> for HmacVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> Result<(), signature::Error> {
        let mut signer = Signer::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        signer.update(msg).map_err(sig_err)?;
        let expected = signer.sign_to_vec().map_err(sig_err)?;
        if crate::constant_time_eq(&expected, signature) {
            Ok(())
        } else {
            Err(msg_err("HMAC signature mismatch"))
        }
    }
}

impl JwtVerifier for HmacVerifier {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

struct EcSigner {
    alg: Algorithm,
    coord_len: i32,
    key: PKey<Private>,
}

impl EcSigner {
    fn new(alg: Algorithm, key: &EncodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Ec {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let coord_len = match alg {
            Algorithm::ES256 => 32,
            Algorithm::ES384 => 48,
            _ => return Err(ErrorKind::InvalidAlgorithm.into()),
        };
        let pkey = PKey::private_key_from_pkcs8(key.as_bytes())
            .or_else(|_| PKey::private_key_from_der(key.as_bytes()))
            .map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        Ok(Self {
            alg,
            coord_len,
            key: pkey,
        })
    }
}

impl SigSigner<Vec<u8>> for EcSigner {
    fn try_sign(&self, msg: &[u8]) -> Result<Vec<u8>, signature::Error> {
        let mut signer = Signer::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        signer.update(msg).map_err(sig_err)?;
        let der = signer.sign_to_vec().map_err(sig_err)?;
        let sig = EcdsaSig::from_der(&der).map_err(sig_err)?;
        let mut raw = sig.r().to_vec_padded(self.coord_len).map_err(sig_err)?;
        raw.extend_from_slice(&sig.s().to_vec_padded(self.coord_len).map_err(sig_err)?);
        Ok(raw)
    }
}

impl JwtSigner for EcSigner {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

struct EcVerifier {
    alg: Algorithm,
    coord_len: usize,
    key: PKey<Public>,
}

impl EcVerifier {
    fn new(alg: Algorithm, key: &DecodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Ec {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let (nid, coord_len) = match alg {
            Algorithm::ES256 => (Nid::X9_62_PRIME256V1, 32),
            Algorithm::ES384 => (Nid::SECP384R1, 48),
            _ => return Err(ErrorKind::InvalidAlgorithm.into()),
        };
        let bytes = key.try_get_as_bytes()?;
        let group = EcGroup::from_curve_name(nid).map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        let mut ctx = BigNumContext::new().map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        let point =
            EcPoint::from_bytes(&group, bytes, &mut ctx).map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        let ec = EcKey::from_public_key(&group, &point).map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        let pkey = PKey::from_ec_key(ec).map_err(|_| ErrorKind::InvalidEcdsaKey)?;
        Ok(Self {
            alg,
            coord_len,
            key: pkey,
        })
    }
}

impl SigVerifier<Vec<u8>> for EcVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> Result<(), signature::Error> {
        if signature.len() != self.coord_len * 2 {
            return Err(msg_err("invalid ECDSA signature length"));
        }
        let (r_bytes, s_bytes) = signature.split_at(self.coord_len);
        let r = BigNum::from_slice(r_bytes).map_err(sig_err)?;
        let s = BigNum::from_slice(s_bytes).map_err(sig_err)?;
        let der = EcdsaSig::from_private_components(r, s)
            .map_err(sig_err)?
            .to_der()
            .map_err(sig_err)?;
        let mut verifier = Verifier::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        if verifier.verify_oneshot(&der, msg).map_err(sig_err)? {
            Ok(())
        } else {
            Err(msg_err("ECDSA signature verification failed"))
        }
    }
}

impl JwtVerifier for EcVerifier {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

fn is_pss(alg: Algorithm) -> bool {
    matches!(alg, Algorithm::PS256 | Algorithm::PS384 | Algorithm::PS512)
}

struct RsaSigner {
    alg: Algorithm,
    key: PKey<Private>,
}

impl RsaSigner {
    fn new(alg: Algorithm, key: &EncodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Rsa {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let pkey = parse_rsa_private(key.as_bytes())?;
        Ok(Self { alg, key: pkey })
    }
}

impl SigSigner<Vec<u8>> for RsaSigner {
    fn try_sign(&self, msg: &[u8]) -> Result<Vec<u8>, signature::Error> {
        let mut signer = Signer::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        if is_pss(self.alg) {
            signer
                .set_rsa_padding(Padding::PKCS1_PSS)
                .map_err(sig_err)?;
            signer
                .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                .map_err(sig_err)?;
        }
        signer.update(msg).map_err(sig_err)?;
        signer.sign_to_vec().map_err(sig_err)
    }
}

impl JwtSigner for RsaSigner {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

struct RsaVerifier {
    alg: Algorithm,
    key: PKey<Public>,
}

impl RsaVerifier {
    fn new(alg: Algorithm, key: &DecodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Rsa {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let rsa = match key.kind() {
            DecodingKeyKind::SecretOrDer(bytes) => parse_rsa_public(bytes)?,
            DecodingKeyKind::RsaModulusExponent { n, e } => {
                let n = BigNum::from_slice(n)
                    .map_err(|err| ErrorKind::InvalidRsaKey(err.to_string()))?;
                let e = BigNum::from_slice(e)
                    .map_err(|err| ErrorKind::InvalidRsaKey(err.to_string()))?;
                Rsa::from_public_components(n, e)
                    .map_err(|err| ErrorKind::InvalidRsaKey(err.to_string()))?
            }
        };
        let pkey = PKey::from_rsa(rsa).map_err(|err| ErrorKind::InvalidRsaKey(err.to_string()))?;
        Ok(Self { alg, key: pkey })
    }
}

impl SigVerifier<Vec<u8>> for RsaVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> Result<(), signature::Error> {
        let mut verifier = Verifier::new(digest_for(self.alg), &self.key).map_err(sig_err)?;
        if is_pss(self.alg) {
            verifier
                .set_rsa_padding(Padding::PKCS1_PSS)
                .map_err(sig_err)?;
            verifier
                .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                .map_err(sig_err)?;
        }
        if verifier.verify_oneshot(signature, msg).map_err(sig_err)? {
            Ok(())
        } else {
            Err(msg_err("RSA signature verification failed"))
        }
    }
}

impl JwtVerifier for RsaVerifier {
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}

struct EdSigner(PKey<Private>);

impl EdSigner {
    fn new(key: &EncodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Ed {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let pkey = PKey::private_key_from_pkcs8(key.as_bytes())
            .or_else(|_| PKey::private_key_from_der(key.as_bytes()))
            .map_err(|_| ErrorKind::InvalidEddsaKey)?;
        Ok(Self(pkey))
    }
}

impl SigSigner<Vec<u8>> for EdSigner {
    fn try_sign(&self, msg: &[u8]) -> Result<Vec<u8>, signature::Error> {
        let mut signer = Signer::new_without_digest(&self.0).map_err(sig_err)?;
        signer.sign_oneshot_to_vec(msg).map_err(sig_err)
    }
}

impl JwtSigner for EdSigner {
    fn algorithm(&self) -> Algorithm {
        Algorithm::EdDSA
    }
}

struct EdVerifier(PKey<Public>);

impl EdVerifier {
    fn new(key: &DecodingKey) -> errors::Result<Self> {
        if key.family() != AlgorithmFamily::Ed {
            return Err(ErrorKind::InvalidKeyFormat.into());
        }
        let pkey = PKey::public_key_from_raw_bytes(key.try_get_as_bytes()?, Id::ED25519)
            .map_err(|_| ErrorKind::InvalidEddsaKey)?;
        Ok(Self(pkey))
    }
}

impl SigVerifier<Vec<u8>> for EdVerifier {
    fn verify(&self, msg: &[u8], signature: &Vec<u8>) -> Result<(), signature::Error> {
        let mut verifier = Verifier::new_without_digest(&self.0).map_err(sig_err)?;
        if verifier.verify_oneshot(signature, msg).map_err(sig_err)? {
            Ok(())
        } else {
            Err(msg_err("EdDSA signature verification failed"))
        }
    }
}

impl JwtVerifier for EdVerifier {
    fn algorithm(&self) -> Algorithm {
        Algorithm::EdDSA
    }
}

#[cfg(test)]
mod tests {
    use crate::jwt::install_default;
    use jsonwebtoken::jwk::{Jwk, ThumbprintHash};
    use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
    use openssl::ec::{EcGroup, EcKey};
    use openssl::nid::Nid;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
    struct Claims {
        sub: String,
        exp: usize,
    }

    fn sample_claims() -> Claims {
        Claims {
            sub: "crucible".to_string(),
            exp: 4_102_444_800,
        }
    }

    #[test]
    fn es256_sign_verify_and_jwk_thumbprint_round_trip() {
        install_default();
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let ec = EcKey::generate(&group).unwrap();
        let pkey = PKey::from_ec_key(ec).unwrap();
        let pem = pkey.private_key_to_pem_pkcs8().unwrap();

        let enc = EncodingKey::from_ec_pem(&pem).unwrap();
        let jwk = Jwk::from_encoding_key(&enc, Algorithm::ES256).unwrap();
        let thumbprint = jwk.thumbprint(ThumbprintHash::SHA256).unwrap();
        assert!(!thumbprint.is_empty());

        let token = encode(&Header::new(Algorithm::ES256), &sample_claims(), &enc).unwrap();
        let dec = DecodingKey::from_jwk(&jwk).unwrap();
        let decoded = decode::<Claims>(&token, &dec, &Validation::new(Algorithm::ES256)).unwrap();
        assert_eq!(decoded.claims, sample_claims());
    }

    #[test]
    fn rs256_and_hs256_sign_and_verify_round_trip() {
        install_default();
        let rsa = Rsa::generate(2048).unwrap();
        let pkey = PKey::from_rsa(rsa).unwrap();
        let priv_pem = pkey.private_key_to_pem_pkcs8().unwrap();
        let pub_pem = pkey.public_key_to_pem().unwrap();

        let enc = EncodingKey::from_rsa_pem(&priv_pem).unwrap();
        let dec = DecodingKey::from_rsa_pem(&pub_pem).unwrap();
        let token = encode(&Header::new(Algorithm::RS256), &sample_claims(), &enc).unwrap();
        let decoded = decode::<Claims>(&token, &dec, &Validation::new(Algorithm::RS256)).unwrap();
        assert_eq!(decoded.claims, sample_claims());

        let hs_enc = EncodingKey::from_secret(b"top-secret-key-material-32-bytes!");
        let hs_dec = DecodingKey::from_secret(b"top-secret-key-material-32-bytes!");
        let hs_token = encode(&Header::new(Algorithm::HS256), &sample_claims(), &hs_enc).unwrap();
        let hs_decoded =
            decode::<Claims>(&hs_token, &hs_dec, &Validation::new(Algorithm::HS256)).unwrap();
        assert_eq!(hs_decoded.claims, sample_claims());
    }
}
