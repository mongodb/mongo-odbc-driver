use futures::future::FutureExt;
use mongodb::options::oidc::{Callback, CallbackContext, IdpServerResponse};
use openidconnect::{
    AsyncHttpClient, AuthorizationCode, ClientId, ConfigurationError, CsrfToken, HttpClientError,
    HttpResponse, IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge, RedirectUrl,
    RefreshToken, RequestTokenError, Scope,
    core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
    http, url,
};
use reqwest::{Client, redirect};
use rfc8252_http_server::{OidcResponseParams, start};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{
        LazyLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};
use tokio::{
    sync::{Mutex, mpsc},
    time::{self, Duration},
};

const DEFAULT_REDIRECT_URI: &str = "http://localhost:27097/redirect";
const DEFAULT_SLEEP_DURATION: Duration = Duration::from_secs(5 * 60); // from_mins is unstable, so we use from_secs with a multiplication. The multiplication is performed at compile time, anyway
const OFFLINE_ACCESS_SCOPE: &str = "offline_access";
const OPENID_SCOPE: &str = "openid";

// The browser login's redirect listener binds a fixed port, so only one login can run at a time.
static BROWSER_LOGIN: Mutex<()> = Mutex::const_new(());

// The driver keeps OIDC tokens in the Callback it authenticates with, so every Client for an
// identity gets a clone of the same Callback. Otherwise each new Client would log in through the
// browser again.
static LOGINS: LazyLock<std::sync::Mutex<HashMap<OidcIdentity, Login>>> =
    LazyLock::new(Default::default);
static NEXT_LOGIN_ID: AtomicU64 = AtomicU64::new(0);

/// The login every Client for an identity shares.
struct Login {
    // Tells it apart from a login shared after this one was forgotten.
    id: u64,
    callback: Callback,
}

/// Who a shared OIDC login belongs to: it's only reused for the same cluster and user.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OidcIdentity {
    // The cluster's hosts as written in the connection string, or "srv:<host>" for an SRV record,
    // lowercased. A set, since the same hosts in another order are the same cluster.
    hosts: BTreeSet<String>,
    // None when the connection string has no user, like Power BI's empty one.
    username: Option<String>,
}

impl OidcIdentity {
    pub(crate) fn new(hosts: impl IntoIterator<Item = String>, username: Option<String>) -> Self {
        Self {
            hosts: hosts.into_iter().map(|h| h.to_lowercase()).collect(),
            username,
        }
    }
}

/// The shared login a Client got.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedLogin {
    identity: OidcIdentity,
    // Tells it apart from a login shared after this one was forgotten.
    id: u64,
}

/// Returns the human flow callback that every Client for `identity` shares, and which login it is.
pub(crate) fn human_callback_for(identity: OidcIdentity) -> (Callback, SharedLogin) {
    let mut logins = LOGINS.lock().unwrap_or_else(PoisonError::into_inner);
    let login = logins.entry(identity.clone()).or_insert_with(|| Login {
        id: NEXT_LOGIN_ID.fetch_add(1, Ordering::Relaxed),
        callback: Callback::human(|c| async move { oidc_call_back(c).await }.boxed()),
    });
    let id = login.id;
    (login.callback.clone(), SharedLogin { identity, id })
}

/// Stops sharing `login`, so the next Client for its identity logs in again. Clients already using
/// it keep it, and a newer login for the identity stays shared.
pub(crate) fn forget_login(login: &SharedLogin) {
    let mut logins = LOGINS.lock().unwrap_or_else(PoisonError::into_inner);
    if logins
        .get(&login.identity)
        .is_some_and(|shared| shared.id == login.id)
    {
        logins.remove(&login.identity);
    }
}

#[derive(Debug)]
pub enum Error {
    ClientBuild(reqwest::Error),
    CodeExchange(ConfigurationError),
    IssuerUriMustBeHttps(String),
    AuthUrlMustBeHttps(String),
    TokenEndpointMustBeHttps(String),
    JwksUriMustBeHttps(String),
    NoIdpServerInfo,
    NoRefreshToken,
    CsrfMismatch,
    HumanFlowUnsupported,
    Timedout,
    Other(String),
}

impl From<Error> for mongodb::error::Error {
    fn from(e: Error) -> Self {
        mongodb::error::Error::custom(e)
    }
}

/// Rejects non-`https` endpoints found in the (untrusted) provider metadata.
///
/// # Errors
/// Returns [`Error::TokenEndpointMustBeHttps`] or [`Error::JwksUriMustBeHttps`] if the
/// respective endpoint does not use the `https` scheme, carrying the offending scheme
/// for diagnostics.
fn validate_provider_metadata_urls(provider_metadata: &CoreProviderMetadata) -> Result<(), Error> {
    if let Some(token_endpoint) = provider_metadata.token_endpoint()
        && token_endpoint.url().scheme() != "https"
    {
        return Err(Error::TokenEndpointMustBeHttps(
            token_endpoint.url().scheme().to_string(),
        ));
    }
    if provider_metadata.jwks_uri().url().scheme() != "https" {
        return Err(Error::JwksUriMustBeHttps(
            provider_metadata.jwks_uri().url().scheme().to_string(),
        ));
    }
    Ok(())
}

/// Rejects a generated authorization URL that does not use the `https` scheme.
///
/// # Errors
/// Returns [`Error::AuthUrlMustBeHttps`] if `auth_url`'s scheme is not `https`,
/// carrying the offending scheme for diagnostics.
fn validate_auth_url(auth_url: &url::Url) -> Result<(), Error> {
    if auth_url.scheme() != "https" {
        return Err(Error::AuthUrlMustBeHttps(auth_url.scheme().to_string()));
    }
    Ok(())
}

/// Creates an async HTTP client backed by reqwest for openidconnect.
fn async_http_client() -> Result<ReqwestAsyncClient, reqwest::Error> {
    // HTTPS client for upstream requests
    //
    // Note: Redirects should _not_ be enabled as they are susceptible to SSRF vulnerabilities
    let client = Client::builder()
        .redirect(redirect::Policy::none())
        .build()?;
    Ok(ReqwestAsyncClient(client))
}

/// Wrapper around a reqwest client for use with openidconnect.
///
/// Note: This is shamelessly copied from the `oauth2-reqwest` crate since that
/// crate is neither stable nor will fix the dependency on an outdated version
/// of reqwest.
///
/// Original source: <https://github.com/ramosbugs/oauth2-rs/blob/72ce74401c26eb4dc85dcbfde587bbcfc149e3ae/oauth2-reqwest/src/lib.rs#L119>
/// Original license: MIT
#[derive(Debug, Clone)]
struct ReqwestAsyncClient(Client);

impl<'c> AsyncHttpClient<'c> for ReqwestAsyncClient {
    type Error = HttpClientError<reqwest::Error>;
    type Future =
        Pin<Box<dyn Future<Output = Result<HttpResponse, Self::Error>> + Send + Sync + 'c>>;

    fn call(&'c self, request: openidconnect::HttpRequest) -> Self::Future {
        Box::pin(async move {
            let response = self
                .0
                .execute(request.try_into().map_err(Box::new)?)
                .await
                .map_err(Box::new)?;

            let mut builder = http::Response::builder().status(response.status());
            #[cfg(not(target_arch = "wasm32"))]
            {
                builder = builder.version(response.version());
            }
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            builder
                .body(response.bytes().await.map_err(Box::new)?.to_vec())
                .map_err(HttpClientError::Http)
        })
    }
}

/// Executes the OIDC callback, choosing between refresh and full auth flow.
///
/// # Errors
/// Returns [`mongodb::error::Error`] if the flow times out or the underlying
/// [`do_refresh`] or [`do_auth_flow`] call fails.
pub async fn oidc_call_back(params: CallbackContext) -> mongodb::error::Result<IdpServerResponse> {
    // If there is a refresh token, we refresh, otherwise we do not
    if params.refresh_token.is_some() {
        match time::timeout(time_left(&params), do_refresh(params.clone())).await {
            Ok(Ok(response)) => return Ok(response),
            // The refresh token expired or was revoked. The driver would keep sending it and fail
            // every connection, so log in through the browser with the time that's left.
            // Not logging the error: it can include the token response.
            Ok(Err(_)) => log::warn!("OIDC refresh failed, logging in through the browser again"),
            Err(_) => return Err(Error::Timedout.into()),
        }
    }
    // do_auth_flow enforces the timeout itself, so it always stops its redirect listener.
    Ok(do_auth_flow(params).await?)
}

/// Time left before the driver's timeout for this callback, or the default if it set none.
fn time_left(params: &CallbackContext) -> Duration {
    params.timeout.map_or(DEFAULT_SLEEP_DURATION, |t| {
        t.saturating_duration_since(Instant::now())
    })
}

pub(crate) fn build_scopes(
    idp_info: &mongodb::options::oidc::IdpServerInfo,
    provider_metadata: &CoreProviderMetadata,
) -> impl Iterator<Item = Scope> {
    let mut requested_scopes = idp_info.request_scopes.clone().unwrap_or_default();
    // We always want to request OFFLINE_ACCESS, if supported by the IdP.
    requested_scopes.push(OFFLINE_ACCESS_SCOPE.to_string());
    // Always include the openid scope, even if it is not claimed by the IdP.
    let mut scopes = vec![OPENID_SCOPE.to_string()];
    let supported_scopes = provider_metadata
        .scopes_supported()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|s| s.to_string())
        .collect::<HashSet<_>>();
    if let Some(client_id) = &idp_info.client_id {
        // If the client_id is provided, we add the default scope for it.
        // This is necessary for Azure OIDC, which uses a special scope format.
        let client_id_default = format!("{client_id}/.default");
        if requested_scopes.contains(&client_id_default) {
            scopes.push(client_id_default);
        }
    }
    // If supported scopes is empty, we just assume reporting is not correct and attempt with what
    // is requested.
    if supported_scopes.is_empty() {
        scopes.extend(requested_scopes);
    } else {
        for scope in requested_scopes {
            if supported_scopes.contains(&scope) {
                scopes.push(scope);
            } else {
                log::warn!(
                    "Requested scope '{scope}' is not supported by the OIDC provider, skipping.",
                );
            }
        }
    }
    scopes.into_iter().map(Scope::new)
}

pub async fn do_auth_flow(params: CallbackContext) -> Result<IdpServerResponse, Error> {
    let deadline = time::Instant::now() + time_left(&params);
    let idp_info = params.idp_info.ok_or(Error::NoIdpServerInfo)?;
    let client_id = idp_info
        .client_id
        .clone()
        .ok_or(Error::HumanFlowUnsupported)?;
    let issuer_uri =
        IssuerUrl::new(idp_info.issuer.clone()).map_err(|e| Error::Other(e.to_string()))?;
    if issuer_uri.url().scheme() != "https" {
        return Err(Error::IssuerUriMustBeHttps(
            issuer_uri.url().scheme().to_string(),
        ));
    }
    let async_http_client = async_http_client().map_err(Error::ClientBuild)?;

    // Wait for any other browser login, but no longer than the driver allows this one.
    let _browser_login = time::timeout_at(deadline, BROWSER_LOGIN.lock())
        .await
        .map_err(|_| Error::Timedout)?;
    let (server, oidc_params_channel) = start().await;
    let login = browser_login(
        &idp_info,
        client_id,
        issuer_uri,
        &async_http_client,
        oidc_params_channel,
    );
    let result = time::timeout_at(deadline, login)
        .await
        .unwrap_or(Err(Error::Timedout));
    // Stop the listener on every path, errors and timeouts included, so the next login can bind
    // its port.
    server.stop(true).await;
    result
}

/// The part of [`do_auth_flow`] that runs while its redirect listener is up.
async fn browser_login(
    idp_info: &mongodb::options::oidc::IdpServerInfo,
    client_id: String,
    issuer_uri: IssuerUrl,
    async_http_client: &ReqwestAsyncClient,
    mut oidc_params_channel: mpsc::Receiver<std::result::Result<OidcResponseParams, String>>,
) -> Result<IdpServerResponse, Error> {
    // Use OpenID Connect Discovery to fetch the provider metadata.
    let provider_metadata = CoreProviderMetadata::discover_async(issuer_uri, async_http_client)
        .await
        .map_err(|e| Error::Other(e.to_string()))?;

    // The token and jwks_uri endpoints come from the (untrusted) discovery document.
    // Reject any non-`https` scheme before they are used for token exchange or key
    // retrieval. The authorization endpoint is validated via the generated auth URL below.
    validate_provider_metadata_urls(&provider_metadata)?;

    // Create an OpenID Connect client by specifying the client ID, client secret,
    // authorization URL and token URL.
    let client = CoreClient::from_provider_metadata(
        provider_metadata.clone(),
        ClientId::new(client_id.clone()),
        None,
    )
    // Set the URL the user will be redirected to after the authorization process.
    .set_redirect_uri(
        RedirectUrl::new(DEFAULT_REDIRECT_URI.to_string())
            .map_err(|e| Error::Other(e.to_string()))?,
    );

    // Generate a PKCE challenge.
    let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();

    let mut auth_url = client.authorize_url(
        CoreAuthenticationFlow::AuthorizationCode,
        CsrfToken::new_random,
        Nonce::new_random,
    );

    for scope in build_scopes(idp_info, &provider_metadata) {
        // There does not seem to be a way to do intersection without cloning the scope
        auth_url = auth_url.add_scope(scope);
    }
    // Generate the full authorization URL.
    let (auth_url, csrf_token, _nonce) = auth_url
        // Set the PKCE code challenge.
        .set_pkce_challenge(pkce_challenge)
        .url();

    // The authorization URL is opened via the OS protocol handler; reject any
    // non-`https` scheme first.
    validate_auth_url(&auth_url)?;

    open::that(auth_url.to_string()).map_err(|e| Error::Other(e.to_string()))?;
    // awaiting on the listener waits for an actual response
    // the poc used a out-of-process proxy server that forwarded the code via GET,
    // but this in process server allows us to just await on the auth_code, and response_csrf.
    let OidcResponseParams { code, state } = oidc_params_channel
        .recv()
        .await
        .ok_or_else(|| Error::Other("No response from OIDC server".to_string()))?
        .map_err(|e| Error::Other(e.to_string()))?;

    // Once the user has been redirected to the redirect URL, you'll have access to the
    // authorization code. For security reasons, your code should verify that the
    // `response_csrf` (`state`) parameter returned by the server matches `csrf_token`.
    if let Some(state) = state
        && state != *csrf_token.secret()
    {
        return Err(Error::CsrfMismatch);
    }

    // Now you can exchange it for an access token and ID token.
    // implementation must implement RFC9207
    let token_request = client
        .exchange_code(AuthorizationCode::new(code))
        .map_err(Error::CodeExchange)?
        // Set the PKCE code verifier.
        .set_pkce_verifier(pkce_verifier);

    let token_response = token_request
        .request_async(async_http_client)
        .await
        .map_err(|e| {
            let msg = match e {
                RequestTokenError::ServerResponse(provider_err) => {
                    format!("Server returned error response: {provider_err:?}")
                }
                RequestTokenError::Request(req) => {
                    format!("Request failed: {req:?}")
                }
                RequestTokenError::Parse(parse_err, res) => {
                    let body = match std::str::from_utf8(&res) {
                        Ok(text) => text.to_string(),
                        Err(_) => format!("{:?}", res),
                    };
                    format!("Failed to parse server response: {parse_err} [response={body:?}]")
                }
                RequestTokenError::Other(msg) => msg,
            };
            Error::Other(format!("OpenID Connect: code exchange failed: {msg}"))
        })?;

    // Extract the auth and refresh tokens, and the expiration duration in seconds
    let access_token = token_response.access_token().secret().to_string();
    let refresh_token = token_response
        .refresh_token()
        .map(|t| t.secret().to_string());
    let expires = token_response.expires_in();

    Ok(IdpServerResponse::builder()
        .access_token(access_token)
        .expires(expires.map(|e| Instant::now() + e))
        .refresh_token(refresh_token)
        .build())
}

pub async fn do_refresh(params: CallbackContext) -> Result<IdpServerResponse, Error> {
    let idp_info = params.idp_info.ok_or(Error::NoIdpServerInfo)?;
    let client_id = idp_info.client_id.ok_or(Error::HumanFlowUnsupported)?;
    let issuer_uri = IssuerUrl::new(idp_info.issuer).map_err(|e| Error::Other(e.to_string()))?;
    if issuer_uri.url().scheme() != "https" {
        return Err(Error::IssuerUriMustBeHttps(
            issuer_uri.url().scheme().to_string(),
        ));
    }
    let async_http_client = async_http_client().map_err(Error::ClientBuild)?;

    // Use OpenID Connect Discovery to fetch the provider metadata.
    let provider_metadata = CoreProviderMetadata::discover_async(issuer_uri, &async_http_client)
        .await
        .map_err(|e| Error::Other(e.to_string()))?;

    // The token and jwks_uri endpoints come from the (untrusted) discovery document.
    // Reject any non-`https` scheme before they are used for token exchange or key
    // retrieval. There is no authorization flow during refresh.
    validate_provider_metadata_urls(&provider_metadata)?;

    // Create an OpenID Connect client by specifying the client ID, client secret,
    // authorization URL and token URL.
    let client = CoreClient::from_provider_metadata(
        provider_metadata.clone(),
        ClientId::new(client_id),
        None,
    );

    // This function will never be called without a refresh token (to be checked in the driver function),
    // but we return an error to be explicit about the fact that we expect a refresh token.
    let sent_refresh_token = params.refresh_token.ok_or(Error::NoRefreshToken)?;
    let token_response = client
        .exchange_refresh_token(&RefreshToken::new(sent_refresh_token.clone()))
        .map_err(Error::CodeExchange)?
        .request_async(&async_http_client)
        .await
        .map_err(|e| {
            let msg = match e {
                RequestTokenError::ServerResponse(provider_err) => {
                    format!("Server returned error response: {provider_err:?}")
                }
                RequestTokenError::Request(req) => {
                    format!("Request failed: {req:?}")
                }
                RequestTokenError::Parse(parse_err, res) => {
                    let body = match std::str::from_utf8(&res) {
                        Ok(text) => text.to_string(),
                        Err(_) => format!("{:?}", res),
                    };
                    format!("Failed to parse server response: {parse_err} [response={body:?}]")
                }
                RequestTokenError::Other(msg) => msg,
            };
            Error::Other(format!("OpenID Connect: code exchange failed: {msg}"))
        })?;

    // Extract the auth and refresh tokens, and the expiration duration in seconds. Keep the
    // refresh token we sent when the IdP doesn't send a new one, since the driver replaces its
    // cached refresh token with ours.
    let access_token = token_response.access_token().secret().to_string();
    let refresh_token = token_response
        .refresh_token()
        .map(|t| t.secret().to_string())
        .or(Some(sent_refresh_token));
    let expires = token_response.expires_in();

    Ok(IdpServerResponse::builder()
        .access_token(access_token)
        .expires(expires.map(|e| Instant::now() + e))
        .refresh_token(refresh_token)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::options::oidc::IdpServerInfo;
    use openidconnect::{
        AuthUrl, EmptyAdditionalProviderMetadata, JsonWebKeySetUrl, ResponseTypes, TokenUrl,
        core::{CoreJwsSigningAlgorithm, CoreResponseType, CoreSubjectIdentifierType},
    };

    fn make_provider_metadata(
        jwks_uri: &str,
        token_endpoint: Option<&str>,
    ) -> CoreProviderMetadata {
        let metadata = CoreProviderMetadata::new(
            IssuerUrl::new("https://example.com".to_string()).unwrap(),
            AuthUrl::new("https://example.com/auth".to_string()).unwrap(),
            JsonWebKeySetUrl::new(jwks_uri.to_string()).unwrap(),
            vec![ResponseTypes::new(vec![CoreResponseType::Code])],
            vec![CoreSubjectIdentifierType::Public],
            vec![CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256],
            EmptyAdditionalProviderMetadata {},
        );
        if let Some(token_url) = token_endpoint {
            metadata.set_token_endpoint(Some(TokenUrl::new(token_url.to_string()).unwrap()))
        } else {
            metadata
        }
    }

    fn make_callback_context(issuer: &str) -> CallbackContext {
        CallbackContext::builder()
            .idp_info(Some(
                IdpServerInfo::builder()
                    .issuer(issuer.to_string())
                    .client_id(Some("client_id".to_string()))
                    .build(),
            ))
            .build()
    }

    // Validate Protocol Endpoints scheme as per https://datatracker.ietf.org/doc/html/rfc6749#section-3
    #[test]
    fn non_https_token_endpoint_is_rejected() {
        let metadata =
            make_provider_metadata("https://example.com/jwks", Some("http://example.com/token"));
        assert!(matches!(
            validate_provider_metadata_urls(&metadata),
            Err(Error::TokenEndpointMustBeHttps(ref s)) if s == "http"
        ));
    }

    #[test]
    fn non_https_jwks_uri_is_rejected() {
        let metadata =
            make_provider_metadata("http://example.com/jwks", Some("https://example.com/token"));
        assert!(matches!(
            validate_provider_metadata_urls(&metadata),
            Err(Error::JwksUriMustBeHttps(ref s)) if s == "http"
        ));
    }

    #[test]
    fn https_provider_metadata_is_accepted() {
        let metadata = make_provider_metadata(
            "https://example.com/jwks",
            Some("https://example.com/token"),
        );
        assert!(validate_provider_metadata_urls(&metadata).is_ok());
    }

    #[test]
    fn non_https_auth_url_is_rejected() {
        let u = url::Url::parse("http://example.com/auth").unwrap();
        assert!(matches!(
            validate_auth_url(&u),
            Err(Error::AuthUrlMustBeHttps(ref s)) if s == "http"
        ));
    }

    #[test]
    fn https_auth_url_is_accepted() {
        let u = url::Url::parse("https://example.com/auth").unwrap();
        assert!(validate_auth_url(&u).is_ok());
    }

    fn identity(hosts: &[&str], username: Option<&str>) -> OidcIdentity {
        OidcIdentity::new(
            hosts.iter().map(|h| h.to_string()),
            username.map(String::from),
        )
    }

    #[test]
    fn identity_ignores_host_order_and_case() {
        assert_eq!(
            identity(&["a.example.com:27017", "B.example.com:27017"], Some("u")),
            identity(&["b.example.com:27017", "A.EXAMPLE.COM:27017"], Some("u")),
        );
    }

    #[test]
    fn identity_differs_by_cluster_and_user() {
        let base = identity(&["a.example.com:27017"], Some("u"));
        assert_ne!(base, identity(&["b.example.com:27017"], Some("u")));
        assert_ne!(base, identity(&["srv:a.example.com"], Some("u")));
        assert_ne!(base, identity(&["a.example.com:27017"], Some("v")));
        assert_ne!(base, identity(&["a.example.com:27017"], None));
    }

    #[test]
    fn forget_login_only_forgets_its_own_login() {
        let id = identity(&["forget.example.com:27017"], Some("u"));
        let shared = || LOGINS.lock().unwrap().get(&id).map(|l| l.id);
        let (_, old) = human_callback_for(id.clone());
        forget_login(&old);
        assert_eq!(None, shared());
        let (_, new) = human_callback_for(id.clone());
        // A connection that used the old login fails after the new one is shared.
        forget_login(&old);
        assert_eq!(Some(new.id), shared());
    }

    #[tokio::test]
    async fn do_auth_flow_rejects_non_https_issuer() {
        // --- do_auth_flow issuer check (no network needed; fails before discovery) ---
        let ctx = make_callback_context("http://example.com");
        assert!(matches!(
            do_auth_flow(ctx).await,
            Err(Error::IssuerUriMustBeHttps(ref s)) if s == "http"
        ));
    }

    #[tokio::test]
    async fn do_refresh_rejects_non_https_issuer() {
        // --- do_refresh issuer check (no network needed; fails before discovery) ---
        let ctx = make_callback_context("http://example.com");
        assert!(matches!(
            do_refresh(ctx).await,
            Err(Error::IssuerUriMustBeHttps(ref s)) if s == "http"
        ));
    }
}
