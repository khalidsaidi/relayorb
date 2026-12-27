//! Keeps people's sign-ins to MCP servers unreadable in the ledger and its backups.

use anyhow::{ensure, Context, Result};
use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN},
    hkdf,
    rand::{SecureRandom, SystemRandom},
};
use serde::{de::DeserializeOwned, Serialize};

pub struct Vault(LessSafeKey);

impl Vault {
    /// Every gateway that has the same secret can read what the others wrote.
    pub fn new(secret: &str) -> Result<Self> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"relayorb mcp sign-ins v1");
        let key = salt
            .extract(secret.as_bytes())
            .expand(&[b"aes-256-gcm"], &AES_256_GCM)
            .map(UnboundKey::from)
            .ok()
            .context("could not derive a key")?;
        Ok(Self(LessSafeKey::new(key)))
    }

    /// `place` says where the secret belongs, so that it can't be read from anywhere else.
    pub fn seal(&self, place: &str, secret: &impl Serialize) -> Result<Vec<u8>> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .ok()
            .context("this system gives no random numbers")?;
        let mut sealed = serde_json::to_vec(secret)?;
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(place.as_bytes()),
                &mut sealed,
            )
            .ok()
            .context("could not encrypt a sign-in")?;
        Ok([&nonce[..], &sealed].concat())
    }

    pub fn open<T: DeserializeOwned>(&self, place: &str, sealed: &[u8]) -> Result<T> {
        ensure!(sealed.len() > NONCE_LEN, "a saved sign-in is damaged");
        let (nonce, sealed) = sealed.split_at(NONCE_LEN);
        let mut sealed = sealed.to_vec();
        let open = self
            .0
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce)
                    .ok()
                    .context("nonce")?,
                Aad::from(place.as_bytes()),
                &mut sealed,
            )
            .ok()
            .context("the secret that protects saved sign-ins has changed")?;
        Ok(serde_json::from_slice(open)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_secret_and_place_open_it() {
        let vault = Vault::new("one").unwrap();
        let sealed = vault.seal("github key:a", &"token").unwrap();
        assert!(!sealed.windows(5).any(|part| part == b"token"));
        let same = Vault::new("one").unwrap();
        assert_eq!(
            same.open::<String>("github key:a", &sealed).unwrap(),
            "token"
        );
        assert!(same.open::<String>("github key:b", &sealed).is_err());
        let other = Vault::new("two").unwrap();
        assert!(other.open::<String>("github key:a", &sealed).is_err());
    }
}
