//! Keeping switchboard's own credentials alive.
//!
//! A subscription access token lives only a few hours, so without this a
//! `auth = "managed"` route stops working partway through the first workday and
//! every account in the pool reads as expired.
//!
//! Only credentials switchboard obtained itself are touched — see
//! [`Origin`](crate::auth::store::Origin). An imported credential shares its
//! refresh token with the CLI it was copied from, and rotating it could log that
//! CLI out; [`Credential::is_refreshable`] is the single gate, and this module
//! must never bypass it.

use std::time::Duration;

use crate::auth::oauth;
use crate::auth::pool::AccountPool;
use crate::auth::store::{self, Credential};
use crate::state::{AppState, unix_now};

/// How often to look for credentials nearing expiry.
const POLL_INTERVAL: Duration = Duration::from_secs(60);

/// Refresh this far ahead of expiry. Comfortably more than the poll interval and
/// than a slow token round trip, so a credential is never handed to a request
/// with seconds left on it.
pub const REFRESH_MARGIN_SEC: f64 = 600.0;

/// The credentials that should be refreshed now.
///
/// Pure, and takes `now`, so the decision is testable without waiting or
/// touching the network.
pub fn due(pool: &AccountPool, now: f64) -> Vec<Credential> {
    pool.accounts()
        .iter()
        .map(|a| &a.credential)
        .filter(|c| c.is_refreshable())
        .filter(|c| {
            c.expires_in(now)
                .is_some_and(|left| left <= REFRESH_MARGIN_SEC)
        })
        .cloned()
        .collect()
}

pub async fn run(app: AppState) {
    loop {
        tick(&app).await;
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn tick(app: &AppState) {
    // Decide under the lock, refresh outside it: the guard must never be held
    // across an await, and a token round trip is far too long to hold it for.
    let due = {
        let pool = app.lock_pool();
        due(&pool, unix_now())
    };
    if due.is_empty() {
        return;
    }
    let dir = app.cfg().accounts.dir.clone();

    for cred in due {
        let label = cred.account.clone();
        match oauth::refresh(&cred).await {
            Ok(fresh) => {
                // Persist before swapping it in, so a restart keeps the new token
                // rather than reverting to one that is about to die. Disk I/O
                // stays outside the pool lock.
                if let Err(e) = store::save(&dir, &fresh) {
                    tracing::warn!(account = %label, error = %e, "refreshed but could not persist");
                }
                let left = fresh.expires_in(unix_now()).unwrap_or_default();
                app.lock_pool().replace_credential(fresh);
                tracing::info!(account = %label, valid_for_sec = left.round(), "refreshed credential");
            }
            Err(e) => {
                // Nothing to mark: an account whose credential expires is already
                // unusable via `Account::usable`, and the pool skips it. Retrying
                // next tick is harmless and recovers from a transient failure.
                tracing::warn!(account = %label, error = %format!("{e:#}"), "credential refresh failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::pool::PoolConfig;
    use crate::auth::store::{Origin, Provider, Secret};

    fn cred(account: &str, expires_at: Option<f64>, origin: Origin) -> Credential {
        Credential {
            provider: Provider::Anthropic,
            account: account.to_string(),
            secret: Secret::OAuth {
                access: "at".into(),
                refresh: Some("rt".into()),
                expires_at,
            },
            subscription: None,
            origin,
        }
    }

    fn pool(creds: Vec<Credential>) -> AccountPool {
        AccountPool::new(creds, PoolConfig::default())
    }

    #[test]
    fn refreshes_only_what_is_near_expiry() {
        let p = pool(vec![
            cred("soon", Some(1_000.0 + 60.0), Origin::Login),
            cred("later", Some(1_000.0 + 86_400.0), Origin::Login),
        ]);
        let labels: Vec<_> = due(&p, 1_000.0).into_iter().map(|c| c.account).collect();
        assert_eq!(labels, vec!["soon"]);
    }

    #[test]
    fn an_imported_credential_is_never_due() {
        // The guarantee that matters: an imported token is left alone even when
        // it is expiring right now, because rotating it could break Claude Code.
        let p = pool(vec![cred("imported", Some(1_000.0), Origin::Imported)]);
        assert!(due(&p, 1_000.0).is_empty());
    }

    #[test]
    fn an_already_expired_login_credential_is_still_retried() {
        // Past expiry is still "due": the refresh token usually outlives the
        // access token, so this is recoverable rather than hopeless.
        let p = pool(vec![cred("dead", Some(500.0), Origin::Login)]);
        assert_eq!(due(&p, 1_000.0).len(), 1);
    }

    #[test]
    fn a_credential_with_no_expiry_is_not_refreshed_on_a_timer() {
        // Unknown expiry means we cannot know it is near death; refreshing every
        // tick would hammer the token endpoint forever.
        let p = pool(vec![cred("unknown", None, Origin::Login)]);
        assert!(due(&p, 1_000.0).is_empty());
    }

    #[test]
    fn an_api_key_is_never_due() {
        let p = pool(vec![Credential {
            provider: Provider::Anthropic,
            account: "key".into(),
            secret: Secret::ApiKey("sk".into()),
            subscription: None,
            origin: Origin::Login,
        }]);
        assert!(due(&p, 1_000.0).is_empty());
    }
}
