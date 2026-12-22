use std::collections::HashMap;
use std::env;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Response};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, warn};

const CF_ACCESS_HEADER: &str = "cf-access-jwt-assertion";
const JWKS_TTL: Duration = Duration::from_secs(3600);
const JWKS_MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const JWT_LEEWAY_SECS: u64 = 60;

const UNCONFIGURED_MSG: &str =
    "Cloudflare Access is not configured yet. Set CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD.";

const UNCONFIGURED_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>InkPrep — Setup Needed</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.svg">
  <link rel="stylesheet" href="/style.css">
</head>
<body>
  <main class="shell">
    <section class="card setup-card">
      <div class="wordmark">InkPrep</div>
      <h1>Cloudflare Access is not configured yet</h1>
      <p class="subtitle">To keep your photos private, InkPrep stays locked until <code>CF_ACCESS_TEAM_DOMAIN</code> and <code>CF_ACCESS_AUD</code> are set.</p>
    </section>
  </main>
</body>
</html>
"#;

#[derive(Debug, Clone)]
pub enum AuthMode {
    /// Local dev only (when REQUIRE_CF_ACCESS=false)
    Disabled,
    /// Fail-closed: REQUIRE_CF_ACCESS=true but team domain / AUD missing -> 503
    Unconfigured,
    /// Strictly verify Cf-Access-Jwt-Assertion against Cloudflare JWKS + AUD + ISS
    Enforced {
        team_domain: String,
        aud: String,
        jwks_url: String,
    },
}

impl AuthMode {
    pub fn from_env() -> Self {
        let require = parse_require_cf_access(env::var("REQUIRE_CF_ACCESS").ok().as_deref());
        if !require {
            return Self::Disabled;
        }

        let raw_domain = env::var("CF_ACCESS_TEAM_DOMAIN").unwrap_or_default();
        let aud = env::var("CF_ACCESS_AUD")
            .unwrap_or_default()
            .trim()
            .to_owned();

        match (normalize_team_domain(&raw_domain), aud.is_empty()) {
            (Some(team_domain), false) => {
                let jwks_url = format!("https://{team_domain}/cdn-cgi/access/certs");
                Self::Enforced {
                    team_domain,
                    aud,
                    jwks_url,
                }
            }
            _ => Self::Unconfigured,
        }
    }
}

pub fn normalize_team_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let without_scheme = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("HTTPS://"))
    {
        rest
    } else if let Some(rest) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
    {
        rest
    } else {
        trimmed
    };

    let host = without_scheme.trim_end_matches('/').trim();
    if host.is_empty() || host.contains('/') || host.contains(char::is_whitespace) {
        return None;
    }

    Some(host.to_ascii_lowercase())
}

fn parse_require_cf_access(raw: Option<&str>) -> bool {
    let Some(val) = raw else {
        return true;
    };
    let normalized = val.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    match normalized.as_str() {
        "false" | "0" | "no" | "off" => false,
        "true" | "1" | "yes" | "on" => true,
        other => {
            warn!(
                value = other,
                "unrecognized REQUIRE_CF_ACCESS value; defaulting to true (fail-closed)"
            );
            true
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub email: Option<String>,
}

struct CachedJwks {
    keys: HashMap<String, DecodingKey>,
    fetched_at: Instant,
}

struct RefreshState {
    last_attempt: Option<Instant>,
    last_fetch_error: Option<String>,
}

pub struct AuthState {
    mode: AuthMode,
    client: reqwest::Client,
    cache: RwLock<Option<CachedJwks>>,
    refresh_lock: Mutex<RefreshState>,
}

impl AuthState {
    pub fn new(mode: AuthMode) -> Self {
        let client = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .expect("build reqwest client");
        Self {
            mode,
            client,
            cache: RwLock::new(None),
            refresh_lock: Mutex::new(RefreshState {
                last_attempt: None,
                last_fetch_error: None,
            }),
        }
    }

    pub fn mode(&self) -> &AuthMode {
        &self.mode
    }

    async fn get_decoding_key(&self, jwks_url: &str, kid: &str) -> Result<DecodingKey, AuthError> {
        // Fast path: valid cache contains key.
        {
            let guard = self.cache.read().await;
            if let Some(cached) = guard.as_ref()
                && cached.fetched_at.elapsed() < JWKS_TTL
                && let Some(key) = cached.keys.get(kid)
            {
                return Ok(key.clone());
            }
        }

        // Slow path: serialize JWKS refreshes with a dedicated mutex so cache.write()
        // is never held across the network fetch.
        let mut refresh = self.refresh_lock.lock().await;

        // Double-check cache in case another task just refreshed it.
        let stale_key = {
            let guard = self.cache.read().await;
            if let Some(cached) = guard.as_ref() {
                if let Some(key) = cached.keys.get(kid) {
                    if cached.fetched_at.elapsed() < JWKS_TTL {
                        return Ok(key.clone());
                    }
                    Some(key.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };

        // Respect 30s cooldown on repeated refreshes while preserving error distinction.
        if let Some(last) = refresh.last_attempt
            && last.elapsed() < JWKS_MIN_REFRESH_INTERVAL
        {
            if let Some(ref fetch_err) = refresh.last_fetch_error {
                if let Some(key) = stale_key {
                    warn!(
                        kid = %kid,
                        error = %fetch_err,
                        "JWKS refresh in cooldown after fetch failure; falling back to stale cached key"
                    );
                    return Ok(key);
                }
                return Err(AuthError::JwksFetch(fetch_err.clone()));
            }
            return Err(AuthError::UnknownKeyId);
        }

        refresh.last_attempt = Some(Instant::now());

        match self.fetch_jwks(jwks_url).await {
            Ok(keys) => {
                refresh.last_fetch_error = None;
                let found = keys.get(kid).cloned();
                {
                    let mut cache_guard = self.cache.write().await;
                    *cache_guard = Some(CachedJwks {
                        keys,
                        fetched_at: Instant::now(),
                    });
                }
                found.ok_or(AuthError::UnknownKeyId)
            }
            Err(err) => {
                let msg = match &err {
                    AuthError::JwksFetch(m) => m.clone(),
                    other => other.reason().to_owned(),
                };
                refresh.last_fetch_error = Some(msg.clone());
                if let Some(key) = stale_key {
                    warn!(
                        kid = %kid,
                        error = %msg,
                        "JWKS refresh failed; falling back to stale cached key"
                    );
                    return Ok(key);
                }
                Err(err)
            }
        }
    }

    async fn fetch_jwks(&self, jwks_url: &str) -> Result<HashMap<String, DecodingKey>, AuthError> {
        let resp = self
            .client
            .get(jwks_url)
            .send()
            .await
            .map_err(|e| AuthError::JwksFetch(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(AuthError::JwksFetch(format!(
                "JWKS endpoint returned HTTP {}",
                resp.status()
            )));
        }

        let doc: JwksDocument = resp
            .json()
            .await
            .map_err(|e| AuthError::JwksFetch(e.to_string()))?;

        let mut map = HashMap::new();
        for jwk in doc.keys {
            if jwk.kty.as_deref() != Some("RSA") {
                continue;
            }
            if let (Some(kid), Some(n), Some(e)) = (jwk.kid, jwk.n, jwk.e) {
                match DecodingKey::from_rsa_components(&n, &e) {
                    Ok(key) => {
                        map.insert(kid, key);
                    }
                    Err(err) => {
                        warn!(kid = %kid, error = %err, "ignoring invalid RSA JWK");
                    }
                }
            }
        }

        if map.is_empty() {
            return Err(AuthError::JwksFetch(
                "JWKS document contained no usable RSA keys".to_owned(),
            ));
        }

        Ok(map)
    }

    async fn verify_token(
        &self,
        token: &str,
        team_domain: &str,
        aud: &str,
        jwks_url: &str,
    ) -> Result<AuthenticatedUser, AuthError> {
        let header = decode_header(token).map_err(|e| AuthError::InvalidToken(e.to_string()))?;
        if header.alg != Algorithm::RS256 {
            return Err(AuthError::InvalidToken(format!(
                "unexpected algorithm {:?}",
                header.alg
            )));
        }
        let kid = header.kid.ok_or(AuthError::MissingKeyId)?;

        let key = self.get_decoding_key(jwks_url, &kid).await?;

        let expected_iss = format!("https://{team_domain}");
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = JWT_LEEWAY_SECS;
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.set_issuer(&[expected_iss.as_str()]);
        validation.set_audience(&[aud]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);

        let token_data = decode::<CfAccessClaims>(token, &key, &validation)
            .map_err(|e| AuthError::InvalidToken(e.to_string()))?;

        if token_data.claims.iss != expected_iss || !token_data.claims.aud.contains(aud) {
            return Err(AuthError::InvalidToken("claim mismatch".to_owned()));
        }

        Ok(AuthenticatedUser {
            email: token_data.claims.email,
        })
    }
}

#[derive(Debug, Deserialize)]
struct JwksDocument {
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum AudClaim {
    Single(String),
    Multiple(Vec<String>),
}

impl AudClaim {
    fn contains(&self, expected: &str) -> bool {
        match self {
            Self::Single(s) => s == expected,
            Self::Multiple(list) => list.iter().any(|s| s == expected),
        }
    }
}

#[derive(Debug, Deserialize)]
struct CfAccessClaims {
    aud: AudClaim,
    iss: String,
    #[allow(dead_code)]
    exp: u64,
    #[allow(dead_code)]
    nbf: Option<u64>,
    email: Option<String>,
}

#[derive(Debug)]
enum AuthError {
    MissingKeyId,
    UnknownKeyId,
    JwksFetch(String),
    InvalidToken(String),
}

impl AuthError {
    fn reason(&self) -> &str {
        match self {
            Self::MissingKeyId => "missing kid header",
            Self::UnknownKeyId => "unknown kid",
            Self::JwksFetch(_) => "jwks fetch error",
            Self::InvalidToken(_) => "invalid jwt",
        }
    }
}

pub async fn require_cf_access(
    State(auth): State<Arc<AuthState>>,
    mut req: Request,
    next: Next,
) -> Response {
    match auth.mode() {
        AuthMode::Disabled => next.run(req).await,
        AuthMode::Unconfigured => {
            if req.method() == Method::GET
                && matches!(req.uri().path(), "/style.css" | "/favicon.svg")
            {
                next.run(req).await
            } else {
                unconfigured_response(&req)
            }
        }
        AuthMode::Enforced {
            team_domain,
            aud,
            jwks_url,
        } => {
            let token = match req.headers().get(CF_ACCESS_HEADER) {
                Some(val) => match val.to_str() {
                    Ok(s) if !s.trim().is_empty() => s.trim(),
                    _ => return forbidden_response("Invalid Cloudflare Access assertion."),
                },
                None => return forbidden_response("Missing Cloudflare Access assertion."),
            };

            match auth.verify_token(token, team_domain, aud, jwks_url).await {
                Ok(user) => {
                    if let Some(ref email) = user.email {
                        debug!(email = %email, path = %req.uri().path(), "authenticated request");
                    }
                    req.extensions_mut().insert(user);
                    next.run(req).await
                }
                Err(err) => {
                    match &err {
                        AuthError::JwksFetch(msg) => {
                            warn!(error = %msg, "failed to fetch Cloudflare Access JWKS");
                        }
                        AuthError::InvalidToken(msg) => {
                            debug!(error = %msg, path = %req.uri().path(), "rejected Cloudflare Access JWT");
                        }
                        _ => {
                            debug!(reason = err.reason(), path = %req.uri().path(), "rejected Cloudflare Access JWT");
                        }
                    }
                    forbidden_response("Invalid Cloudflare Access assertion.")
                }
            }
        }
    }
}

fn unconfigured_response(req: &Request) -> Response {
    let wants_html = req.method() == Method::GET
        && req.uri().path() == "/"
        && req
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|accept| accept.contains("text/html"));

    let mut resp = if wants_html {
        (StatusCode::SERVICE_UNAVAILABLE, Html(UNCONFIGURED_HTML)).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": UNCONFIGURED_MSG })),
        )
            .into_response()
    };
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn forbidden_response(msg: &str) -> Response {
    let mut resp = (StatusCode::FORBIDDEN, Json(json!({ "error": msg }))).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}
