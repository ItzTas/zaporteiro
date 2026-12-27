use argon2::{Argon2, PasswordVerifier};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::secret::Secret;

const NONCE_LEN: usize = 12;
const TOKEN_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("the encryption key is not valid base64 of 32 bytes")]
    InvalidKey,
    #[error("the sealed value could not be opened")]
    Open,
}

pub struct SecretBox {
    cipher: ChaCha20Poly1305,
}

impl SecretBox {
    pub fn new(key: &Secret) -> Result<Self, CryptoError> {
        let bytes = STANDARD
            .decode(key.expose())
            .map_err(|_| CryptoError::InvalidKey)?;
        let cipher =
            ChaCha20Poly1305::new_from_slice(&bytes).map_err(|_| CryptoError::InvalidKey)?;
        Ok(Self { cipher })
    }

    pub fn seal(&self, plain: &Secret) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        rand::fill(&mut nonce);
        let encrypted = self
            .cipher
            .encrypt(&Nonce::from(nonce), plain.expose().as_bytes())
            .expect("encrypting into a Vec cannot fail");
        [nonce.as_slice(), &encrypted].concat()
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Secret, CryptoError> {
        let (nonce, encrypted) = sealed
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(CryptoError::Open)?;
        let plain = self
            .cipher
            .decrypt(&Nonce::from(*nonce), encrypted)
            .map_err(|_| CryptoError::Open)?;
        let plain = String::from_utf8(plain).map_err(|_| CryptoError::Open)?;
        Ok(Secret::new(plain))
    }
}

pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub(crate) fn same_hash(one: &[u8; 32], other: &[u8; 32]) -> bool {
    one.ct_eq(other).into()
}

pub fn new_token() -> Secret {
    let mut bytes = [0u8; TOKEN_LEN];
    rand::fill(&mut bytes);
    Secret::new(URL_SAFE_NO_PAD.encode(bytes))
}

pub fn sign(secret: &Secret, body: &[u8]) -> String {
    hex::encode(mac(secret, body))
}

pub fn verify(secret: &Secret, body: &[u8], hex_sig: &str) -> bool {
    let Ok(signature) = hex::decode(hex_sig) else {
        return false;
    };
    mac(secret, body).ct_eq(&signature).into()
}

pub fn verify_password(hash: &Secret, password: &str) -> bool {
    Argon2::default()
        .verify_password(password.as_bytes(), hash.expose())
        .is_ok()
}

fn mac(secret: &Secret, body: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.expose().as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(body);
    mac.finalize().into_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use argon2::{Argon2, PasswordHasher};
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

    use super::*;

    fn secret_box() -> SecretBox {
        let key = Secret::new(STANDARD.encode([7u8; 32]));
        SecretBox::new(&key).unwrap()
    }

    #[test]
    fn new_rejects_a_key_that_is_not_32_bytes() {
        let key = Secret::new(STANDARD.encode([7u8; 16]));
        assert!(matches!(SecretBox::new(&key), Err(CryptoError::InvalidKey)));
        assert!(matches!(
            SecretBox::new(&Secret::new("not base64!".to_owned())),
            Err(CryptoError::InvalidKey)
        ));
    }

    #[test]
    fn seal_then_open_round_trips() {
        let secret_box = secret_box();
        let plain = Secret::new("provider-token".to_owned());

        let sealed = secret_box.seal(&plain);
        let again = secret_box.seal(&plain);

        assert_ne!(sealed, again);
        assert_eq!(secret_box.open(&sealed).unwrap().expose(), "provider-token");
    }

    #[test]
    fn open_rejects_tampered_bytes() {
        let secret_box = secret_box();
        let mut sealed = secret_box.seal(&Secret::new("provider-token".to_owned()));
        let last = sealed.len() - 1;
        sealed[last] ^= 1;

        assert!(matches!(secret_box.open(&sealed), Err(CryptoError::Open)));
        assert!(matches!(
            secret_box.open(&[1, 2, 3]),
            Err(CryptoError::Open)
        ));
    }

    #[test]
    fn hash_token_is_sha256() {
        assert_eq!(
            hex::encode(hash_token("abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn new_token_is_32_random_bytes_in_url_safe_base64() {
        let token = new_token();
        let other = new_token();

        let bytes = URL_SAFE_NO_PAD.decode(token.expose()).unwrap();
        assert_eq!(bytes.len(), 32);
        assert_ne!(token.expose(), other.expose());
    }

    #[test]
    fn verify_accepts_own_signature_and_rejects_other_secret() {
        let secret = Secret::new("signing-secret".to_owned());
        let other = Secret::new("other-secret".to_owned());
        let body = br#"{"event":"message"}"#;

        let signature = sign(&secret, body);

        assert!(verify(&secret, body, &signature));
        assert!(!verify(&other, body, &signature));
        assert!(!verify(&secret, b"{}", &signature));
        assert!(!verify(&secret, body, "not hex"));
    }

    #[test]
    fn verify_password_accepts_matching_argon2_hash() {
        let hash = Argon2::default()
            .hash_password_with_salt(b"correct horse", b"example-salt")
            .unwrap()
            .to_string();
        let hash = Secret::new(hash);

        assert!(hash.expose().starts_with("$argon2id$"));
        assert!(verify_password(&hash, "correct horse"));
        assert!(!verify_password(&hash, "wrong horse"));
        assert!(!verify_password(&Secret::new("not a hash".to_owned()), "x"));
    }
}
