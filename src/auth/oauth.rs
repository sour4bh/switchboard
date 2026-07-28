//! OAuth (PKCE) for Anthropic subscription accounts.
//!
//! **UNVERIFIED — this does not currently work.** The authorization step is
//! rejected with "Invalid request format" before a token is ever requested, so
//! the parameter contract below is wrong somewhere and no `Login` credential can
//! be created. The module is kept because it is self-contained and inert (the
//! refresher only touches `Login`-origin credentials, of which there are none),
//! not because it is finished. Use `auth = "passthrough"`.
//!
//! Reviving this means pinning down an undocumented contract by reading a
//! compiled binary — fragile, and it breaks whenever the official client
//! changes. For multi-subscription switching, evaluate claude-swap's approach
//! first: never act as an OAuth client, just swap which stored credential the
//! official CLI reads and let it authenticate itself.
//!
//! switchboard runs its own OAuth client rather than living off a CLI's tokens.
//! An imported credential shares a refresh token with the tool it came from, so
//! refreshing it risks invalidating that tool's session (see [`Origin`]). A
//! login here yields a token family nothing else holds, which switchboard can
//! keep alive indefinitely — and it lets a second subscription be added without
//! logging any other tool out first.
//!
//! The endpoints and client id below were **read out of the installed Claude
//! Code binary**, not guessed. To re-derive them:
//!
//! ```text
//! strings -a ~/.local/share/claude/versions/<v> | grep -E 'oauth|client_id'
//! ```
//!
//! [`Origin`]: crate::auth::store::Origin

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth::store::{Credential, Origin, Provider, Secret};

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// The client's registered redirect. It is a hosted page, not a loopback URI —
/// there is no localhost callback registered for this client — so the flow ends
/// with the user copying a code off that page rather than with a local listener.
const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
/// Only what a proxy needs. Notably absent: `org:create_api_key`, which mints a
/// *billable API key* — switchboard uses the subscription, never that.
const SCOPES: &str = "user:inference user:profile";

/// A PKCE verifier and its S256 challenge.
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn random_b64url(bytes: usize) -> anyhow::Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).context("no system entropy available for PKCE")?;
    Ok(URL_SAFE_NO_PAD.encode(&buf))
}

impl Pkce {
    pub fn generate() -> anyhow::Result<Pkce> {
        let verifier = random_b64url(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Ok(Pkce {
            verifier,
            challenge,
        })
    }
}

/// Percent-encode for a query value. Hand-rolled over the unreserved set rather
/// than pulling a form-encoding crate for two call sites.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The URL to open in a browser to authorize an account.
pub fn authorize_url(pkce: &Pkce, state: &str) -> String {
    format!(
        "{AUTHORIZE_URL}?code=true&client_id={}&response_type=code&redirect_uri={}\
         &scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        escape(CLIENT_ID),
        escape(REDIRECT_URI),
        escape(SCOPES),
        escape(&pkce.challenge),
        escape(state),
    )
}

/// A fresh `state` value to bind the authorization to this attempt.
pub fn new_state() -> anyhow::Result<String> {
    random_b64url(16)
}

/// Split what the user pastes back. The success page renders the authorization
/// code and state joined by `#`, but people paste the whole URL, just the code,
/// or the code with stray whitespace — accept all of those.
pub fn parse_pasted_code(pasted: &str) -> Option<(String, Option<String>)> {
    let raw = pasted.trim();
    // Tolerate a full redirect URL being pasted.
    let raw = match raw.split_once("code=") {
        Some((_, rest)) if raw.starts_with("http") => rest.split('&').next().unwrap_or(rest),
        _ => raw,
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.split_once('#') {
        Some((code, state)) if !code.is_empty() => {
            Some((code.to_string(), Some(state.to_string())))
        }
        _ => Some((raw.to_string(), None)),
    }
}

fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Build a `Credential` from a token endpoint response.
///
/// Split out from the HTTP so the mapping — including the `expires_in` seconds →
/// absolute `expires_at` conversion, which is easy to get wrong — is testable
/// without a network.
pub fn credential_from_token_response(
    body: &Value,
    account: &str,
    now: f64,
) -> anyhow::Result<Credential> {
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .context("token response carried no access_token")?
        .to_string();
    Ok(Credential {
        provider: Provider::Anthropic,
        account: account.to_string(),
        secret: Secret::OAuth {
            access,
            refresh: body
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string),
            expires_at: body
                .get("expires_in")
                .and_then(Value::as_f64)
                .map(|secs| now + secs),
        },
        subscription: body
            .get("subscription_type")
            .or_else(|| body.get("account").and_then(|a| a.get("subscription_type")))
            .and_then(Value::as_str)
            .map(str::to_string),
        // The whole point of this module: these are safe to refresh.
        origin: Origin::Login,
    })
}

/// Encode key/value pairs as an `application/x-www-form-urlencoded` body.
///
/// Done here rather than via reqwest's `form()`: that needs a feature this crate
/// deliberately does not enable — the minimal feature set is what keeps
/// auto-decompression from corrupting the passthrough tee — and [`escape`] is
/// already right here.
fn form_encode(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", escape(k), escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// POST to the token endpoint, form-encoded.
///
/// RFC 6749 §4.1.3 requires token requests to be
/// `application/x-www-form-urlencoded`; a JSON body is rejected as a malformed
/// request. `params` is therefore a flat map of string pairs — nothing nested,
/// or the form encoder has nothing to serialize it to.
async fn post_token(params: &[(&str, &str)]) -> anyhow::Result<Value> {
    let body = form_encode(params);
    let resp = reqwest::Client::new()
        .post(TOKEN_URL)
        .header(
            http::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .context("could not reach the token endpoint")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        // An OAuth error document, not secret material — show it verbatim so a
        // failure is diagnosable instead of just "login failed".
        bail!("token endpoint returned {status}: {text}");
    }
    serde_json::from_str(&text).context("token endpoint returned a non-JSON body")
}

/// Exchange an authorization code for a credential.
///
/// `state` is deliberately **not** sent: it is not a token-request parameter in
/// RFC 6749, and an unexpected field makes a strict endpoint reject the whole
/// request. Its job is to prove the code came back from the attempt we started,
/// which the caller checks locally before getting here.
pub async fn exchange_code(code: &str, pkce: &Pkce, account: &str) -> anyhow::Result<Credential> {
    let body = post_token(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT_URI),
        ("code_verifier", &pkce.verifier),
    ])
    .await?;
    credential_from_token_response(&body, account, unix_now())
}

/// Exchange a refresh token for a fresh credential, preserving the account label.
///
/// Refuses to touch anything but a `Login` credential — refreshing an imported
/// one could invalidate the session of the CLI it was copied from.
pub async fn refresh(cred: &Credential) -> anyhow::Result<Credential> {
    if !cred.is_refreshable() {
        bail!(
            "credential \"{}\" is not refreshable (origin {:?})",
            cred.account,
            cred.origin
        );
    }
    let token = cred
        .refresh_token()
        .context("refreshable credential had no refresh token")?;
    let body = post_token(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", token),
        ("client_id", CLIENT_ID),
    ])
    .await?;
    let mut fresh = credential_from_token_response(&body, &cred.account, unix_now())?;
    // Some providers omit the refresh token on a refresh, meaning "keep using the
    // one you have". Dropping it would make this the last refresh that ever works.
    if fresh.refresh_token().is_none()
        && let Secret::OAuth { refresh, .. } = &mut fresh.secret
    {
        *refresh = cred.refresh_token().map(str::to_string);
    }
    fresh.subscription = fresh.subscription.or_else(|| cred.subscription.clone());
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pkce_challenge_is_the_s256_of_the_verifier() {
        let p = Pkce::generate().unwrap();
        let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(p.verifier.as_bytes()));
        assert_eq!(p.challenge, expected);
        // base64url of 32 bytes, unpadded.
        assert_eq!(p.verifier.len(), 43);
        assert!(
            !p.verifier.contains('+') && !p.verifier.contains('/') && !p.verifier.contains('=')
        );
    }

    #[test]
    fn two_generations_differ() {
        let (a, b) = (Pkce::generate().unwrap(), Pkce::generate().unwrap());
        assert_ne!(a.verifier, b.verifier);
    }

    #[test]
    fn authorize_url_carries_the_pkce_parameters() {
        let pkce = Pkce {
            verifier: "v".into(),
            challenge: "chal+/".into(),
        };
        let url = authorize_url(&pkce, "st/ate");
        assert!(url.starts_with(AUTHORIZE_URL));
        assert!(url.contains("code_challenge_method=S256"));
        // Reserved characters must be escaped, not passed through raw.
        assert!(url.contains("code_challenge=chal%2B%2F"));
        assert!(url.contains("state=st%2Fate"));
        assert!(url.contains(&format!("client_id={CLIENT_ID}")));
        // The API-key scope must never be requested.
        assert!(!url.contains("create_api_key"));
    }

    #[test]
    fn form_encoding_escapes_values_and_keeps_order() {
        // RFC 6749 requires form encoding here; a JSON body is rejected as an
        // invalid request, which is exactly how this first failed against the
        // live endpoint.
        assert_eq!(
            form_encode(&[("grant_type", "authorization_code"), ("code", "a b&c=d")]),
            "grant_type=authorization_code&code=a%20b%26c%3Dd"
        );
        // A code carrying `#` or `/` must survive intact — the pasted form is
        // `code#state`, and an unescaped separator would truncate the value.
        assert_eq!(form_encode(&[("code", "ab#cd/ef")]), "code=ab%23cd%2Fef");
        assert_eq!(form_encode(&[]), "");
    }

    #[test]
    fn pasted_code_forms_all_parse() {
        assert_eq!(
            parse_pasted_code("abc#xyz").unwrap(),
            ("abc".into(), Some("xyz".into()))
        );
        assert_eq!(parse_pasted_code("  abc#xyz \n").unwrap().0, "abc");
        // Bare code, no state.
        assert_eq!(parse_pasted_code("abc").unwrap(), ("abc".into(), None));
        // A whole redirect URL pasted instead of just the code.
        assert_eq!(
            parse_pasted_code("https://platform.claude.com/oauth/code/callback?code=abc&state=z")
                .unwrap()
                .0,
            "abc"
        );
        assert!(parse_pasted_code("   ").is_none());
    }

    #[test]
    fn token_response_maps_expires_in_to_an_absolute_expiry() {
        let body = json!({
            "access_token": "at", "refresh_token": "rt", "expires_in": 3600,
            "subscription_type": "max",
        });
        let c = credential_from_token_response(&body, "work", 1_000.0).unwrap();
        assert_eq!(c.account, "work");
        assert_eq!(c.origin, Origin::Login);
        assert_eq!(c.subscription.as_deref(), Some("max"));
        assert!(c.is_refreshable());
        match c.secret {
            Secret::OAuth {
                access,
                refresh,
                expires_at,
            } => {
                assert_eq!(access, "at");
                assert_eq!(refresh.as_deref(), Some("rt"));
                assert_eq!(expires_at, Some(4_600.0));
            }
            _ => panic!("expected OAuth"),
        }
    }

    #[test]
    fn token_response_without_an_access_token_is_an_error() {
        let err = credential_from_token_response(&json!({"error": "bad"}), "w", 0.0).unwrap_err();
        assert!(err.to_string().contains("access_token"));
    }

    #[test]
    fn missing_expiry_means_unknown_not_immediately_expired() {
        let c =
            credential_from_token_response(&json!({"access_token": "at"}), "w", 1_000.0).unwrap();
        assert!(!c.is_expired(1_000_000.0));
        assert_eq!(c.expires_in(1_000.0), None);
        // No refresh token means not refreshable even though the origin allows it.
        assert!(!c.is_refreshable());
    }

    #[tokio::test]
    async fn refresh_refuses_an_imported_credential() {
        let cred = Credential {
            provider: Provider::Anthropic,
            account: "work".into(),
            secret: Secret::OAuth {
                access: "at".into(),
                refresh: Some("rt".into()),
                expires_at: Some(0.0),
            },
            subscription: None,
            origin: Origin::Imported,
        };
        // Must fail before any network call — this is the guarantee that
        // switchboard never rotates a token Claude Code is still relying on.
        let err = refresh(&cred).await.unwrap_err();
        assert!(err.to_string().contains("not refreshable"));
    }
}
