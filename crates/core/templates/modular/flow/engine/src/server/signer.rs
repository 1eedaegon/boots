//! Signs what the app hands out and takes back: tokens, and links sent by mail.

use std::sync::Arc;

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

    fn mac(&self, what: &str, said: &str) -> Hmac<Sha256> {
        mac(&self.0, &[what.as_bytes(), b":", said.as_bytes()])
    }
}

#[cfg(test)]
mod tests {
    use super::Signer;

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
