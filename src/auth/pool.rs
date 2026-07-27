//! Multi-account pooling and account selection.
//!
//! Adapted from claude-swap's switching semantics, with one change that matters
//! for a proxy rather than a CLI credential-swapper: **prompt cache is
//! per-account**, so a session pins to the account it started on. Moving a live
//! session to another account throws away its cached prefix and pays a full
//! rewrite, so a switch mid-session happens only on exhaustion — never merely
//! because another account looks better.

use std::collections::HashMap;

use crate::auth::store::{Credential, Provider};

/// One rolling rate-limit window's state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    /// Fraction of the window consumed, 0.0–1.0.
    pub utilization: f64,
    /// Unix seconds at which the window rolls over.
    pub resets_at: f64,
}

/// What is known about an account's remaining capacity. Both windows are
/// optional because they are learned from response headers, so a freshly added
/// account starts unknown (and is therefore treated as fully available).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Quota {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

impl Quota {
    /// The tightest known utilization across windows; 0.0 when nothing is known.
    pub fn utilization(&self, now: f64) -> f64 {
        [self.five_hour, self.seven_day]
            .into_iter()
            .flatten()
            // A window past its reset time carries no useful signal.
            .filter(|w| w.resets_at > now)
            .map(|w| w.utilization)
            .fold(0.0, f64::max)
    }

    /// When the soonest still-live window rolls over.
    pub fn soonest_reset(&self, now: f64) -> Option<f64> {
        [self.five_hour, self.seven_day]
            .into_iter()
            .flatten()
            .filter(|w| w.resets_at > now)
            .map(|w| w.resets_at)
            .fold(None, |acc: Option<f64>, r| {
                Some(acc.map_or(r, |a| a.min(r)))
            })
    }
}

#[derive(Debug, Clone)]
pub struct Account {
    pub label: String,
    pub credential: Credential,
    pub quota: Quota,
    /// Set when the upstream rate-limits this account: unusable until then.
    pub exhausted_until: Option<f64>,
}

impl Account {
    pub fn new(credential: Credential) -> Account {
        Account {
            label: credential.account.clone(),
            credential,
            quota: Quota::default(),
            exhausted_until: None,
        }
    }

    /// Whether this account can serve a request right now.
    pub fn usable(&self, now: f64) -> bool {
        if self.credential.is_expired(now) {
            return false;
        }
        match self.exhausted_until {
            Some(until) => now >= until,
            None => true,
        }
    }

    /// Lower is better. Used to rank candidates.
    fn cost(&self, now: f64) -> f64 {
        self.quota.utilization(now)
    }
}

/// How to choose among usable accounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Strategy {
    /// Most remaining quota. The default: spreads load and keeps headroom.
    #[default]
    Best,
    /// First usable account in pool order — which is **account-label order**,
    /// since credentials are loaded from a sorted directory listing rather than
    /// an ordered config list. Name accounts to control the preference (e.g.
    /// `1-work`, `2-personal`). Stays put until forced off, maximizing cache
    /// reuse at the cost of uneven consumption.
    NextAvailable,
    /// Burn the account whose window resets soonest first — use-it-or-lose-it,
    /// so perishable quota is not wasted.
    ConsumeFirst,
}

impl Strategy {
    pub fn parse(s: &str) -> Option<Strategy> {
        match s {
            "best" => Some(Strategy::Best),
            "next-available" => Some(Strategy::NextAvailable),
            "consume-first" => Some(Strategy::ConsumeFirst),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Strategy::Best => "best",
            Strategy::NextAvailable => "next-available",
            Strategy::ConsumeFirst => "consume-first",
        }
    }
}

/// Tunables for switching behaviour.
#[derive(Debug, Clone, Copy)]
pub struct PoolConfig {
    pub strategy: Strategy,
    /// Utilization at which an account is considered "nearly spent" and new
    /// sessions should prefer someone else.
    pub threshold: f64,
    /// A candidate must beat the incumbent by this much to win, so two accounts
    /// hovering at the same level never ping-pong.
    pub margin: f64,
}

impl Default for PoolConfig {
    fn default() -> PoolConfig {
        PoolConfig {
            strategy: Strategy::Best,
            threshold: 0.9,
            margin: 0.1,
        }
    }
}

/// Why a selection call returned nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAccount {
    /// The pool holds no accounts for this provider at all.
    NoneConfigured,
    /// Every account is rate-limited or has an expired credential.
    AllUnusable,
}

/// The accounts switchboard can draw on, plus which session is pinned where.
pub struct AccountPool {
    accounts: Vec<Account>,
    cfg: PoolConfig,
    /// session id → account label. A session keeps its account so its prompt
    /// cache stays warm.
    pins: HashMap<String, String>,
}

impl AccountPool {
    pub fn new(credentials: Vec<Credential>, cfg: PoolConfig) -> AccountPool {
        AccountPool {
            accounts: credentials.into_iter().map(Account::new).collect(),
            cfg,
            pins: HashMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn config(&self) -> PoolConfig {
        self.cfg
    }

    fn index_of(&self, label: &str) -> Option<usize> {
        self.accounts.iter().position(|a| a.label == label)
    }

    fn get(&self, label: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.label == label)
    }

    /// Rank the usable accounts for `provider`, best first.
    fn candidates(&self, provider: Provider, now: f64, exclude: &[&str]) -> Vec<&Account> {
        let mut usable: Vec<&Account> = self
            .accounts
            .iter()
            .filter(|a| a.credential.provider == provider)
            .filter(|a| a.usable(now))
            .filter(|a| !exclude.contains(&a.label.as_str()))
            .collect();
        match self.cfg.strategy {
            // Configured order is the preference order.
            Strategy::NextAvailable => {}
            Strategy::Best => usable.sort_by(|a, b| {
                a.cost(now)
                    .partial_cmp(&b.cost(now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
            Strategy::ConsumeFirst => usable.sort_by(|a, b| {
                // Soonest reset first; an account with no known window has nothing
                // perishable and sorts last.
                let key = |acc: &Account| acc.quota.soonest_reset(now).unwrap_or(f64::MAX);
                key(a)
                    .partial_cmp(&key(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            }),
        }
        usable
    }

    /// Pick the account to serve `session_id`, pinning it on first use.
    ///
    /// An existing pin is kept while its account is usable — that is the
    /// cache-affinity rule. It is abandoned only when the pinned account cannot
    /// serve, at which point the session is re-pinned and its cached prefix is
    /// necessarily lost.
    pub fn select(
        &mut self,
        provider: Provider,
        session_id: Option<&str>,
        now: f64,
    ) -> Result<&Account, NoAccount> {
        if let Some(sid) = session_id
            && let Some(label) = self.pins.get(sid).cloned()
        {
            let still_good = self.get(&label).is_some_and(|a| a.usable(now));
            if still_good {
                return Ok(self.get(&label).expect("checked just above"));
            }
            // Pinned account is spent or gone: fall through and re-pin.
            self.pins.remove(sid);
        }

        if !self
            .accounts
            .iter()
            .any(|a| a.credential.provider == provider)
        {
            return Err(NoAccount::NoneConfigured);
        }
        let first = self
            .candidates(provider, now, &[])
            .first()
            .map(|a| a.label.clone())
            .ok_or(NoAccount::AllUnusable)?;
        // The strategy's top pick may be nearly spent (this is what `threshold`
        // is for: move new sessions off an account *before* it hard-limits). Only
        // a materially better alternative wins, per `margin`.
        let label = if self.should_prefer_other(provider, &first, now) {
            self.cheapest_alternative(provider, &first, now)
                .map(|a| a.label.clone())
                .unwrap_or(first)
        } else {
            first
        };
        if let Some(sid) = session_id {
            self.pins.insert(sid.to_string(), label.clone());
        }
        Ok(self.get(&label).expect("candidate came from the pool"))
    }

    /// Pick a different account after `failed` was rate-limited, re-pinning the
    /// session. Returns `AllUnusable` when there is no alternative.
    pub fn failover(
        &mut self,
        provider: Provider,
        session_id: Option<&str>,
        failed: &str,
        now: f64,
    ) -> Result<&Account, NoAccount> {
        let label = self
            .candidates(provider, now, &[failed])
            .first()
            .map(|a| a.label.clone())
            .ok_or(NoAccount::AllUnusable)?;
        if let Some(sid) = session_id {
            self.pins.insert(sid.to_string(), label.clone());
        }
        Ok(self.get(&label).expect("candidate came from the pool"))
    }

    /// Mark an account rate-limited until `until` (from `retry-after`, or a
    /// default backoff when the upstream did not say).
    pub fn mark_exhausted(&mut self, label: &str, until: f64) {
        if let Some(i) = self.index_of(label) {
            self.accounts[i].exhausted_until = Some(until);
        }
    }

    /// Record what the upstream reported about an account's remaining capacity.
    pub fn update_quota(&mut self, label: &str, quota: Quota) {
        if let Some(i) = self.index_of(label) {
            self.accounts[i].quota = quota;
        }
    }

    /// Whether a *new* session should prefer a different account than `label`,
    /// per the strategy's threshold and hysteresis margin. Existing sessions are
    /// unaffected — this never moves a live session.
    pub fn should_prefer_other(&self, provider: Provider, label: &str, now: f64) -> bool {
        let Some(current) = self.get(label) else {
            return true;
        };
        if current.cost(now) < self.cfg.threshold {
            return false;
        }
        self.cheapest_alternative(provider, label, now)
            // The candidate must be better by the margin, so two accounts sitting
            // at the same utilization do not trade places on every request.
            .is_some_and(|other| other.cost(now) + self.cfg.margin < current.cost(now))
    }

    /// The lowest-utilization usable account other than `label`.
    fn cheapest_alternative(&self, provider: Provider, label: &str, now: f64) -> Option<&Account> {
        self.candidates(provider, now, &[label])
            .into_iter()
            .min_by(|a, b| {
                a.cost(now)
                    .partial_cmp(&b.cost(now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }

    /// How many sessions are currently pinned to `label`.
    pub fn pinned_count(&self, label: &str) -> usize {
        self.pins.values().filter(|l| l.as_str() == label).count()
    }

    pub fn pinned_label(&self, session_id: &str) -> Option<&str> {
        self.pins.get(session_id).map(String::as_str)
    }

    pub fn unpin(&mut self, session_id: &str) {
        self.pins.remove(session_id);
    }

    /// Replace a credential in place (after a token refresh), keeping quota state.
    pub fn replace_credential(&mut self, credential: Credential) {
        match self.index_of(&credential.account) {
            Some(i) => self.accounts[i].credential = credential,
            None => self.accounts.push(Account::new(credential)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::store::Secret;

    fn cred(account: &str) -> Credential {
        Credential {
            provider: Provider::Anthropic,
            account: account.to_string(),
            secret: Secret::OAuth {
                access: format!("at-{account}"),
                refresh: None,
                expires_at: None,
            },
            subscription: Some("max".into()),
            origin: crate::auth::store::Origin::Imported,
        }
    }

    fn window(utilization: f64, resets_at: f64) -> Option<Window> {
        Some(Window {
            utilization,
            resets_at,
        })
    }

    fn pool(labels: &[&str]) -> AccountPool {
        AccountPool::new(
            labels.iter().map(|l| cred(l)).collect(),
            PoolConfig::default(),
        )
    }

    const NOW: f64 = 1_000.0;

    #[test]
    fn empty_pool_reports_none_configured() {
        let mut p = pool(&[]);
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap_err(),
            NoAccount::NoneConfigured
        );
    }

    #[test]
    fn wrong_provider_reports_none_configured() {
        let mut p = pool(&["work"]);
        assert_eq!(
            p.select(Provider::Openai, None, NOW).unwrap_err(),
            NoAccount::NoneConfigured
        );
    }

    #[test]
    fn best_strategy_picks_least_used() {
        let mut p = pool(&["work", "personal"]);
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.8, NOW + 100.0),
                seven_day: None,
            },
        );
        p.update_quota(
            "personal",
            Quota {
                five_hour: window(0.2, NOW + 100.0),
                seven_day: None,
            },
        );
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap().label,
            "personal"
        );
    }

    #[test]
    fn session_pin_survives_a_better_account_appearing() {
        // Cache affinity: once a session is on an account it stays there, even if
        // another account becomes cheaper. Moving it would discard its prefix.
        let mut p = pool(&["work", "personal"]);
        assert_eq!(
            p.select(Provider::Anthropic, Some("s1"), NOW)
                .unwrap()
                .label,
            "work"
        );
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.95, NOW + 100.0),
                seven_day: None,
            },
        );
        p.update_quota(
            "personal",
            Quota {
                five_hour: window(0.05, NOW + 100.0),
                seven_day: None,
            },
        );
        assert_eq!(
            p.select(Provider::Anthropic, Some("s1"), NOW)
                .unwrap()
                .label,
            "work",
            "a live session must not be moved for mere cost reasons"
        );
        // A brand-new session, though, goes to the cheaper account.
        assert_eq!(
            p.select(Provider::Anthropic, Some("s2"), NOW)
                .unwrap()
                .label,
            "personal"
        );
    }

    #[test]
    fn exhausted_pin_is_abandoned_and_repinned() {
        let mut p = pool(&["work", "personal"]);
        assert_eq!(
            p.select(Provider::Anthropic, Some("s1"), NOW)
                .unwrap()
                .label,
            "work"
        );
        p.mark_exhausted("work", NOW + 600.0);
        assert_eq!(
            p.select(Provider::Anthropic, Some("s1"), NOW)
                .unwrap()
                .label,
            "personal",
            "an exhausted pin must be replaced, accepting the cache rewrite"
        );
        assert_eq!(p.pinned_label("s1"), Some("personal"));
    }

    #[test]
    fn exhaustion_expires_at_its_deadline() {
        let mut p = pool(&["work"]);
        p.mark_exhausted("work", NOW + 100.0);
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap_err(),
            NoAccount::AllUnusable
        );
        // Past the retry-after, it is usable again.
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW + 100.0)
                .unwrap()
                .label,
            "work"
        );
    }

    #[test]
    fn expired_credential_is_unusable() {
        let mut p = AccountPool::new(
            vec![Credential {
                provider: Provider::Anthropic,
                account: "work".into(),
                secret: Secret::OAuth {
                    access: "at".into(),
                    refresh: None,
                    expires_at: Some(NOW - 1.0),
                },
                subscription: None,
                origin: crate::auth::store::Origin::Imported,
            }],
            PoolConfig::default(),
        );
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap_err(),
            NoAccount::AllUnusable
        );
    }

    #[test]
    fn failover_excludes_the_failed_account_and_repins() {
        let mut p = pool(&["work", "personal"]);
        p.select(Provider::Anthropic, Some("s1"), NOW).unwrap();
        let next = p
            .failover(Provider::Anthropic, Some("s1"), "work", NOW)
            .unwrap();
        assert_eq!(next.label, "personal");
        assert_eq!(p.pinned_label("s1"), Some("personal"));
    }

    #[test]
    fn failover_with_no_alternative_reports_all_unusable() {
        let mut p = pool(&["work"]);
        assert_eq!(
            p.failover(Provider::Anthropic, Some("s1"), "work", NOW)
                .unwrap_err(),
            NoAccount::AllUnusable
        );
    }

    #[test]
    fn next_available_keeps_configured_order() {
        let mut p = AccountPool::new(
            vec![cred("work"), cred("personal")],
            PoolConfig {
                strategy: Strategy::NextAvailable,
                ..Default::default()
            },
        );
        // Below the threshold, label order wins even though `personal` is cheaper.
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.5, NOW + 10.0),
                seven_day: None,
            },
        );
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap().label,
            "work"
        );

        // At the threshold, a materially better account takes new sessions — that
        // is the point of `threshold`: move off an account *before* it hard-limits.
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.9, NOW + 10.0),
                seven_day: None,
            },
        );
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap().label,
            "personal"
        );

        p.mark_exhausted("work", NOW + 10.0);
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap().label,
            "personal"
        );
    }

    #[test]
    fn consume_first_burns_the_soonest_resetting_window() {
        let mut p = AccountPool::new(
            vec![cred("work"), cred("personal")],
            PoolConfig {
                strategy: Strategy::ConsumeFirst,
                ..Default::default()
            },
        );
        p.update_quota(
            "work",
            Quota {
                five_hour: None,
                seven_day: window(0.3, NOW + 100_000.0),
            },
        );
        p.update_quota(
            "personal",
            Quota {
                five_hour: None,
                // Perishable: resets soon, so spend it first.
                seven_day: window(0.3, NOW + 60.0),
            },
        );
        assert_eq!(
            p.select(Provider::Anthropic, None, NOW).unwrap().label,
            "personal"
        );
    }

    #[test]
    fn threshold_and_margin_gate_preferring_another_account() {
        let mut p = pool(&["work", "personal"]);
        // Below threshold: never prefer another, whatever the alternative.
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.5, NOW + 100.0),
                seven_day: None,
            },
        );
        p.update_quota(
            "personal",
            Quota {
                five_hour: window(0.0, NOW + 100.0),
                seven_day: None,
            },
        );
        assert!(!p.should_prefer_other(Provider::Anthropic, "work", NOW));

        // Over threshold with a clearly better alternative: prefer it.
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.95, NOW + 100.0),
                seven_day: None,
            },
        );
        assert!(p.should_prefer_other(Provider::Anthropic, "work", NOW));

        // Over threshold but the alternative is within the margin: stay put, so
        // two accounts at the line don't ping-pong.
        p.update_quota(
            "personal",
            Quota {
                five_hour: window(0.92, NOW + 100.0),
                seven_day: None,
            },
        );
        assert!(!p.should_prefer_other(Provider::Anthropic, "work", NOW));
    }

    #[test]
    fn utilization_takes_the_tightest_live_window() {
        let q = Quota {
            five_hour: window(0.2, NOW + 10.0),
            seven_day: window(0.8, NOW + 10.0),
        };
        assert_eq!(q.utilization(NOW), 0.8);
        // A window past its reset carries no signal.
        let stale = Quota {
            five_hour: window(0.99, NOW - 1.0),
            seven_day: None,
        };
        assert_eq!(stale.utilization(NOW), 0.0);
    }

    #[test]
    fn soonest_reset_ignores_elapsed_windows() {
        let q = Quota {
            five_hour: window(0.5, NOW - 5.0),
            seven_day: window(0.5, NOW + 50.0),
        };
        assert_eq!(q.soonest_reset(NOW), Some(NOW + 50.0));
        assert_eq!(Quota::default().soonest_reset(NOW), None);
    }

    #[test]
    fn strategy_names_round_trip() {
        for s in [
            Strategy::Best,
            Strategy::NextAvailable,
            Strategy::ConsumeFirst,
        ] {
            assert_eq!(Strategy::parse(s.as_str()), Some(s));
        }
        assert_eq!(Strategy::parse("nonsense"), None);
    }

    #[test]
    fn replace_credential_keeps_quota_state() {
        let mut p = pool(&["work"]);
        p.update_quota(
            "work",
            Quota {
                five_hour: window(0.4, NOW + 100.0),
                seven_day: None,
            },
        );
        let mut refreshed = cred("work");
        refreshed.secret = Secret::OAuth {
            access: "new-at".into(),
            refresh: None,
            expires_at: Some(NOW + 3600.0),
        };
        p.replace_credential(refreshed);
        let acc = &p.accounts()[0];
        assert_eq!(
            acc.quota.utilization(NOW),
            0.4,
            "quota must survive a refresh"
        );
        assert!(matches!(
            &acc.credential.secret,
            Secret::OAuth { access, .. } if access == "new-at"
        ));
    }

    #[test]
    fn unpin_forgets_the_session() {
        let mut p = pool(&["work"]);
        p.select(Provider::Anthropic, Some("s1"), NOW).unwrap();
        assert_eq!(p.pinned_label("s1"), Some("work"));
        p.unpin("s1");
        assert_eq!(p.pinned_label("s1"), None);
    }
}
