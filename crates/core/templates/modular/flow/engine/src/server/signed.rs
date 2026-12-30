//! Whether something was signed by who holds the secret.

use axum::http::HeaderMap;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::app::Signed;
use crate::engine::{Fallible, Fault};

/// How old what is signed may be, in seconds, so that it is not sent again later.
const OLDEST: i64 = 300;
/// How many signatures of one request are looked at.
const MOST_SIGNATURES: usize = 8;

pub(super) fn mac(key: &[u8], message: &[&[u8]]) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("a key of any length does");
    for part in message {
        mac.update(part);
    }
    mac
}

impl Signed {
    fn variable(&self) -> &'static str {
        match self {
            Self::Standard(name) | Self::Stripe(name) | Self::Paddle(name) => name,
        }
    }

    /// Turns away what is not signed with a secret the environment holds; there
    /// may be several, separated by spaces, while one takes over from another.
    pub(super) fn check(&self, headers: &HeaderMap, body: &[u8], now_ms: i64) -> Fallible<()> {
        let secrets = super::var(self.variable()).ok_or_else(|| {
            tracing::error!("{} is not set, so nothing signed with it is taken", self.variable());
            Fault::new(503, "this is not set up")
        })?;
        self.check_with(&secrets, headers, body, now_ms)
    }

    pub(super) fn check_with(&self, secrets: &str, headers: &HeaderMap, body: &[u8], now_ms: i64) -> Fallible<()> {
        let refused = || Fault::new(401, "the signature is not right");
        let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).unwrap_or("");
        let (time, signatures, prefix) = match self {
            Self::Standard(_) => {
                let time = header("webhook-timestamp");
                let given = header("webhook-signature").split(' ').filter_map(|one| one.strip_prefix("v1,"));
                let given = given.filter_map(|one| STANDARD.decode(one).ok()).collect::<Vec<_>>();
                (time, given, format!("{}.{time}.", header("webhook-id")))
            }
            Self::Stripe(_) => {
                let (time, given) = pairs(header("stripe-signature"), ',', "t", "v1");
                (time, given, format!("{time}."))
            }
            Self::Paddle(_) => {
                let (time, given) = pairs(header("paddle-signature"), ';', "ts", "h1");
                (time, given, format!("{time}:"))
            }
        };
        let sent: i64 = time.parse().map_err(|_| refused())?;
        if (now_ms / 1_000).saturating_sub(sent).saturating_abs() > OLDEST {
            return Err(refused());
        }
        let right = secrets.split_whitespace().any(|secret| {
            let key = match self {
                Self::Standard(_) => match STANDARD.decode(secret.strip_prefix("whsec_").unwrap_or(secret)) {
                    Ok(key) => key,
                    Err(_) => return false,
                },
                _ => secret.as_bytes().to_vec(),
            };
            signatures
                .iter()
                .take(MOST_SIGNATURES)
                .any(|given| mac(&key, &[prefix.as_bytes(), body]).verify_slice(given).is_ok())
        });
        if right { Ok(()) } else { Err(refused()) }
    }
}

/// The time and the signatures of a header such as `t=1,v1=ab,v1=cd`.
fn pairs<'a>(header: &'a str, between: char, time: &str, signature: &str) -> (&'a str, Vec<Vec<u8>>) {
    let given = |wanted: &str| {
        let wanted = wanted.to_owned();
        header.split(between).filter_map(move |pair| {
            let (name, value) = pair.trim().split_once('=')?;
            (name == wanted).then_some(value)
        })
    };
    (given(time).next().unwrap_or(""), given(signature).filter_map(unhex).collect())
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::app::{App, WebhookEvent};
    use crate::cx::{Cx, Reply};
    use crate::server::Tester;

    const NOW_MS: i64 = 1_700_000_000_000;
    const BODY: &[u8] = br#"{"ok":true}"#;

    fn headers(pairs: &[(&'static str, String)]) -> HeaderMap {
        pairs.iter().map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap())).collect()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn sign(key: &[u8], message: &str) -> Vec<u8> {
        mac(key, &[message.as_bytes(), BODY]).finalize().into_bytes().to_vec()
    }

    /// What each service would send at `time`, signed with `secret`.
    fn sent(time: i64, secret: &str) -> [(Signed, String, HeaderMap); 3] {
        let standard = sign(secret.as_bytes(), &format!("msg_1.{time}."));
        [
            (
                Signed::Standard("S"),
                format!("whsec_{}", STANDARD.encode(secret)),
                headers(&[
                    ("webhook-id", "msg_1".to_owned()),
                    ("webhook-timestamp", time.to_string()),
                    ("webhook-signature", format!("v1,AAAA v1,{}", STANDARD.encode(standard))),
                ]),
            ),
            (
                Signed::Stripe("S"),
                secret.to_owned(),
                headers(&[(
                    "stripe-signature",
                    format!("t={time},v0=00,v1=00,v1={}", hex(&sign(secret.as_bytes(), &format!("{time}.")))),
                )]),
            ),
            (
                Signed::Paddle("S"),
                secret.to_owned(),
                headers(&[(
                    "paddle-signature",
                    format!("ts={time};h1={}", hex(&sign(secret.as_bytes(), &format!("{time}:")))),
                )]),
            ),
        ]
    }

    #[test]
    fn what_is_signed_with_a_secret_we_know_is_taken() {
        for (signed, secret, headers) in sent(NOW_MS / 1_000, "a-secret") {
            signed.check_with(&secret, &headers, BODY, NOW_MS).unwrap();
            // While a new secret takes over, both do.
            signed.check_with(&format!("{} {secret}", "bmV3"), &headers, BODY, NOW_MS).unwrap();
        }
    }

    #[test]
    fn anything_else_is_not() {
        for (signed, secret, headers) in sent(NOW_MS / 1_000, "a-secret") {
            for (secret, body, now) in [
                ("b3RoZXI=", BODY, NOW_MS),
                (&secret, br#"{"ok":false}"#.as_slice(), NOW_MS),
                (&secret, BODY, NOW_MS + (OLDEST + 1) * 1_000),
                (&secret, BODY, NOW_MS - (OLDEST + 1) * 1_000),
            ] {
                let refused = signed.check_with(secret, &headers, body, now).unwrap_err();
                assert_eq!(refused.status, 401, "{signed:?}");
            }
            assert!(signed.check_with(&secret, &HeaderMap::new(), BODY, NOW_MS).is_err());
        }
    }

    const YAML: &str = "
name: a
records: { plan: { fields: { status: text! }, read: all } }
flows: { sync: { on: plan.changed, steps: { write: } } }
";

    #[tokio::test]
    async fn only_a_signed_webhook_starts_a_flow() {
        // Any variable that is always set does as the secret.
        let secret = std::env::var("PATH").unwrap().split_whitespace().next().unwrap().to_owned();
        let app = App::new(YAML)
            .on("sync.write", async |cx: Cx| {
                cx.put("plan", cx.id(), cx.input::<Value>()?).await?;
                Ok::<_, crate::cx::Error>(Reply::done())
            })
            .hook("stripe", Signed::Stripe("PATH"), |event: Value| {
                Some(WebhookEvent::new("plan.changed", event["id"].as_str()?).with(json!({"status": event["status"]})))
            });
        let tester = Tester::new(app);
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let body = r#"{"id":"p1","status":"canceled"}"#;
        let signed = |secret: &str| {
            let signature = mac(secret.as_bytes(), &[format!("{time}.{body}").as_bytes()]).finalize().into_bytes();
            format!("t={time},v1={}", hex(&signature))
        };
        let admin = tester.admin().await;
        for (signature, status, found) in [(signed("wrong"), 401, 404), (signed(&secret), 204, 200)] {
            assert_eq!(tester.post_hook("stripe", ("stripe-signature", &signature), body).await, status);
            assert_eq!(admin.get("/plan/p1").await.status, found);
        }
        assert_eq!(admin.get("/plan/p1").await.body["status"], "canceled");
    }

    #[test]
    fn a_header_that_makes_no_sense_is_refused_and_does_no_harm() {
        for value in ["", "t=", "t=x,v1=zz", "t=99999999999999999999,v1=00", "t=-9223372036854775808,v1=é", ",,,==="] {
            let Ok(value) = axum::http::HeaderValue::from_bytes(value.as_bytes()) else { continue };
            let headers = HeaderMap::from_iter([("stripe-signature".parse().unwrap(), value)]);
            assert!(Signed::Stripe("S").check_with("secret", &headers, BODY, NOW_MS).is_err());
        }
    }
}
