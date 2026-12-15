//! The ES256 key the controller signs its tokens with, and the key set it publishes.

use jsonwebtoken::jwk::{Jwk, JwkSet, PublicKeyUse, ThumbprintHash};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::Value;
use std::fmt;

const JTI_BYTES: usize = 16;
const KEY_VAR: &str = "CONTROLLER_AGENT_SIGNING_KEY";
pub(crate) const KEY_FILE_VAR: &str = "CONTROLLER_AGENT_SIGNING_KEY_FILE";
const PREVIOUS_KEY_FILE_VAR: &str = "CONTROLLER_AGENT_PREVIOUS_SIGNING_KEY_FILE";
pub(crate) const KEY_VARS: &[&str] = &[KEY_VAR, KEY_FILE_VAR, PREVIOUS_KEY_FILE_VAR];

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("reading {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("loading the agent signing key {path}: {source}")]
    Load {
        path: String,
        source: jsonwebtoken::errors::Error,
    },
}

/// The ES256 key minted tokens are signed with, and its public half as published.
pub struct SigningKey {
    kid: String,
    key: EncodingKey,
    public: Jwk,
}

impl SigningKey {
    /// A PKCS#8 P-256 private key. Its `kid` is the RFC 7638 thumbprint of the public key, so a
    /// rotated key gets a new `kid` without configuration.
    pub fn from_pem(pem: &[u8]) -> Result<Self, jsonwebtoken::errors::Error> {
        crucible_crypto::jwt::install_default();
        let key = EncodingKey::from_ec_pem(pem)?;
        let mut public = Jwk::from_encoding_key(&key, Algorithm::ES256)?;
        let kid = public.thumbprint(ThumbprintHash::SHA256)?;
        public.common.key_id = Some(kid.clone());
        public.common.public_key_use = Some(PublicKeyUse::Signature);
        Ok(Self { kid, key, public })
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    pub fn sign(&self, typ: &str, claims: &Value) -> Result<String, MintError> {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.kid.clone());
        header.typ = Some(typ.to_string());
        Ok(jsonwebtoken::encode(&header, claims, &self.key)?)
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("kid", &self.kid)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MintError {
    #[error("drawing random bytes for the token id failed")]
    Random,
    #[error("signing the access token: {0}")]
    Sign(#[from] jsonwebtoken::errors::Error),
}

#[derive(Debug)]
pub struct SigningKeys {
    pub current: SigningKey,
    pub previous: Option<SigningKey>,
}

impl SigningKeys {
    pub fn load(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, KeyError> {
        let get = |var: &str| get(var).filter(|v| !v.trim().is_empty());
        let parse = |path: String, pem: &[u8]| {
            SigningKey::from_pem(pem).map_err(|source| KeyError::Load { path, source })
        };
        let load = |path: String| match std::fs::read(&path) {
            Ok(pem) => parse(path, &pem),
            Err(source) => Err(KeyError::Read { path, source }),
        };
        let current = match (get(KEY_VAR), get(KEY_FILE_VAR)) {
            (Some(pem), _) => parse(KEY_VAR.to_string(), pem.as_bytes())?,
            (None, Some(path)) => load(path)?,
            (None, None) => return Ok(None),
        };
        let previous = get(PREVIOUS_KEY_FILE_VAR).map(load).transpose()?;
        Ok(Some(Self { current, previous }))
    }
}

pub(crate) fn published(current: &SigningKey, previous: Option<&SigningKey>) -> JwkSet {
    JwkSet {
        keys: std::iter::once(current)
            .chain(previous.filter(|k| k.kid != current.kid))
            .map(|k| k.public.clone())
            .collect(),
    }
}

/// A fresh random `jti`.
pub fn token_id() -> Result<String, MintError> {
    let mut jti = [0u8; JTI_BYTES];
    crucible_crypto::fill_random(&mut jti).map_err(|_| MintError::Random)?;
    Ok(crucible_contract::artifact::lower_hex(&jti))
}

#[cfg(test)]
mod tests {
    use crate::agent_auth::testing::EcKey;
    use crate::signing::*;

    #[test]
    fn the_kid_is_the_public_key_thumbprint_and_debug_hides_the_key() {
        let key = EcKey::generate();
        let a = SigningKey::from_pem(key.pem().as_bytes()).unwrap();
        let b = SigningKey::from_pem(key.pem().as_bytes()).unwrap();
        let other = SigningKey::from_pem(EcKey::generate().pem().as_bytes()).unwrap();
        assert_eq!(a.kid(), b.kid());
        assert_ne!(a.kid(), other.kid());
        assert_eq!(a.public.common.key_id.as_deref(), Some(a.kid()));
        assert_eq!(
            format!("{a:?}"),
            format!("SigningKey {{ kid: {:?}, .. }}", a.kid())
        );
        assert!(
            SigningKey::from_pem(b"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n")
                .is_err()
        );
    }
}
