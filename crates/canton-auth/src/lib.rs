//! JWT/OIDC authentication for the Canton Ledger API.
//!
//! Provides the OAuth2 **client-credentials** flow with a [`TokenProvider`]
//! that caches the access token and refreshes it before expiry. Secrets are
//! redacted from `Debug` output.
//!
//! ```no_run
//! # async fn run() -> canton_core::Result<()> {
//! use canton_auth::{OidcConfig, TokenProvider};
//!
//! let provider = TokenProvider::new(OidcConfig::new(
//!     "http://localhost:8082/realms/AppProvider/protocol/openid-connect/token",
//!     "app-provider-backend",
//!     "…",
//! ));
//! let bearer = provider.token().await?;
//! # let _ = bearer;
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use canton_core::{Error, Result, TokenSource};
use serde::Deserialize;
use tokio::sync::Mutex;

/// Refresh a token this many seconds before its stated expiry, to avoid racing
/// the deadline on in-flight requests.
const REFRESH_SKEW: u64 = 30;

/// Fallback token lifetime (seconds) when the endpoint omits `expires_in`, so a
/// missing/zero value does not collapse to a 1-second TTL that hammers the IdP.
const DEFAULT_TTL_SECS: u64 = 300;

/// Upper bound on a cached token's TTL (30 days). Caps an absurd or hostile
/// `expires_in` so `Instant::now() + Duration::from_secs(ttl)` can never overflow
/// (which panics); a real token re-fetches long before this.
const MAX_TTL_SECS: u64 = 30 * 24 * 60 * 60;

/// The cache TTL (seconds) for a token whose endpoint reported `expires_in`:
/// a missing/zero value uses the default lifetime, a refresh skew is subtracted,
/// and the result is clamped to `[1, MAX_TTL_SECS]` — the upper bound guarding
/// against an overflow panic when computing the cache deadline.
fn effective_ttl(expires_in: u64) -> u64 {
    let lifetime = if expires_in == 0 {
        DEFAULT_TTL_SECS
    } else {
        expires_in
    };
    lifetime.saturating_sub(REFRESH_SKEW).clamp(1, MAX_TTL_SECS)
}

/// Per-request bound on a token fetch: a hung IdP fails the fetch (retriable
/// [`Error::Connection`]) instead of blocking all token consumers behind the
/// cache lock.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// OIDC client-credentials configuration for a token endpoint.
///
/// Construct with [`OidcConfig::new`]; `#[non_exhaustive]` so fields can be
/// added without a breaking change.
#[derive(Clone)]
#[non_exhaustive]
pub struct OidcConfig {
    token_url: String,
    client_id: String,
    // Deliberately private with no getter: the secret is write-only from the
    // caller's perspective (used internally for the token fetch, redacted from
    // `Debug`), so it cannot leak via `println!`/serialization by accident.
    client_secret: String,
    scope: Option<String>,
    client_auth: ClientAuth,
    audience: Option<String>,
    // Why a preset's arguments cannot form the token URL. The presets return
    // `Self`, so the refusal is carried here and returned by the first
    // `TokenProvider::token`, before anything is sent.
    invalid: Option<String>,
}

/// How the client credentials are presented to the token endpoint.
///
/// OAuth 2.0 defines both and RFC 6749 §2.3.1 says a server *must* support the
/// `Basic` form; providers differ in what they accept, and picking the wrong
/// one is rejected as `invalid_client` — which reads like a wrong secret. The
/// provider presets choose for you; this is here for a custom endpoint that
/// wants the other one. `#[non_exhaustive]`: a provider may need a third form
/// (a signed assertion, say) without that being a breaking change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ClientAuth {
    /// `client_secret_post` — id and secret in the request body. The default,
    /// and what Keycloak and Auth0 accept.
    #[default]
    Post,
    /// `client_secret_basic` — id and secret in an HTTP `Authorization: Basic`
    /// header. Okta's default for a confidential client.
    Basic,
}

impl OidcConfig {
    /// Create a client-credentials configuration (no scope).
    #[must_use]
    pub fn new(
        token_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        Self {
            token_url: token_url.into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            scope: None,
            client_auth: ClientAuth::Post,
            audience: None,
            invalid: None,
        }
    }

    /// Set the OAuth2 scope.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Choose how the client credentials are presented ([`ClientAuth`]).
    ///
    /// The provider presets set this themselves; reach for it when pointing
    /// [`OidcConfig::new`] at an endpoint that wants the other form.
    #[must_use]
    pub fn with_client_auth(mut self, client_auth: ClientAuth) -> Self {
        self.client_auth = client_auth;
        self
    }

    /// Set the `audience` parameter of the token request — the API the token
    /// is being requested *for*.
    ///
    /// Auth0 requires it (without one it issues an opaque token for its own
    /// userinfo endpoint, which a participant cannot verify). Most other
    /// providers ignore it.
    #[must_use]
    pub fn with_audience(mut self, audience: impl Into<String>) -> Self {
        self.audience = Some(audience.into());
        self
    }

    /// How the client credentials are presented to the token endpoint.
    #[must_use]
    pub fn client_auth(&self) -> ClientAuth {
        self.client_auth
    }

    /// The `audience` this configuration requests a token for, if any.
    #[must_use]
    pub fn audience(&self) -> Option<&str> {
        self.audience.as_deref()
    }

    /// The OAuth2 token endpoint URL.
    #[must_use]
    pub fn token_url(&self) -> &str {
        &self.token_url
    }

    /// The OAuth2 client id.
    #[must_use]
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Preset for **Keycloak** (also the Canton LocalNet IdP): builds the
    /// `{base_url}/realms/{realm}/protocol/openid-connect/token` endpoint.
    ///
    /// A realm that would not stay one path segment — empty, `.`, `..`, or
    /// one with a `/`, `\`, `?`, `#` or control character — is refused by
    /// the first [`TokenProvider::token`], before anything is sent.
    #[must_use]
    pub fn keycloak(
        base_url: impl AsRef<str>,
        realm: impl AsRef<str>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        let base = base_url.as_ref().trim().trim_end_matches('/');
        // Trimmed as the base URL is: a realm read from a file ends in a
        // newline, which URL parsing used to drop on its own.
        let realm = realm.as_ref().trim();
        let mut config = Self::new(
            format!("{base}/realms/{realm}/protocol/openid-connect/token"),
            client_id,
            client_secret,
        );
        config.invalid = segment_problem("realm", realm);
        config
    }

    /// Preset for **Auth0**: builds the `https://{domain}/oauth/token`
    /// endpoint and requests a token for `audience`.
    ///
    /// The audience is the identifier of the Auth0 API the participant
    /// validates against — it cannot be derived from the domain, and Auth0
    /// answers a client-credentials request without one by issuing a token for
    /// its own userinfo endpoint, which the participant will reject. Asking
    /// for it here is what makes this preset produce Auth0's normal request.
    #[must_use]
    pub fn auth0(
        domain: impl AsRef<str>,
        audience: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        let domain = bare_domain(domain.as_ref());
        let mut config = Self::new(
            format!("https://{domain}/oauth/token"),
            client_id,
            client_secret,
        )
        .with_audience(audience);
        config.invalid = domain_problem(domain);
        config
    }

    /// Preset for **Okta**: builds the
    /// `https://{domain}/oauth2/{auth_server}/v1/token` endpoint (use
    /// `"default"` for the default authorization server) and presents the
    /// credentials as HTTP Basic, which is Okta's default for a confidential
    /// client.
    ///
    /// An Okta app can be configured to accept them in the body instead; say
    /// so with `.with_client_auth(ClientAuth::Post)`.
    #[must_use]
    pub fn okta(
        domain: impl AsRef<str>,
        auth_server: impl AsRef<str>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        let domain = bare_domain(domain.as_ref());
        let auth_server = auth_server.as_ref().trim();
        let mut config = Self::new(
            format!("https://{domain}/oauth2/{auth_server}/v1/token"),
            client_id,
            client_secret,
        )
        .with_client_auth(ClientAuth::Basic);
        config.invalid =
            domain_problem(domain).or_else(|| segment_problem("auth server", auth_server));
        config
    }
}

/// Why `value` cannot be one segment of a preset's token URL, if it cannot.
///
/// It went into the URL as it was, so a realm of `AppProvider/../master`
/// asked the `master` realm for a token, and an Okta `auth_server` of `.`
/// reached the org authorization server. A value that URL parsing would split
/// or resolve away is refused; any other value is sent as before, so a realm
/// name with a space, or one already percent-encoded, still works. `%2e` is a
/// dot to URL parsing too, so it counts as one here.
fn segment_problem(what: &str, value: &str) -> Option<String> {
    let dots = value.replace("%2e", ".").replace("%2E", ".");
    let splits = value
        .chars()
        .any(|c| matches!(c, '/' | '\\' | '?' | '#') || c.is_control());
    (matches!(dots.as_str(), "" | "." | "..") || splits)
        .then(|| format!("the {what} {value:?} cannot be one segment of the token URL"))
}

/// A preset's domain as the host it names. A domain pasted with its scheme,
/// as identity providers' consoles show it, made the host `https`.
fn bare_domain(domain: &str) -> &str {
    let domain = domain.trim();
    let domain = ["https://", "http://"]
        .iter()
        .find_map(|scheme| {
            domain
                .get(..scheme.len())
                .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
                .map(|_| domain.get(scheme.len()..).unwrap_or_default())
        })
        .unwrap_or(domain);
    domain.trim_end_matches('/')
}

/// Why `domain` is not a bare `host[:port]`, if it is not: anything after the
/// host would move the token path, and a `\` or `@` would move the host
/// (`evil.example\.okta.com` is host `evil.example`).
fn domain_problem(domain: &str) -> Option<String> {
    let moves = domain.is_empty()
        || domain.chars().any(|c| {
            matches!(c, '/' | '\\' | '?' | '#' | '@') || c.is_whitespace() || c.is_control()
        });
    // Credentials put in front of the host stay out of the message, which
    // `Debug` and `token()` both show.
    let shown = domain
        .rsplit_once('@')
        .map_or_else(|| domain.to_string(), |(_, host)| format!("***@{host}"));
    moves.then(|| format!("{shown:?} is not a bare identity provider domain (host[:port])"))
}

impl fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcConfig")
            // Redacted for the same reason the secret is: an identity provider
            // that takes client credentials as basic auth is configured as
            // `https://id:secret@idp/token`, which puts the secret in the URL.
            .field("token_url", &canton_core::redact_url(&self.token_url))
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("scope", &self.scope)
            .field("client_auth", &self.client_auth)
            .field("audience", &self.audience)
            .field("invalid", &self.invalid)
            .finish()
    }
}

/// No `Debug`: the struct is one bearer token and a number, so deriving it
/// would leave a `{resp:?}` one edit away from putting a live credential in a
/// log line. Nothing prints it today, and nothing should need to.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

struct Cached {
    token: String,
    deadline: Instant,
}

/// Fetches and caches an OAuth2 bearer token via the client-credentials grant,
/// refreshing it shortly before expiry. Cloning shares the cache.
#[derive(Clone)]
pub struct TokenProvider {
    inner: Arc<Inner>,
}

struct Inner {
    config: OidcConfig,
    http: reqwest::Client,
    cache: Mutex<Option<Cached>>,
}

impl fmt::Debug for TokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenProvider")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl TokenProvider {
    /// Create a provider for the given OIDC configuration.
    ///
    /// Token fetches are bounded by a per-request timeout (see
    /// [`Self::token`]), so a hung token endpoint can never block callers
    /// indefinitely (the fetch holds the cache lock while in flight).
    #[must_use]
    pub fn new(config: OidcConfig) -> Self {
        // The per-request timeout in `fetch` is the guarantee; the client-level
        // timeout here is belt-and-braces (a bare builder with a timeout does
        // not fail in practice, but the fallback stays bounded either way).
        // No redirects: the request carries the client secret, and a 3xx
        // from the token endpoint (or whatever sits in front of it) would
        // have `reqwest` replay it, form body and all, at the address of the
        // redirect's choosing. A token endpoint that answers 3xx is refused
        // in `fetch` instead.
        let http = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            inner: Arc::new(Inner {
                config,
                http,
                cache: Mutex::new(None),
            }),
        }
    }

    /// Drop the cached token so the next [`Self::token`] call fetches a fresh
    /// one. Call this after a server rejects a token as expired/invalid so the
    /// client can self-heal instead of replaying the stale token.
    pub async fn invalidate(&self) {
        *self.inner.cache.lock().await = None;
    }

    /// Return a valid bearer token, fetching or refreshing if the cached one is
    /// absent or within the refresh-skew window of expiry.
    ///
    /// Concurrent callers that arrive during a refresh serialize behind a single
    /// in-flight fetch (single-flight de-duplication), bounded by the HTTP
    /// client's timeout — a slow IdP therefore stalls concurrent token consumers
    /// for at most that timeout rather than triggering a fetch storm.
    ///
    /// # Errors
    /// Returns [`Error::Auth`] if the endpoint rejects the credentials
    /// (401/403, e.g. `invalid_client`); [`Error::Http`] for other non-success
    /// statuses (5xx/429 stay retriable); [`Error::Connection`] if the endpoint
    /// is unreachable; [`Error::Timeout`] if the fetch times out;
    /// [`Error::InvalidRequest`] if the request cannot be built or the
    /// endpoint's TLS certificate cannot be verified; [`Error::Json`] if the
    /// response cannot be parsed.
    pub async fn token(&self) -> Result<String> {
        let mut guard = self.inner.cache.lock().await;
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.deadline
        {
            return Ok(cached.token.clone());
        }

        let response = self.fetch().await?;
        let ttl = effective_ttl(response.expires_in);
        let token = response.access_token;
        *guard = Some(Cached {
            token: token.clone(),
            deadline: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(token)
    }

    async fn fetch(&self) -> Result<TokenResponse> {
        let config = &self.inner.config;
        if let Some(reason) = &config.invalid {
            return Err(Error::InvalidRequest(reason.clone()));
        }
        let mut params = vec![("grant_type", "client_credentials")];
        if config.client_auth == ClientAuth::Post {
            params.push(("client_id", config.client_id.as_str()));
            params.push(("client_secret", config.client_secret.as_str()));
        }
        if let Some(scope) = &config.scope {
            params.push(("scope", scope.as_str()));
        }
        if let Some(audience) = &config.audience {
            params.push(("audience", audience.as_str()));
        }

        // A send failure means the IdP was unreachable — retriable transport,
        // not a credential rejection. The per-request timeout bounds the fetch
        // even if the client was built without one.
        let mut request = self
            .inner
            .http
            .post(&config.token_url)
            .timeout(FETCH_TIMEOUT)
            .form(&params);
        // Okta takes the credentials as HTTP Basic. The other presets put
        // them in the body.
        if config.client_auth == ClientAuth::Basic {
            request = request.basic_auth(&config.client_id, Some(&config.client_secret));
        }
        let response = request
            .send()
            .await
            .map_err(|e| send_failure(e, &canton_core::redact_url(&config.token_url)))?;

        // A credential rejection (401/403, e.g. `invalid_client`) is a definite
        // auth failure; other non-success statuses keep their code so 5xx/429
        // stay retriable via the shared error model.
        if !response.status().is_success() {
            let status = response.status().as_u16();
            if response.status().is_redirection() {
                // Not followed (see `new`): the secret stays with the endpoint
                // it was configured for, and the caller hears why.
                let target = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("<no Location header>");
                let url = canton_core::redact_url(&config.token_url);
                return Err(Error::Auth(format!(
                    "token endpoint {url} answered http {status} redirecting to {target}; \
                     a redirect is refused because following it would send the client \
                     secret elsewhere"
                )));
            }
            let body = read_body(response, ERROR_BODY_CAP)
                .await
                .unwrap_or_else(|e| format!("<body not read: {e}>"));
            if matches!(status, 401 | 403) {
                return Err(Error::Auth(format!(
                    "token endpoint rejected the credentials (http {status}): {body}"
                )));
            }
            return Err(Error::http(status, body));
        }

        let body = read_body(response, TOKEN_BODY_CAP).await?;
        serde_json::from_str::<TokenResponse>(&body).map_err(Error::from)
    }
}

/// What `reqwest` says about a failed send, by type. Separated from the error
/// so the verdict below can be tested on the strings it reads, which are the
/// only place a TLS failure shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendFailure {
    Timeout,
    Builder,
    /// Everything else: the connection itself failed, and the chain says how.
    Connect,
}

fn send_failure(e: reqwest::Error, url: &str) -> Error {
    let kind = if e.is_timeout() {
        SendFailure::Timeout
    } else if e.is_builder() {
        SendFailure::Builder
    } else {
        SendFailure::Connect
    };
    // Without the URL reqwest prints into its own message: the verdict below
    // is read off the text, and a token URL with "certificate" in its host or
    // path would otherwise decide it. `url` is the redacted form for the
    // message.
    classify_send(kind, url, &canton_core::chain(&e.without_url()))
}

fn classify_send(kind: SendFailure, url: &str, detail: &str) -> Error {
    match kind {
        SendFailure::Timeout => return Error::Timeout,
        SendFailure::Builder => {
            return Error::InvalidRequest(format!(
                "the token request for {url} could not be built: {detail}"
            ));
        }
        SendFailure::Connect => {}
    }
    // reqwest does not expose a typed TLS error. The chain is the only place
    // a certificate failure shows. Only that: a handshake that ends early
    // ("tls handshake eof") is the peer hanging up, which a restart or a
    // rolling deploy does, and it passes.
    let lower = detail.to_ascii_lowercase();
    if lower.contains("certificate") {
        return Error::InvalidRequest(format!(
            "the token endpoint {url} has a TLS certificate that could not be verified: {detail}"
        ));
    }
    Error::Connection(format!("token request to {url} failed: {detail}"))
}

/// A token response is a few kilobytes of JSON; anything larger is not one.
const TOKEN_BODY_CAP: usize = 64 * 1024;
/// How much of an error body is kept for the message.
const ERROR_BODY_CAP: usize = 8 * 1024;

/// Read a response body, refusing one that declares or grows past `cap`, so
/// an endpoint (or whatever answers in its place) cannot make the caller
/// allocate without bound.
async fn read_body(mut response: reqwest::Response, cap: usize) -> Result<String> {
    if let Some(declared) = response
        .content_length()
        .filter(|declared| usize::try_from(*declared).map_or(true, |n| n > cap))
    {
        {
            return Err(Error::UnexpectedResponse(format!(
                "token endpoint answered with a {declared}-byte body, above the {cap}-byte limit"
            )));
        }
    }
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| {
        if e.is_timeout() {
            return Error::Timeout;
        }
        Error::Connection(format!(
            "reading token response failed: {}",
            canton_core::chain(&e.without_url())
        ))
    })? {
        if buffer.len() + chunk.len() > cap {
            return Err(Error::UnexpectedResponse(format!(
                "token endpoint answered with a body above the {cap}-byte limit"
            )));
        }
        buffer.extend_from_slice(&chunk);
    }
    String::from_utf8(buffer).map_err(|e| {
        Error::UnexpectedResponse(format!(
            "token endpoint answered with a body that is not UTF-8: {e}"
        ))
    })
}

/// Lets a [`TokenProvider`] back the SDK's shared [`canton_core::Auth`] without
/// `canton-core` depending on this crate: `Config::with_oidc(provider)` stores
/// it as an `Arc<dyn TokenSource>`.
impl TokenSource for TokenProvider {
    fn fetch_bearer(&self) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + '_>> {
        Box::pin(async move { self.token().await.map(Some) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> OidcConfig {
        OidcConfig::new("http://idp.example/token", "my-client", "TOP-SECRET-VALUE")
    }

    /// A send that never got an answer is a transport fault, not a rejected
    /// credential.
    #[test]
    fn a_failed_send_is_not_reported_as_a_credential_rejection() {
        let url = "https://idp.example/token";

        let tls = classify_send(
            SendFailure::Connect,
            url,
            "invalid peer certificate: UnknownIssuer",
        );
        assert!(matches!(tls, Error::InvalidRequest(_)), "{tls:?}");
        assert!(!tls.is_retriable(), "retrying cannot fix the certificate");

        let refused = classify_send(
            SendFailure::Connect,
            url,
            "connection refused (os error 61)",
        );
        assert!(matches!(refused, Error::Connection(_)), "{refused:?}");
        assert!(refused.is_retriable(), "{refused}");

        let builder = classify_send(SendFailure::Builder, url, "builder error");
        assert!(matches!(builder, Error::InvalidRequest(_)), "{builder:?}");

        // The peer hanging up in the middle of the handshake is not a verdict
        // on its certificate: a load balancer restarting does it.
        let hung_up = classify_send(
            SendFailure::Connect,
            url,
            "client error (Connect): tls handshake eof",
        );
        assert!(matches!(hung_up, Error::Connection(_)), "{hung_up:?}");
        assert!(hung_up.is_retriable(), "{hung_up}");
    }

    #[test]
    fn effective_ttl_subtracts_skew_and_clamps() {
        assert_eq!(effective_ttl(3600), 3600 - REFRESH_SKEW);
        // Missing/zero expires_in uses the default lifetime.
        assert_eq!(effective_ttl(0), DEFAULT_TTL_SECS - REFRESH_SKEW);
        // A tiny lifetime never collapses below 1.
        assert_eq!(effective_ttl(10), 1);
    }

    #[test]
    fn huge_expires_in_is_clamped_and_never_overflows() {
        // A buggy/hostile IdP reporting a giant expires_in must not panic when
        // the cache deadline is computed.
        for expires_in in [u64::MAX, 1_000_000_000_000_000_000] {
            assert_eq!(
                effective_ttl(expires_in),
                MAX_TTL_SECS,
                "clamped to the max"
            );
        }
        // Whatever the input, the ttl is bounded and the deadline the client
        // computes never overflows (the bug this guards against).
        for expires_in in [0, 10, 3600, MAX_TTL_SECS + 1, u64::MAX] {
            let ttl = effective_ttl(expires_in);
            assert!(ttl <= MAX_TTL_SECS);
            let _deadline = std::time::Instant::now() + std::time::Duration::from_secs(ttl);
        }
    }

    #[test]
    fn debug_redacts_the_client_secret() {
        let rendered = format!("{:?}", sample_config());
        assert!(
            !rendered.contains("TOP-SECRET-VALUE"),
            "client_secret must never appear in Debug output: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("my-client"));
    }

    /// The dedicated `client_secret` field is not the only way a secret gets
    /// into this type. Providers that take client credentials as basic auth are
    /// configured as `https://id:secret@idp/token`, and that URL was being
    /// printed whole.
    #[test]
    fn debug_redacts_a_secret_carried_in_the_token_url() {
        let config = OidcConfig::new(
            "https://my-client:URL-EMBEDDED-SECRET@idp.example/realms/r/token",
            "my-client",
            "TOP-SECRET-VALUE",
        );
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains("URL-EMBEDDED-SECRET"),
            "leaked via the token url: {rendered}"
        );
        assert!(
            rendered.contains("idp.example"),
            "should keep the provider host: {rendered}"
        );
    }

    #[test]
    fn provider_debug_does_not_leak_the_secret() {
        let rendered = format!("{:?}", TokenProvider::new(sample_config()));
        assert!(!rendered.contains("TOP-SECRET-VALUE"), "{rendered}");
    }

    #[test]
    fn presets_build_the_expected_token_urls() {
        assert_eq!(
            OidcConfig::keycloak("http://kc:8082/", "AppProvider", "c", "s").token_url,
            "http://kc:8082/realms/AppProvider/protocol/openid-connect/token"
        );
        assert_eq!(
            OidcConfig::auth0("my.eu.auth0.com", "https://ledger.example", "c", "s").token_url,
            "https://my.eu.auth0.com/oauth/token"
        );
        assert_eq!(
            OidcConfig::okta("my.okta.com", "default", "c", "s").token_url,
            "https://my.okta.com/oauth2/default/v1/token"
        );
    }

    /// `token()` on a config the preset refused: `InvalidRequest`, and the
    /// endpoint (unreachable here) is never asked.
    async fn refused(config: OidcConfig) -> bool {
        matches!(
            TokenProvider::new(config).token().await,
            Err(Error::InvalidRequest(_))
        )
    }

    /// A realm or an authorization server that would not stay one segment of
    /// the token URL is refused before anything is sent: `AppProvider/../master`
    /// asked the `master` realm, and an Okta `auth_server` of `.` reached the
    /// org authorization server.
    #[tokio::test]
    async fn a_realm_or_an_auth_server_that_would_move_the_path_is_refused() {
        for value in [
            "AppProvider/../master",
            r"..\master",
            "%2e%2e",
            ".%2E",
            "..",
            ".",
            "",
            "AppProvider?x=",
            "AppProvider#",
            "App\tProvider",
        ] {
            assert!(
                refused(OidcConfig::keycloak("http://127.0.0.1:1", value, "c", "s")).await,
                "realm {value:?}"
            );
            assert!(
                refused(OidcConfig::okta("127.0.0.1:1", value, "c", "s")).await,
                "auth server {value:?}"
            );
        }
    }

    /// Any other realm is sent as it was in 0.3.3: a name with a space, one
    /// already percent-encoded, one with a dot inside.
    #[test]
    fn an_ordinary_realm_is_sent_as_given() {
        for realm in ["App Provider", "App%20Provider", "my.realm", "my%2erealm"] {
            let config = OidcConfig::keycloak("http://kc:8082", realm, "c", "s");
            assert_eq!(
                config.token_url,
                format!("http://kc:8082/realms/{realm}/protocol/openid-connect/token")
            );
            assert!(config.invalid.is_none(), "{realm:?}");
        }
    }

    /// A realm or an authorization server read from a file keeps working:
    /// surrounding whitespace is trimmed, as it is from the base URL, before
    /// the check and before the URL is built.
    #[test]
    fn a_realm_or_an_auth_server_is_trimmed() {
        for realm in ["AppProvider\n", "AppProvider\r\n", "\tAppProvider"] {
            let config = OidcConfig::keycloak("http://kc:8082", realm, "c", "s");
            assert_eq!(
                config.token_url,
                "http://kc:8082/realms/AppProvider/protocol/openid-connect/token"
            );
            assert!(config.invalid.is_none(), "{realm:?}");
        }
        let config = OidcConfig::okta("dev-1.okta.com", "default\r\n", "c", "s");
        assert_eq!(
            config.token_url,
            "https://dev-1.okta.com/oauth2/default/v1/token"
        );
        assert!(config.invalid.is_none());
    }

    /// Credentials put in front of a preset's domain are not repeated by the
    /// refusal, which `Debug` and `token()` both show.
    #[tokio::test]
    async fn a_refused_domain_does_not_show_its_credentials() {
        for domain in [
            "id:s3cret@dev-1.okta.com",
            "https://id:s3cret@dev-1.okta.com",
        ] {
            let config = OidcConfig::okta(domain, "default", "c", "s");
            assert!(!format!("{config:?}").contains("s3cret"), "{domain}");
            match TokenProvider::new(config).token().await {
                Err(error) => assert!(!error.to_string().contains("s3cret"), "{error}"),
                Ok(_) => panic!("{domain}: a refused domain issued a token"),
            }
        }
    }

    /// A domain pasted with its scheme names the same host; a domain that
    /// would move the host or the path is refused before anything is sent.
    #[tokio::test]
    async fn a_domain_is_a_bare_host() {
        assert_eq!(
            OidcConfig::okta("https://dev-1.okta.com/", "default", "c", "s").token_url,
            "https://dev-1.okta.com/oauth2/default/v1/token"
        );
        assert_eq!(
            OidcConfig::auth0("HTTP://my.eu.auth0.com", "aud", "c", "s").token_url,
            "https://my.eu.auth0.com/oauth/token"
        );
        for domain in [
            r"evil.example\.okta.com",
            "dev-1.okta.com#",
            "dev-1.okta.com?",
            "user@evil.example",
            "dev-1.okta.com/extra",
            "",
        ] {
            assert!(
                refused(OidcConfig::okta(domain, "default", "c", "s")).await,
                "okta {domain:?}"
            );
            assert!(
                refused(OidcConfig::auth0(domain, "aud", "c", "s")).await,
                "auth0 {domain:?}"
            );
        }
    }

    #[test]
    fn with_scope_sets_the_scope() {
        let config = OidcConfig::new("http://idp/token", "c", "s").with_scope("openid profile");
        assert_eq!(config.scope.as_deref(), Some("openid profile"));
    }
}
