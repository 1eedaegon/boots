//! Signs what the app hands out and takes back, such as tokens and links sent by mail,
//! and seals what nobody else is to read.

use std::sync::Arc;

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::signed::mac;

/// Holds the key of the app. What is signed as one thing is not taken as another.
#[derive(Clone)]
pub(super) struct Signer(Arc<[u8]>);

impl Signer {
    pub fn new(key: &[u8]) -> Self {
        Self(key.into())
    }

    pub fn signature(&self, what: &str, said: &str) -> String {
        super::base64url(&self.mac(what, said).finalize().into_bytes())
    }

    pub fn is_signature(&self, what: &str, said: &str, signature: &str) -> bool {
        URL_SAFE_NO_PAD.decode(signature).is_ok_and(|given| self.mac(what, said).verify_slice(&given).is_ok())
    }

    /// What `token` says before its signature, if that is ours.
    pub fn signed<'a>(&self, what: &str, token: &'a str) -> Option<&'a str> {
        let (said, signature) = token.rsplit_once('.')?;
        self.is_signature(what, said, signature).then_some(said)
    }

    /// `text` so that only this app reads it, and only as `what`.
    pub fn sealed(&self, what: &str, text: &str) -> Option<String> {
        let mut nonce = [0_u8; NONCE_LEN];
        getrandom::fill(&mut nonce).ok()?;
        let mut bytes = text.as_bytes().to_vec();
        let nonced = Nonce::assume_unique_for_key(nonce);
        self.cipher(what)?.seal_in_place_append_tag(nonced, Aad::empty(), &mut bytes).ok()?;
        Some(super::base64url(&[nonce.as_slice(), &bytes].concat()))
    }

    pub fn unsealed(&self, what: &str, sealed: &str) -> Option<String> {
        let bytes = URL_SAFE_NO_PAD.decode(sealed).ok()?;
        let (nonce, bytes) = bytes.split_at_checked(NONCE_LEN)?;
        let mut bytes = bytes.to_vec();
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let text = self.cipher(what)?.open_in_place(nonce, Aad::empty(), &mut bytes).ok()?;
        String::from_utf8(text.to_vec()).ok()
    }

    /// Each `what` has a key of its own, made from that of the app.
    fn cipher(&self, what: &str) -> Option<LessSafeKey> {
        let key = self.mac("sealed", what).finalize().into_bytes();
        Some(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).ok()?))
    }

    fn mac(&self, what: &str, said: &str) -> Hmac<Sha256> {
        mac(&self.0, &[what.as_bytes(), b":", said.as_bytes()])
    }
}

#[cfg(test)]
mod tests {
    use super::Signer;

    #[test]
    fn what_is_sealed_opens_only_as_what_it_was_and_with_the_same_key() {
        let signer = Signer::new(b"key");
        let sealed = signer.sealed("secret of acme", "hush").unwrap();
        assert!(!sealed.contains("hush") && sealed != signer.sealed("secret of acme", "hush").unwrap());
        assert_eq!(signer.unsealed("secret of acme", &sealed).as_deref(), Some("hush"));
        assert_eq!(signer.unsealed("secret of other", &sealed), None);
        assert_eq!(Signer::new(b"other").unsealed("secret of acme", &sealed), None);
        for odd in ["", "AAAA", &sealed[..sealed.len() - 2]] {
            assert_eq!(signer.unsealed("secret of acme", odd), None);
        }
    }

    #[test]
    fn what_is_signed_as_one_thing_is_not_taken_as_another() {
        let signer = Signer::new(b"key");
        let token = format!("ann.1.{}", signer.signature("reset", "ann.1"));
        assert_eq!(signer.signed("reset", &token), Some("ann.1"));
        assert_eq!(signer.signed("confirm", &token), None);
        assert_eq!(Signer::new(b"other").signed("reset", &token), None);
        assert_eq!(signer.signed("reset", &token.replace("ann.1", "ann.2")), None);
    }
}
