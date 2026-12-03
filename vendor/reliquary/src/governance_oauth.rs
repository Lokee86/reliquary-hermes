//! Standalone Google Desktop identity verification owned by the profile service.

mod loopback;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, hash_map::Entry};
use std::fmt;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reliquary_governance::VerifiedIdentity;
use reqwest::{Url, blocking};
use ring::digest::{SHA256, digest};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

pub use loopback::CompanionOAuthLoopback;

const ISSUER: &str = "https://accounts.google.com";
const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const JWKS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const CALLBACK_PATH: &str = "/callback";
const TTL: Duration = Duration::from_secs(300);
const MAX_PENDING: usize = 64;
const MAX_PROVIDER_BODY: u64 = 128 * 1024;

/// A standalone sign-in can fail before or during confirmation by the provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompanionOAuthError {
    /// The Desktop client configuration is invalid.
    Configuration,
    /// The callback must be an HTTP loopback address with a port.
    Redirect,
    /// The service cannot start another sign-in at this time.
    Unavailable,
    /// The challenge expired or has already been used.
    Challenge,
    /// The callback does not match the sign-in request.
    Callback,
    /// The provider declined sign-in or returned unusable identity proof.
    Verification,
    /// The desktop client's local listener could not be used.
    Loopback,
}

impl fmt::Display for CompanionOAuthError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Configuration => "invalid companion OAuth configuration",
            Self::Redirect => "invalid companion OAuth loopback redirect",
            Self::Unavailable => "companion OAuth sign-in is unavailable",
            Self::Challenge => "companion OAuth challenge expired or was already used",
            Self::Callback => "companion OAuth callback does not match the challenge",
            Self::Verification => "companion OAuth provider could not verify the sign-in",
            Self::Loopback => "companion OAuth callback listener is unavailable",
        };
        output.write_str(message)
    }
}

impl std::error::Error for CompanionOAuthError {}

type Result<T> = std::result::Result<T, CompanionOAuthError>;

/// A one-use sign-in request and the browser URL issued by the profile service.
#[derive(Deserialize, Serialize)]
pub struct CompanionOAuthStart {
    /// The opaque request identifier to return when completing sign-in.
    pub request: String,
    /// The provider URL to open in the user's browser.
    pub authorization_url: String,
}

/// The authorization code and state delivered to the desktop callback.
#[derive(Deserialize, Serialize)]
pub struct CompanionOAuthCallback {
    code: String,
    state: String,
}

impl Drop for CompanionOAuthCallback {
    fn drop(&mut self) {
        self.code.zeroize();
    }
}

pub(crate) struct CompanionOAuth {
    client_id: String,
    client_secret: Option<Zeroizing<String>>,
    authorize: Url,
    token: Url,
    jwks: Url,
    client: blocking::Client,
    pending: Mutex<HashMap<String, Challenge>>,
}

struct Challenge {
    redirect: Url,
    state: String,
    nonce: String,
    verifier: Zeroizing<String>,
    expires: Instant,
}

impl CompanionOAuth {
    pub(crate) fn google(client_id: String, client_secret: Option<String>) -> Result<Self> {
        if !graphic(&client_id, 255) || client_secret.as_ref().is_some_and(|s| !graphic(s, 255)) {
            return Err(CompanionOAuthError::Configuration);
        }
        Ok(Self {
            client_id,
            client_secret: client_secret.map(Zeroizing::new),
            authorize: Url::parse(AUTHORIZE).expect("fixed Google authorization endpoint"),
            token: Url::parse(TOKEN).expect("fixed Google token endpoint"),
            jwks: Url::parse(JWKS).expect("fixed Google signing-key endpoint"),
            client: provider_client(true)?,
            pending: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn start(&self, redirect_uri: &str) -> Result<CompanionOAuthStart> {
        let redirect = loopback_redirect(redirect_uri)?;
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| CompanionOAuthError::Unavailable)?;
        let now = Instant::now();
        pending.retain(|_, challenge| challenge.expires > now);
        if pending.len() >= MAX_PENDING {
            return Err(CompanionOAuthError::Unavailable);
        }
        let request = secret()?;
        let challenge = Challenge {
            redirect,
            state: secret()?,
            nonce: secret()?,
            verifier: Zeroizing::new(secret()?),
            expires: now + TTL,
        };
        let code_challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, challenge.verifier.as_bytes()));
        let mut authorize = self.authorize.clone();
        authorize
            .query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", "openid")
            .append_pair("redirect_uri", challenge.redirect.as_str())
            .append_pair("state", &challenge.state)
            .append_pair("nonce", &challenge.nonce)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("prompt", "select_account");
        pending.insert(request.clone(), challenge);
        Ok(CompanionOAuthStart {
            request,
            authorization_url: authorize.into(),
        })
    }

    pub(crate) fn complete(
        &self,
        request: &str,
        callback: CompanionOAuthCallback,
    ) -> Result<VerifiedIdentity> {
        if !graphic(&callback.code, 2048) || !graphic(&callback.state, 43) {
            return Err(CompanionOAuthError::Callback);
        }
        if request.len() != 43 {
            return Err(CompanionOAuthError::Challenge);
        }
        let challenge = {
            let mut pending = self
                .pending
                .lock()
                .map_err(|_| CompanionOAuthError::Unavailable)?;
            pending.retain(|_, challenge| challenge.expires > Instant::now());
            let Entry::Occupied(entry) = pending.entry(request.to_owned()) else {
                return Err(CompanionOAuthError::Challenge);
            };
            if !same(&callback.state, &entry.get().state) {
                return Err(CompanionOAuthError::Callback);
            }
            entry.remove()
        };
        let mut form = vec![
            ("client_id", self.client_id.as_str()),
            ("grant_type", "authorization_code"),
            ("redirect_uri", challenge.redirect.as_str()),
            ("code", callback.code.as_str()),
            ("code_verifier", challenge.verifier.as_str()),
        ];
        if let Some(value) = &self.client_secret {
            form.push(("client_secret", value.as_str()));
        }
        let token: IdToken = provider_json(self.client.post(self.token.clone()).form(&form))?;
        let identity = self.verify(&token.id_token, &challenge.nonce)?;
        if challenge.expires <= Instant::now() {
            return Err(CompanionOAuthError::Challenge);
        }
        Ok(identity)
    }

    fn verify(&self, compact: &str, nonce: &str) -> Result<VerifiedIdentity> {
        use CompanionOAuthError::Verification;

        if compact.len() > 16_384 {
            return Err(Verification);
        }
        let (signed, signature) = compact.rsplit_once('.').ok_or(Verification)?;
        let (header, claims) = signed.split_once('.').ok_or(Verification)?;
        let header: TokenHeader = jwt_json(header)?;
        if header.alg != "RS256" || !graphic(&header.kid, 255) || header.crit.is_some() {
            return Err(Verification);
        }
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| Verification)?;
        let keys: Keys = provider_json(self.client.get(self.jwks.clone()))?;
        let mut matches = keys.keys.iter().filter(|key| key.kid == header.kid);
        let key = matches.next().ok_or(Verification)?;
        if matches.next().is_some()
            || key.kty != "RSA"
            || !key.alg.as_deref().is_none_or(|alg| alg == "RS256")
            || !key
                .purpose
                .as_deref()
                .is_none_or(|purpose| purpose == "sig")
        {
            return Err(Verification);
        }
        let key = RsaPublicKeyComponents {
            n: URL_SAFE_NO_PAD.decode(&key.n).map_err(|_| Verification)?,
            e: URL_SAFE_NO_PAD.decode(&key.e).map_err(|_| Verification)?,
        };
        key.verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
            .map_err(|_| Verification)?;

        let claims: TokenClaims = jwt_json(claims)?;
        let now = unix_seconds()?;
        if claims.iss != ISSUER
            || claims.aud != self.client_id
            || !claims
                .azp
                .as_deref()
                .is_none_or(|party| party == self.client_id)
            || claims.exp <= now
            || claims.iat >= claims.exp
            || claims.iat > now + 60
            || claims.nbf.is_some_and(|nbf| nbf > now)
            || !same(&claims.nonce, nonce)
            || !graphic(&claims.sub, 255)
        {
            return Err(Verification);
        }
        Ok(VerifiedIdentity::from_verified_claims(ISSUER, claims.sub))
    }
}

fn provider_client(https_only: bool) -> Result<blocking::Client> {
    blocking::Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| CompanionOAuthError::Unavailable)
}

fn provider_json<T: DeserializeOwned>(request: blocking::RequestBuilder) -> Result<T> {
    use CompanionOAuthError::Verification;

    let response = request
        .send()
        .and_then(blocking::Response::error_for_status)
        .map_err(|_| Verification)?;
    let mut body = Zeroizing::new(Vec::new());
    response
        .take(MAX_PROVIDER_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|_| Verification)?;
    if body.len() as u64 > MAX_PROVIDER_BODY {
        return Err(Verification);
    }
    serde_json::from_slice(&body).map_err(|_| Verification)
}

fn jwt_json<T: DeserializeOwned>(encoded: &str) -> Result<T> {
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| CompanionOAuthError::Verification)?;
    serde_json::from_slice(&decoded).map_err(|_| CompanionOAuthError::Verification)
}

#[derive(Deserialize)]
struct IdToken {
    id_token: String,
}

impl Drop for IdToken {
    fn drop(&mut self) {
        self.id_token.zeroize();
    }
}

#[derive(Deserialize)]
struct TokenHeader {
    alg: String,
    kid: String,
    crit: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct TokenClaims {
    iss: String,
    sub: String,
    aud: String,
    azp: Option<String>,
    exp: u64,
    iat: u64,
    nbf: Option<u64>,
    nonce: String,
}

#[derive(Deserialize)]
struct Key {
    kid: String,
    kty: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    purpose: Option<String>,
    n: String,
    e: String,
}

#[derive(Deserialize)]
struct Keys {
    keys: Vec<Key>,
}

fn loopback_redirect(candidate: &str) -> Result<Url> {
    let url = Url::parse(candidate).map_err(|_| CompanionOAuthError::Redirect)?;
    if candidate != url.as_str()
        || url.scheme() != "http"
        || !url.port().is_some_and(|port| port != 0)
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        || url.path() != CALLBACK_PATH
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(CompanionOAuthError::Redirect);
    }
    Ok(url)
}

fn secret() -> Result<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|_| CompanionOAuthError::Unavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes.as_ref()))
}

fn unix_seconds() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| CompanionOAuthError::Verification)?
        .as_secs())
}

fn same(actual: &str, expected: &str) -> bool {
    actual.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn graphic(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_graphic())
}
