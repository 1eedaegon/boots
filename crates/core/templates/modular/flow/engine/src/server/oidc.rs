//! What is asked of a provider of OpenID Connect: where it signs people in, the
//! token for a code, and the keys that show that the token is its own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header};
use reqwest::redirect::Policy;
use reqwest::{RequestBuilder, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Mutex as Turn, Semaphore};
use url::form_urlencoded::{Serializer, byte_serialize};

const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
const LARGEST_ANSWER: usize = 512 * 1024;
/// How long what a provider says of itself is kept.
const KEPT: Duration = Duration::from_secs(3600);
const ASKED_AGAIN: Duration = Duration::from_secs(60);
/// How long it still serves if the provider does not answer.
const KEPT_AT_MOST: Duration = Duration::from_secs(24 * 3600);
/// How long a provider that did not answer is not asked again what it says of itself.
const LEFT_ALONE: Duration = Duration::from_secs(10);
/// How many requests go to providers at once, and how long others wait for their turn.
const MOST_AT_ONCE: usize = 32;
const WAITS: Duration = Duration::from_secs(5);
const LONGEST_SUBJECT: usize = 255;

/// Why it did not work, for the log.
type Outcome<T> = Result<T, String>;

/// This app as a client of a provider.
#[derive(Clone)]
pub(super) struct Provider {
    pub issuer: String,
    pub id: String,
    pub secret: String,
}

/// One sign-in: what is sent with it and has to come back.
pub(super) struct Asked<'a> {
    /// Where the provider sends people back to.
    pub back: &'a str,
    pub nonce: &'a str,
    pub verifier: &'a str,
}

/// Who signed in, as the provider says.
#[derive(Debug, Clone)]
pub(super) struct Identity {
    pub issuer: String,
    pub subject: String,
    /// Only if the provider says that it is theirs.
    pub email: Option<String>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

struct Known {
    discovery: Discovery,
    keys: JwkSet,
    since: Instant,
}

/// What is known of a provider, and when and why it could not be asked last.
#[derive(Default)]
struct Kept {
    known: Option<Arc<Known>>,
    failed: Option<(Instant, String)>,
}

#[derive(Deserialize)]
struct Tokens {
    id_token: String,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(default)]
    nonce: Option<String>,
    aud: Value,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Value,
}

pub(super) struct Oidc {
    http: reqwest::Client,
    known: Mutex<HashMap<String, Arc<Turn<Kept>>>>,
    asking: Semaphore,
    /// How soon its keys are asked for again if a token names one that is not known.
    pub again: Duration,
}

impl Oidc {
    pub fn new() -> Outcome<Self> {
        let http = reqwest::Client::builder().timeout(ANSWERS_WITHIN).redirect(Policy::none()).build();
        let http = http.map_err(|error| error.to_string())?;
        Ok(Self { http, known: Mutex::default(), asking: Semaphore::new(MOST_AT_ONCE), again: ASKED_AGAIN })
    }

    /// The page of the provider to sign in at.
    pub async fn page(&self, provider: &Provider, state: &str, asked: &Asked<'_>) -> Outcome<String> {
        let known = self.known(&provider.issuer, KEPT).await?;
        let mut page = sound_url(&known.discovery.authorization_endpoint)?;
        page.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &provider.id)
            .append_pair("redirect_uri", asked.back)
            .append_pair("scope", "openid email")
            .append_pair("state", state)
            .append_pair("nonce", asked.nonce)
            .append_pair("code_challenge", &super::digest(asked.verifier))
            .append_pair("code_challenge_method", "S256");
        Ok(page.into())
    }

    /// Who signed in, for the `code` that the provider sent them back with.
    pub async fn identity(&self, provider: &Provider, code: &str, asked: &Asked<'_>) -> Outcome<Identity> {
        let known = self.known(&provider.issuer, KEPT).await?;
        let place = sound_url(&known.discovery.token_endpoint)?;
        // Without a list, a provider takes the header.
        let ways = &known.discovery.token_endpoint_auth_methods_supported;
        let in_form = ways.iter().any(|way| way == "client_secret_post");
        let mut fields = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", asked.back),
            ("code_verifier", asked.verifier),
        ];
        let mut request = self.http.post(place);
        if in_form {
            fields.extend([("client_id", provider.id.as_str()), ("client_secret", provider.secret.as_str())]);
        } else {
            let encoded = |text: &str| byte_serialize(text.as_bytes()).collect::<String>();
            request = request.basic_auth(encoded(&provider.id), Some(encoded(&provider.secret)));
        }
        let form = Serializer::new(String::new()).extend_pairs(fields).finish();
        let request = request.header("content-type", "application/x-www-form-urlencoded").body(form);
        let tokens: Tokens = self.answer(request).await?;
        self.shown_by(provider, &tokens.id_token, asked.nonce).await
    }

    /// Who `token` is about, if the provider signed it for this app and this sign-in.
    async fn shown_by(&self, provider: &Provider, token: &str, nonce: &str) -> Outcome<Identity> {
        let header = decode_header(token).map_err(|error| format!("the token does not read: {error}"))?;
        let mut known = self.known(&provider.issuer, KEPT).await?;
        if key_of(&known.keys, header.kid.as_deref()).is_none() {
            known = self.known(&provider.issuer, self.again).await?;
        }
        let key =
            key_of(&known.keys, header.kid.as_deref()).ok_or("the token is signed with a key it does not name")?;
        let key = DecodingKey::from_jwk(key).map_err(|error| format!("the key does not read: {error}"))?;
        let claims = claims(token, header.alg, &key, provider)?;
        if claims.nonce.as_deref() != Some(nonce) {
            return Err("the token is of another sign-in".to_owned());
        }
        if claims.sub.is_empty() || claims.sub.len() > LONGEST_SUBJECT {
            return Err("the token names nobody".to_owned());
        }
        // Some providers write it as text.
        let verified = claims.email_verified == Value::Bool(true) || claims.email_verified == "true";
        let email = claims.email.filter(|_| verified);
        Ok(Identity { issuer: provider.issuer.clone(), subject: claims.sub, email })
    }

    /// What the provider says of itself, no older than `most`.
    async fn known(&self, issuer: &str, most: Duration) -> Outcome<Arc<Known>> {
        let kept = {
            let mut all = self.known.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(all.entry(issuer.to_owned()).or_default())
        };
        // One asks, and the others wait for what it learns.
        let mut kept = kept.lock().await;
        if let Some(known) = kept.known.as_ref().filter(|known| known.since.elapsed() < most) {
            return Ok(Arc::clone(known));
        }
        let failed = kept.failed.as_ref().filter(|(at, _)| at.elapsed() < LEFT_ALONE).map(|(_, why)| why.clone());
        let asked = match failed {
            Some(why) => Err(why),
            None => self.asked(issuer).await.inspect_err(|why| kept.failed = Some((Instant::now(), why.clone()))),
        };
        if let Ok(known) = &asked {
            *kept = Kept { known: Some(Arc::clone(known)), failed: None };
        }
        let old = kept.known.as_ref().filter(|known| known.since.elapsed() < KEPT_AT_MOST);
        asked.or_else(|why| old.cloned().ok_or(why))
    }

    async fn asked(&self, issuer: &str) -> Outcome<Arc<Known>> {
        let place = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let discovery: Discovery = self.answer(self.http.get(sound_url(&place)?)).await?;
        if discovery.issuer != issuer {
            return Err(format!("{issuer} says that it is {}", discovery.issuer));
        }
        let keys = self.answer(self.http.get(sound_url(&discovery.jwks_uri)?)).await?;
        Ok(Arc::new(Known { discovery, keys, since: Instant::now() }))
    }

    async fn answer<T: DeserializeOwned>(&self, request: RequestBuilder) -> Outcome<T> {
        let turn = tokio::time::timeout(WAITS, self.asking.acquire()).await;
        let _turn = turn.map_err(|_| "too many are signing in")?;
        // Without the address, which the error would hold.
        let told = |error: reqwest::Error| format!("the provider does not answer: {}", error.without_url());
        let mut response = request.header("accept", "application/json").send().await.map_err(told)?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(told)? {
            body.extend_from_slice(&chunk);
            if body.len() > LARGEST_ANSWER {
                return Err("the provider answers too much".to_owned());
            }
        }
        if !status.is_success() {
            let said: Value = serde_json::from_slice(&body).unwrap_or_default();
            let error: String = said["error"].as_str().unwrap_or_default().chars().take(100).collect();
            return Err(format!("the provider answered {status} {error:?}"));
        }
        serde_json::from_slice(&body).map_err(|error| format!("the answer of the provider does not read: {error}"))
    }
}

/// The key called `kid`; without a name, the only one there is.
fn key_of<'a>(keys: &'a JwkSet, kid: Option<&str>) -> Option<&'a jsonwebtoken::jwk::Jwk> {
    match kid {
        Some(kid) => keys.find(kid),
        None => keys.keys.first().filter(|_| keys.keys.len() == 1),
    }
}

fn claims(token: &str, algorithm: Algorithm, key: &DecodingKey, provider: &Provider) -> Outcome<Claims> {
    // A key that anyone can read must not be taken for a shared secret.
    if algorithm.family() == AlgorithmFamily::Hmac {
        return Err("the token is not signed with a key pair".to_owned());
    }
    let mut asks = Validation::new(algorithm);
    asks.set_audience(&[&provider.id]);
    asks.set_issuer(&[&provider.issuer]);
    asks.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    asks.validate_nbf = true;
    let claims = decode::<Claims>(token, key, &asks).map_err(|error| format!("the token does not hold: {error}"))?;
    let claims = claims.claims;
    let of_many = claims.aud.as_array().is_some_and(|all| all.len() > 1);
    let other = claims.azp.as_ref().is_some_and(|azp| *azp != provider.id);
    if other || (of_many && claims.azp.is_none()) {
        return Err("the token is for another app".to_owned());
    }
    Ok(claims)
}

/// `address`, if nobody on the way can read or change what is sent there.
pub(super) fn sound_url(address: &str) -> Outcome<Url> {
    let url = Url::parse(address).map_err(|error| format!("`{address}` is not an address: {error}"))?;
    let here = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if url.scheme() == "https" || (url.scheme() == "http" && here) {
        return Ok(url);
    }
    Err(format!("`{address}` does not begin with https://"))
}
