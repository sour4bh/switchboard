//! Credential storage.
//!
//! One file per account at `~/.switchboard/auth/<provider>-<account>.json`, mode
//! 0600. Secrets live here and in memory only: they are never logged, never
//! written to the event log, and never included in `/status`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use http::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The beta flag Anthropic requires alongside an OAuth bearer token. Without it
/// `/v1/messages` rejects the request even with a valid token.
const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";

/// Treat a token as expired this many seconds before its stated expiry, so a
/// request never leaves with a credential that dies in flight.
pub const EXPIRY_SKEW_SEC: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Anthropic,
    Openai,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::Anthropic => "anthropic",
            Provider::Openai => "openai",
        }
    }
}

/// A credential's secret material. `Debug` is implemented by hand to redact it —
/// deriving Debug here would leak tokens into any log line or panic message.
/// `PartialEq` only (no `Eq`): the OAuth expiry is an `f64`.
#[derive(Clone, PartialEq)]
pub enum Secret {
    ApiKey(String),
    OAuth {
        access: String,
        refresh: Option<String>,
        /// Unix seconds. `None` means unknown, which is treated as never-expiring
        /// (the upstream will reject it if wrong).
        expires_at: Option<f64>,
    },
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Secret::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
            Secret::OAuth { expires_at, .. } => f
                .debug_struct("OAuth")
                .field("access", &"<redacted>")
                .field("refresh", &"<redacted>")
                .field("expires_at", expires_at)
                .finish(),
        }
    }
}

/// Where a credential came from, which decides whether switchboard may refresh it.
///
/// An `Imported` credential shares its refresh token with the CLI it was copied
/// from. If the provider rotates refresh tokens on use — and we have no way to
/// know that it does not — refreshing here would invalidate that CLI's own
/// session, logging the user out of a tool switchboard is supposed to serve. So
/// imported credentials are used until they expire and then left alone; only
/// credentials from `switchboard login` (a token family nothing else holds) are
/// ever refreshed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// Copied from another tool's credential store. Never refreshed. This is the
    /// default precisely because it is the conservative one: a credential whose
    /// provenance was not recorded must not be assumed safe to refresh.
    #[default]
    Imported,
    /// Obtained by `switchboard login`. Safe to refresh.
    Login,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Credential {
    pub provider: Provider,
    /// Human-chosen label, e.g. "work" / "personal". Unique per provider.
    pub account: String,
    pub secret: Secret,
    /// Informational, from the source CLI (e.g. "max"). Not used for routing.
    pub subscription: Option<String>,
    pub origin: Origin,
}

impl Credential {
    /// Whether this credential is unusable now (expired, within the skew).
    pub fn is_expired(&self, now: f64) -> bool {
        match &self.secret {
            Secret::ApiKey(_) => false,
            Secret::OAuth { expires_at, .. } => {
                expires_at.is_some_and(|exp| now + EXPIRY_SKEW_SEC >= exp)
            }
        }
    }

    pub fn refresh_token(&self) -> Option<&str> {
        match &self.secret {
            Secret::OAuth { refresh, .. } => refresh.as_deref(),
            Secret::ApiKey(_) => None,
        }
    }

    /// Whether switchboard may refresh this credential — see [`Origin`]. The
    /// refresher must gate on this, not on merely having a refresh token.
    pub fn is_refreshable(&self) -> bool {
        self.origin == Origin::Login && self.refresh_token().is_some()
    }

    /// Seconds until this credential expires; `None` when it does not expire or
    /// the expiry is unknown. Negative once expired.
    pub fn expires_in(&self, now: f64) -> Option<f64> {
        match &self.secret {
            Secret::ApiKey(_) => None,
            Secret::OAuth { expires_at, .. } => expires_at.map(|exp| exp - now),
        }
    }

    /// Write this credential's auth headers, replacing whatever was there.
    ///
    /// The caller must have already stripped the client's own auth — mixing an
    /// injected credential with an inbound one makes the upstream reject the
    /// request (both headers present) or use the wrong identity.
    pub fn apply_to(&self, headers: &mut HeaderMap) {
        headers.remove("x-api-key");
        headers.remove(AUTHORIZATION);
        match (&self.secret, self.provider) {
            (Secret::ApiKey(key), Provider::Anthropic) => {
                if let Ok(v) = HeaderValue::from_str(key) {
                    headers.insert("x-api-key", v);
                }
            }
            (Secret::ApiKey(key), Provider::Openai) => {
                if let Ok(v) = HeaderValue::from_str(&format!("Bearer {key}")) {
                    headers.insert(AUTHORIZATION, v);
                }
            }
            (Secret::OAuth { access, .. }, provider) => {
                if let Ok(v) = HeaderValue::from_str(&format!("Bearer {access}")) {
                    headers.insert(AUTHORIZATION, v);
                }
                if provider == Provider::Anthropic {
                    // Required for OAuth tokens; harmless to set explicitly.
                    headers.insert(
                        "anthropic-beta",
                        HeaderValue::from_static(ANTHROPIC_OAUTH_BETA),
                    );
                }
            }
        }
    }
}

// ---- On-disk form ----------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct StoredCredential {
    provider: Provider,
    account: String,
    /// "api_key" or "oauth".
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subscription: Option<String>,
    /// Absent in files written before origin was tracked. Defaulting to
    /// `Imported` means such a credential is never refreshed — the safe reading
    /// of "provenance unknown".
    #[serde(default)]
    origin: Origin,
}

impl From<&Credential> for StoredCredential {
    fn from(c: &Credential) -> StoredCredential {
        let (kind, api_key, access_token, refresh_token, expires_at) = match &c.secret {
            Secret::ApiKey(k) => ("api_key", Some(k.clone()), None, None, None),
            Secret::OAuth {
                access,
                refresh,
                expires_at,
            } => (
                "oauth",
                None,
                Some(access.clone()),
                refresh.clone(),
                *expires_at,
            ),
        };
        StoredCredential {
            provider: c.provider,
            account: c.account.clone(),
            kind: kind.to_string(),
            api_key,
            access_token,
            refresh_token,
            expires_at,
            subscription: c.subscription.clone(),
            origin: c.origin,
        }
    }
}

impl StoredCredential {
    fn into_credential(self) -> Option<Credential> {
        let secret = match self.kind.as_str() {
            "api_key" => Secret::ApiKey(self.api_key?),
            "oauth" => Secret::OAuth {
                access: self.access_token?,
                refresh: self.refresh_token,
                expires_at: self.expires_at,
            },
            _ => return None,
        };
        Some(Credential {
            provider: self.provider,
            account: self.account,
            secret,
            subscription: self.subscription,
            origin: self.origin,
        })
    }
}

/// The default credential directory: `~/.switchboard/auth`.
pub fn default_auth_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".switchboard")
        .join("auth")
}

fn credential_path(dir: &Path, provider: Provider, account: &str) -> PathBuf {
    dir.join(format!("{}-{}.json", provider.as_str(), account))
}

/// Persist a credential, creating the directory if needed. The file is written
/// 0600 — an LLM credential is as sensitive as an SSH key.
pub fn save(dir: &Path, cred: &Credential) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    restrict_dir(dir)?;
    let path = credential_path(dir, cred.provider, &cred.account);
    let json = serde_json::to_string_pretty(&StoredCredential::from(cred))
        .map_err(std::io::Error::other)?;
    // Write to a temp file with the right mode, then rename, so the secret is
    // never briefly world-readable.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    restrict_file(&tmp)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn delete(dir: &Path, provider: Provider, account: &str) -> std::io::Result<()> {
    std::fs::remove_file(credential_path(dir, provider, account))
}

/// Load every credential in `dir`, skipping unreadable or malformed files.
/// A missing directory is not an error — it just means no accounts yet.
pub fn load_all(dir: &Path) -> Vec<Credential> {
    let mut out: BTreeMap<(Provider, String), Credential> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(stored) = serde_json::from_str::<StoredCredential>(&text) else {
            tracing::warn!(path = %path.display(), "skipping unparseable credential file");
            continue;
        };
        if let Some(cred) = stored.into_credential() {
            out.insert((cred.provider, cred.account.clone()), cred);
        }
    }
    out.into_values().collect()
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(unix)]
fn restrict_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

// ---- Importing from the provider CLIs --------------------------------------

/// Parse Claude Code's keychain blob (`security find-generic-password -s
/// "Claude Code-credentials" -w`). Its `expiresAt` is epoch **milliseconds**.
pub fn import_claude_code(blob: &Value, account: &str) -> Option<Credential> {
    let oauth = blob.get("claudeAiOauth")?;
    Some(Credential {
        provider: Provider::Anthropic,
        account: account.to_string(),
        secret: Secret::OAuth {
            access: oauth.get("accessToken")?.as_str()?.to_string(),
            refresh: oauth
                .get("refreshToken")
                .and_then(Value::as_str)
                .map(str::to_string),
            expires_at: oauth
                .get("expiresAt")
                .and_then(Value::as_f64)
                .map(|ms| ms / 1000.0),
        },
        subscription: oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .map(str::to_string),
        origin: Origin::Imported,
    })
}

/// Parse Codex's `~/.codex/auth.json`. Prefers the OAuth tokens; falls back to
/// a bare `OPENAI_API_KEY` when that is what the file holds.
pub fn import_codex(blob: &Value, account: &str) -> Option<Credential> {
    let secret = match blob.get("tokens").and_then(|t| t.get("access_token")) {
        Some(Value::String(access)) => Secret::OAuth {
            access: access.clone(),
            refresh: blob
                .get("tokens")
                .and_then(|t| t.get("refresh_token"))
                .and_then(Value::as_str)
                .map(str::to_string),
            // The file records `last_refresh`, not an expiry; leave it unknown and
            // let the upstream reject a stale token.
            expires_at: None,
        },
        _ => Secret::ApiKey(
            blob.get("OPENAI_API_KEY")
                .and_then(Value::as_str)?
                .to_string(),
        ),
    };
    Some(Credential {
        provider: Provider::Openai,
        account: account.to_string(),
        secret,
        subscription: blob
            .get("auth_mode")
            .and_then(Value::as_str)
            .map(str::to_string),
        origin: Origin::Imported,
    })
}

/// Claude Code's keychain service name. Several items can share it — the entry
/// is per unix account, so a machine where `claude` has ever run under `sudo`
/// carries a second, usually long-dead item alongside the live one.
#[cfg(target_os = "macos")]
const CLAUDE_CODE_SERVICE: &str = "Claude Code-credentials";

/// Of several credential blobs for the same service, the one that is usable
/// longest. `security find-generic-password` without `-a` returns whichever item
/// the keychain yields first, which is emphatically not "the live one" — pick by
/// expiry instead of by luck.
///
/// A blob with no stated expiry sorts last: an unknown expiry is a weaker claim
/// than a known-future one, and every real Claude Code blob carries `expiresAt`.
#[cfg(target_os = "macos")]
fn longest_lived(blobs: Vec<Value>) -> Option<Value> {
    blobs.into_iter().max_by(|a, b| {
        let expiry = |v: &Value| {
            v.get("claudeAiOauth")
                .and_then(|o| o.get("expiresAt"))
                .and_then(Value::as_f64)
                .unwrap_or(f64::NEG_INFINITY)
        };
        expiry(a).total_cmp(&expiry(b))
    })
}

/// Read Claude Code's credentials from the macOS keychain.
///
/// Reads every account's item rather than the first match, then keeps the one
/// that lives longest — see [`longest_lived`].
#[cfg(target_os = "macos")]
pub fn read_claude_code_keychain() -> Option<Value> {
    let user = std::env::var("USER").unwrap_or_default();
    // The current user's item is the one Claude Code maintains; `root` is the
    // common stale leftover. The suffix-less lookup stays as a last resort so a
    // machine with some other account layout still works.
    let candidates: Vec<Option<&str>> = [Some(user.as_str()), Some("root"), None]
        .into_iter()
        .filter(|a| !matches!(a, Some("")))
        .collect();

    let blobs = candidates
        .into_iter()
        .filter_map(|account| {
            let mut args = vec!["find-generic-password", "-s", CLAUDE_CODE_SERVICE];
            if let Some(a) = account {
                args.extend(["-a", a]);
            }
            args.push("-w");
            let out = std::process::Command::new("security")
                .args(&args)
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| serde_json::from_slice::<Value>(&out.stdout).ok())
                .flatten()
        })
        .collect();
    longest_lived(blobs)
}

/// On non-macOS, Claude Code stores credentials in a file instead.
#[cfg(not(target_os = "macos"))]
pub fn read_claude_code_keychain() -> Option<Value> {
    let path = dirs::home_dir()?.join(".claude").join(".credentials.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_codex_auth() -> Option<Value> {
    let path = dirs::home_dir()?.join(".codex").join("auth.json");
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A Claude Code keychain blob expiring at `expires_at` (epoch millis), with
    /// `token` as the access token so tests can tell the items apart.
    #[cfg(target_os = "macos")]
    fn keychain_blob(token: &str, expires_at_ms: Option<f64>) -> Value {
        let mut oauth = json!({"accessToken": token, "subscriptionType": "max"});
        if let Some(ms) = expires_at_ms {
            oauth["expiresAt"] = json!(ms);
        }
        json!({"claudeAiOauth": oauth})
    }

    #[cfg(target_os = "macos")]
    fn picked(blobs: Vec<Value>) -> Option<String> {
        Some(
            longest_lived(blobs)?["claudeAiOauth"]["accessToken"]
                .as_str()?
                .to_string(),
        )
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn live_keychain_item_wins_over_a_stale_one() {
        // The exact shape seen in the wild: a long-dead `root` item alongside
        // the live one. Order must not matter — the keychain's is arbitrary.
        let stale = keychain_blob("dead", Some(1_781_063_157_393.0));
        let live = keychain_blob("live", Some(1_784_937_600_000.0));
        assert_eq!(
            picked(vec![stale.clone(), live.clone()]).as_deref(),
            Some("live")
        );
        assert_eq!(picked(vec![live, stale]).as_deref(), Some("live"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn all_expired_still_picks_the_newest() {
        // Both dead: returning the less-dead one gives the clearest signal, and
        // `accounts list` will show it as expired either way.
        let older = keychain_blob("older", Some(1_700_000_000_000.0));
        let newer = keychain_blob("newer", Some(1_781_063_157_393.0));
        assert_eq!(picked(vec![newer, older]).as_deref(), Some("newer"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn an_undated_blob_loses_to_a_dated_one_and_wins_alone() {
        let undated = keychain_blob("undated", None);
        let dated = keychain_blob("dated", Some(1_700_000_000_000.0));
        assert_eq!(
            picked(vec![undated.clone(), dated]).as_deref(),
            Some("dated")
        );
        // But it is still better than nothing when it is all there is.
        assert_eq!(picked(vec![undated]).as_deref(), Some("undated"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn no_items_is_none() {
        assert!(longest_lived(Vec::new()).is_none());
    }

    fn oauth(account: &str, expires_at: Option<f64>) -> Credential {
        Credential {
            provider: Provider::Anthropic,
            account: account.to_string(),
            secret: Secret::OAuth {
                access: "at-secret".into(),
                refresh: Some("rt-secret".into()),
                expires_at,
            },
            subscription: Some("max".into()),
            origin: Origin::Imported,
        }
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let cred = oauth("work", Some(1_800_000_000.0));
        save(dir.path(), &cred).unwrap();

        let loaded = load_all(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0], cred);
    }

    #[test]
    fn origin_survives_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut cred = oauth("personal", Some(1_800_000_000.0));
        cred.origin = Origin::Login;
        save(dir.path(), &cred).unwrap();

        let loaded = load_all(dir.path());
        assert_eq!(loaded[0].origin, Origin::Login);
        // A refreshable credential must still read as refreshable after a restart,
        // or the refresher would quietly stop renewing it.
        assert!(loaded[0].is_refreshable());
    }

    #[test]
    fn a_credential_file_without_an_origin_is_never_refreshed() {
        // Files written before origin existed, and any hand-edited file: absent
        // provenance must read as Imported, so the refresher leaves it alone
        // rather than rotating a token some other tool still depends on.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("anthropic-legacy.json"),
            r#"{"provider":"anthropic","account":"legacy","kind":"oauth",
                "access_token":"at","refresh_token":"rt","expires_at":1800000000.0}"#,
        )
        .unwrap();

        let loaded = load_all(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].origin, Origin::Imported);
        assert!(loaded[0].refresh_token().is_some());
        assert!(
            !loaded[0].is_refreshable(),
            "must not refresh unknown origin"
        );
    }

    #[test]
    fn api_key_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let cred = Credential {
            provider: Provider::Openai,
            account: "key".into(),
            secret: Secret::ApiKey("sk-abc".into()),
            subscription: None,
            origin: Origin::Imported,
        };
        save(dir.path(), &cred).unwrap();
        assert_eq!(load_all(dir.path())[0], cred);
    }

    #[cfg(unix)]
    #[test]
    fn saved_credential_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = save(dir.path(), &oauth("work", None)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "credential file must not be group/world readable"
        );
        let dmode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dmode, 0o700,
            "credential dir must not be group/world readable"
        );
        // No temp file left behind holding the secret.
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn load_all_on_missing_dir_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_all(&dir.path().join("nope")).is_empty());
    }

    #[test]
    fn malformed_files_are_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("anthropic-bad.json"), "{not json").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "whatever").unwrap();
        save(dir.path(), &oauth("good", None)).unwrap();
        let loaded = load_all(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].account, "good");
    }

    #[test]
    fn delete_removes_the_account() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &oauth("work", None)).unwrap();
        delete(dir.path(), Provider::Anthropic, "work").unwrap();
        assert!(load_all(dir.path()).is_empty());
    }

    #[test]
    fn expiry_honors_skew() {
        let cred = oauth("work", Some(1000.0));
        assert!(!cred.is_expired(1000.0 - EXPIRY_SKEW_SEC - 1.0));
        // Within the skew window it is already considered dead.
        assert!(cred.is_expired(1000.0 - EXPIRY_SKEW_SEC + 1.0));
        assert!(cred.is_expired(2000.0));
        // Unknown expiry and API keys never expire on their own.
        assert!(!oauth("work", None).is_expired(f64::MAX));
        assert!(
            !Credential {
                provider: Provider::Anthropic,
                account: "k".into(),
                secret: Secret::ApiKey("sk".into()),
                subscription: None,
                origin: Origin::Imported,
            }
            .is_expired(f64::MAX)
        );
    }

    #[test]
    fn anthropic_oauth_sets_bearer_and_beta_and_clears_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("client-key"));
        oauth("work", None).apply_to(&mut headers);
        assert!(
            headers.get("x-api-key").is_none(),
            "the client's own key must be replaced, not accompanied"
        );
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer at-secret");
        assert_eq!(headers.get("anthropic-beta").unwrap(), ANTHROPIC_OAUTH_BETA);
    }

    #[test]
    fn anthropic_api_key_uses_x_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer stale"));
        Credential {
            provider: Provider::Anthropic,
            account: "k".into(),
            secret: Secret::ApiKey("sk-ant-x".into()),
            subscription: None,
            origin: Origin::Imported,
        }
        .apply_to(&mut headers);
        assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-x");
        assert!(headers.get(AUTHORIZATION).is_none());
    }

    #[test]
    fn openai_api_key_uses_bearer() {
        let mut headers = HeaderMap::new();
        Credential {
            provider: Provider::Openai,
            account: "k".into(),
            secret: Secret::ApiKey("sk-oai".into()),
            subscription: None,
            origin: Origin::Imported,
        }
        .apply_to(&mut headers);
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer sk-oai");
        // No Anthropic beta flag on an OpenAI credential.
        assert!(headers.get("anthropic-beta").is_none());
    }

    #[test]
    fn secret_debug_never_reveals_material() {
        let cred = oauth("work", Some(5.0));
        let rendered = format!("{cred:?}");
        assert!(!rendered.contains("at-secret"), "{rendered}");
        assert!(!rendered.contains("rt-secret"), "{rendered}");
        assert!(rendered.contains("redacted"));

        let key = Secret::ApiKey("sk-super-secret".into());
        let rendered = format!("{key:?}");
        assert!(!rendered.contains("sk-super-secret"));
    }

    #[test]
    fn imports_claude_code_keychain_blob() {
        // Shape as produced by `security find-generic-password -s
        // "Claude Code-credentials" -w`; expiresAt is epoch MILLIseconds.
        let blob = json!({
            "claudeAiOauth": {
                "accessToken": "at",
                "refreshToken": "rt",
                "expiresAt": 1_780_000_000_000i64,
                "scopes": ["user:inference"],
                "subscriptionType": "max",
            },
            "mcpOAuth": {"unrelated": {}},
        });
        let cred = import_claude_code(&blob, "personal").unwrap();
        assert_eq!(cred.provider, Provider::Anthropic);
        assert_eq!(cred.account, "personal");
        assert_eq!(cred.subscription.as_deref(), Some("max"));
        match cred.secret {
            Secret::OAuth {
                access,
                refresh,
                expires_at,
            } => {
                assert_eq!(access, "at");
                assert_eq!(refresh.as_deref(), Some("rt"));
                // Milliseconds converted to seconds — reading it as seconds would
                // put the expiry ~55,000 years out and never refresh.
                assert_eq!(expires_at, Some(1_780_000_000.0));
            }
            other => panic!("expected OAuth, got {other:?}"),
        }
    }

    #[test]
    fn imports_codex_oauth_and_api_key_forms() {
        let oauth_blob = json!({
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "at", "refresh_token": "rt", "account_id": "acc"},
            "OPENAI_API_KEY": Value::Null,
        });
        let cred = import_codex(&oauth_blob, "codex").unwrap();
        assert_eq!(cred.provider, Provider::Openai);
        assert!(matches!(cred.secret, Secret::OAuth { .. }));
        assert_eq!(cred.subscription.as_deref(), Some("chatgpt"));

        let key_blob = json!({"auth_mode": "apikey", "OPENAI_API_KEY": "sk-oai"});
        let cred = import_codex(&key_blob, "codex").unwrap();
        assert_eq!(cred.secret, Secret::ApiKey("sk-oai".into()));
    }

    #[test]
    fn import_returns_none_on_unrecognized_blob() {
        assert!(import_claude_code(&json!({"other": 1}), "x").is_none());
        assert!(import_codex(&json!({"nothing": true}), "x").is_none());
    }
}
