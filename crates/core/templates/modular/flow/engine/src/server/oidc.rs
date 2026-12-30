//! What is asked of a provider of OpenID Connect: where it signs people in, the
//! token for a code, and the keys that show that the token is its own.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Validation, decode, decode_header};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{RequestBuilder, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{AcquireError, Mutex as Turn, Semaphore, SemaphorePermit};
use url::Host;
use url::form_urlencoded::{Serializer, byte_serialize};

const ANSWERS_WITHIN: Duration = Duration::from_secs(10);
const LARGEST_ANSWER: usize = 512 * 1024;
/// The same for a provider that a user named.
const LARGEST_OF_USERS: usize = 64 * 1024;
/// How long what a provider says of itself is kept.
const KEPT: Duration = Duration::from_secs(3600);
const ASKED_AGAIN: Duration = Duration::from_secs(60);
/// How many providers are kept at once.
const MOST_KEPT: usize = 500;
/// How long it still serves if the provider does not answer.
const KEPT_AT_MOST: Duration = Duration::from_secs(24 * 3600);
/// How long a provider that did not answer is not asked again what it says of itself.
const LEFT_ALONE: Duration = Duration::from_secs(10);
/// How many requests go to providers at once and to one of them, and how long others wait for
/// their turn. So one that does not answer does not hold up the rest.
const MOST_AT_ONCE: usize = 256;
const MOST_TO_ONE: usize = 32;
/// The same for a provider that a user named.
const MOST_TO_ONE_OF_USERS: usize = 4;
const MOST_KEYS: usize = 100;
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Identity {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    /// Whether the provider says that the email is theirs.
    pub verified: bool,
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

/// What is kept of what it says.
struct Known {
    /// The page to sign in at, and where a code is traded.
    page: Url,
    token: Url,
    /// Whether it takes the secret in the form.
    in_form: bool,
    keys: JwkSet,
    since: Instant,
}

/// What is known of a provider, and when and why it could not be asked last.
#[derive(Default)]
struct Kept {
    known: Option<Arc<Known>>,
    failed: Option<(Instant, String)>,
}

/// A provider, and how many ask it at the moment.
struct Place {
    kept: Turn<Kept>,
    asking: Semaphore,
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
    known: Mutex<HashMap<String, Arc<Place>>>,
    asking: Semaphore,
    /// How soon its keys are asked for again if a token names one that is not known.
    pub again: Duration,
    /// Whether users say which providers there are. Then none is asked that only this
    /// server can reach.
    guarded: bool,
}

impl Oidc {
    /// For the providers that the app names.
    pub fn new() -> Outcome<Self> {
        Self::asking(false)
    }

    /// For those that users name.
    pub fn guarded() -> Outcome<Self> {
        Self::asking(true)
    }

    fn asking(guarded: bool) -> Outcome<Self> {
        let mut http = reqwest::Client::builder().timeout(ANSWERS_WITHIN).redirect(Policy::none());
        if guarded {
            // A proxy would look the names up itself.
            http = http.no_proxy().dns_resolver(Arc::new(Public));
        }
        let http = http.build().map_err(|error| error.to_string())?;
        Ok(Self { http, known: Mutex::default(), asking: Semaphore::new(MOST_AT_ONCE), again: ASKED_AGAIN, guarded })
    }

    /// Whether there is a provider at `issuer`.
    pub async fn is_there(&self, issuer: &str) -> Outcome<()> {
        self.known(issuer, Duration::ZERO).await.map(|_| ())
    }

    /// `address`, if it may be asked.
    fn place(&self, address: &str) -> Outcome<Url> {
        let url = sound_url(address)?;
        let own = match url.host() {
            // Other names are looked at when they are looked up.
            Some(Host::Domain(_)) => url.scheme() != "https",
            Some(Host::Ipv4(ip)) => !is_public(ip.into()),
            Some(Host::Ipv6(ip)) => !is_public(ip.into()),
            None => true,
        };
        if self.guarded && own { Err(format!("`{address}` is not an address on the internet")) } else { Ok(url) }
    }

    /// The page of the provider to sign in at.
    pub async fn page(&self, provider: &Provider, state: &str, asked: &Asked<'_>) -> Outcome<String> {
        let known = self.known(&provider.issuer, KEPT).await?;
        let mut page = known.page.clone();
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
        let mut fields = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", asked.back),
            ("code_verifier", asked.verifier),
        ];
        let mut request = self.http.post(known.token.clone());
        if known.in_form {
            fields.extend([("client_id", provider.id.as_str()), ("client_secret", provider.secret.as_str())]);
        } else {
            let encoded = |text: &str| byte_serialize(text.as_bytes()).collect::<String>();
            request = request.basic_auth(encoded(&provider.id), Some(encoded(&provider.secret)));
        }
        let form = Serializer::new(String::new()).extend_pairs(fields).finish();
        let request = request.header("content-type", "application/x-www-form-urlencoded").body(form);
        let place = self.place_of(&provider.issuer);
        let turn = self.turn(&place).await?;
        let tokens: Tokens = self.answer(request).await?;
        drop(turn);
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
        Ok(Identity { issuer: provider.issuer.clone(), subject: claims.sub, email: claims.email, verified })
    }

    /// What the provider says of itself, no older than `most`.
    async fn known(&self, issuer: &str, most: Duration) -> Outcome<Arc<Known>> {
        let place = self.place_of(issuer);
        // One asks, and the others wait for what it learns.
        let mut kept = place.kept.lock().await;
        if let Some(known) = kept.known.as_ref().filter(|known| known.since.elapsed() < most) {
            return Ok(Arc::clone(known));
        }
        let failed = kept.failed.as_ref().filter(|(at, _)| at.elapsed() < LEFT_ALONE).map(|(_, why)| why.clone());
        let asked = match failed {
            Some(why) => Err(why),
            None => {
                // Not having had a turn says nothing of the provider, so it is not remembered.
                let _turn = self.turn(&place).await?;
                self.asked(issuer).await.inspect_err(|why| kept.failed = Some((Instant::now(), why.clone())))
            }
        };
        if let Ok(known) = &asked {
            *kept = Kept { known: Some(Arc::clone(known)), failed: None };
        }
        let old = kept.known.as_ref().filter(|known| known.since.elapsed() < KEPT_AT_MOST);
        asked.or_else(|why| old.cloned().ok_or(why))
    }

    fn place_of(&self, issuer: &str) -> Arc<Place> {
        let mut all = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if all.len() >= MOST_KEPT && !all.contains_key(issuer) {
            all.clear();
        }
        let to_one = if self.guarded { MOST_TO_ONE_OF_USERS } else { MOST_TO_ONE };
        let new = || Arc::new(Place { kept: Turn::default(), asking: Semaphore::new(to_one) });
        Arc::clone(all.entry(issuer.to_owned()).or_insert_with(new))
    }

    /// Waits until this provider may be asked. Those of one come first, so that a provider that
    /// does not answer takes no more than its part of all.
    async fn turn<'a>(&'a self, place: &'a Place) -> Outcome<(SemaphorePermit<'a>, SemaphorePermit<'a>)> {
        let both = async { Ok((place.asking.acquire().await?, self.asking.acquire().await?)) };
        let turn = tokio::time::timeout(WAITS, both).await.map_err(|_| "too many are signing in")?;
        turn.map_err(|error: AcquireError| error.to_string())
    }

    async fn asked(&self, issuer: &str) -> Outcome<Arc<Known>> {
        let place = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let discovery: Discovery = self.answer(self.http.get(self.place(&place)?)).await?;
        if discovery.issuer != issuer {
            return Err(format!("{issuer:?} says that it is another issuer"));
        }
        let (page, token) = (self.place(&discovery.authorization_endpoint)?, self.place(&discovery.token_endpoint)?);
        // Without a list, a provider takes the header.
        let in_form = discovery.token_endpoint_auth_methods_supported.iter().any(|way| way == "client_secret_post");
        let keys: JwkSet = self.answer(self.http.get(self.place(&discovery.jwks_uri)?)).await?;
        if keys.keys.len() > MOST_KEYS {
            return Err("the provider has too many keys".to_owned());
        }
        Ok(Arc::new(Known { page, token, in_form, keys, since: Instant::now() }))
    }

    async fn answer<T: DeserializeOwned>(&self, request: RequestBuilder) -> Outcome<T> {
        // Without the address, which the error would hold.
        let told = |error: reqwest::Error| format!("the provider does not answer: {}", error.without_url());
        let mut response = request.header("accept", "application/json").send().await.map_err(told)?;
        let status = response.status();
        let largest = if self.guarded { LARGEST_OF_USERS } else { LARGEST_ANSWER };
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(told)? {
            body.extend_from_slice(&chunk);
            if body.len() > largest {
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

/// Looks names up, and leaves out the addresses that are not on the internet, so that a
/// name cannot lead to what only this server can reach.
struct Public;

impl Resolve for Public {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|address| is_public(address.ip())).collect();
            if public.is_empty() {
                return Err(format!("`{}` is not on the internet", name.as_str()).into());
            }
            Ok(Box::new(public.into_iter()) as Addrs)
        })
    }
}

/// Whether `ip` is an address that everyone on the internet reaches the same.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            let special = matches!(
                (a, b, c),
                (0 | 10 | 127 | 224.., ..)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 168, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            );
            !special
        }
        // Of these, only 2000::/3 is on the internet. Some of it leads to addresses of
        // the other kind (Teredo, 6to4) or is for examples.
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            let special = first == 0x2002 || (first == 0x2001 && (second < 0x0200 || second == 0x0db8));
            first & 0xe000 == 0x2000 && !special && first != 0x3fff
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_on_the_internet_are_public() {
        for ip in ["8.8.8.8", "1.1.1.1", "100.128.0.1", "172.32.0.1", "192.0.1.1", "2606:4700::1111", "2001:4860::8888"]
        {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.168.1.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:10.0.0.1",
            "::ffff:8.8.8.8",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "2001::1",
            "2001:db8::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn users_cannot_have_this_server_ask_what_only_it_can_reach() {
        let oidc = Oidc::guarded().unwrap();
        for own in [
            "https://127.0.0.1",
            "https://169.254.169.254",
            "https://2130706433",
            "https://0x7f.1",
            "https://[::1]",
            "https://[::ffff:10.0.0.1]",
            "http://localhost",
            "http://127.0.0.1:1",
        ] {
            let why = oidc.is_there(own).await.unwrap_err();
            assert!(why.contains("not an address on the internet"), "{own}: {why}");
        }
        // A name that leads there.
        assert!(Public.resolve("localhost".parse().unwrap()).await.is_err());
    }
}
