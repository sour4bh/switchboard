use std::collections::BTreeMap;
use std::path::Path;

use serde::Serialize;

use crate::eventlog::{SummaryJson, read_summary};
use crate::state::{AppState, unix_now};
use crate::usage::Usage;

// ---- /status snapshot -------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct StatusSnapshot {
    pub uptime_sec: u64,
    pub listen: String,
    pub routes: BTreeMap<String, RouteStatus>,
    pub sessions: Vec<SessionStatus>,
    /// Managed accounts with their learned quota. Never includes secrets.
    pub accounts: Vec<AccountStatus>,
    pub totals: Totals,
}

/// One managed account's live state — the `cswap list` equivalent.
#[derive(Debug, Serialize)]
pub struct AccountStatus {
    pub provider: String,
    pub account: String,
    pub subscription: Option<String>,
    /// Fraction of the tightest known window consumed, 0.0–1.0.
    pub utilization: f64,
    pub five_hour: Option<WindowStatus>,
    pub seven_day: Option<WindowStatus>,
    /// Seconds until this account is usable again; absent when it is usable now.
    pub rate_limited_for_sec: Option<f64>,
    pub credential_expired: bool,
    /// Sessions currently pinned to this account.
    pub pinned_sessions: usize,
}

#[derive(Debug, Serialize)]
pub struct WindowStatus {
    pub utilization: f64,
    pub resets_in_sec: f64,
}

#[derive(Debug, Serialize)]
pub struct RouteStatus {
    pub base_url: String,
    pub warm: bool,
    pub requests: u64,
}

#[derive(Debug, Serialize)]
pub struct SessionStatus {
    pub session_id: String,
    pub lineages: usize,
    pub main_lineage: Option<String>,
    pub in_flight: u32,
    pub warms_fired: u64,
    pub episode_cycle: u32,
    pub tokens: Usage,
    pub last_activity_sec_ago: f64,
}

#[derive(Debug, Serialize)]
pub struct Totals {
    pub sessions_live: usize,
    pub warms_fired: u64,
    pub cache_read_total: u64,
    pub net_savings: f64,
}

/// Build a point-in-time snapshot of live daemon state for the /status endpoint.
pub fn status_snapshot(app: &AppState) -> StatusSnapshot {
    let cfg = app.cfg();
    let uptime_sec = app.started_at().elapsed().map(|d| d.as_secs()).unwrap_or(0);
    let hits: BTreeMap<String, u64> = app.route_hits().into_iter().collect();
    let routes = cfg
        .routes
        .iter()
        .map(|(name, route)| {
            (
                name.clone(),
                RouteStatus {
                    base_url: route.base_url.clone(),
                    warm: route.warm,
                    requests: hits.get(name).copied().unwrap_or(0),
                },
            )
        })
        .collect();

    let now = unix_now();

    // Accounts first, so the sessions lock is never held while the pool lock is.
    // Two locks in one scope invites a deadlock the moment either side changes.
    let accounts = {
        let pool = app.lock_pool();
        let window = |w: Option<crate::auth::pool::Window>| {
            w.map(|w| WindowStatus {
                utilization: round2(w.utilization),
                resets_in_sec: round1((w.resets_at - now).max(0.0)),
            })
        };
        pool.accounts()
            .iter()
            .map(|a| AccountStatus {
                provider: a.credential.provider.as_str().to_string(),
                account: a.label.clone(),
                subscription: a.credential.subscription.clone(),
                utilization: round2(a.quota.utilization(now)),
                five_hour: window(a.quota.five_hour),
                seven_day: window(a.quota.seven_day),
                rate_limited_for_sec: a
                    .exhausted_until
                    .filter(|until| *until > now)
                    .map(|until| round1(until - now)),
                credential_expired: a.credential.is_expired(now),
                pinned_sessions: pool.pinned_count(&a.label),
            })
            .collect::<Vec<_>>()
    };

    let mut sessions = Vec::new();
    let mut totals = Totals {
        sessions_live: 0,
        warms_fired: 0,
        cache_read_total: 0,
        net_savings: 0.0,
    };
    {
        let live = app.lock_sessions();
        totals.sessions_live = live.len();
        for (sid, entry) in live.iter() {
            let summary = entry.accum.to_json();
            totals.warms_fired += summary.warms_fired;
            totals.cache_read_total += summary.cache_read_total;
            totals.net_savings += summary.net_savings;
            sessions.push(SessionStatus {
                session_id: sid.clone(),
                lineages: entry.state.lineage_count(),
                main_lineage: entry
                    .state
                    .main_lineage_id()
                    .map(|l| l.as_str().to_string()),
                in_flight: entry.state.total_in_flight(),
                warms_fired: summary.warms_fired,
                episode_cycle: entry.episode.warm_count,
                tokens: entry.usage_totals,
                last_activity_sec_ago: round1(now - entry.last_activity),
            });
        }
    }
    totals.net_savings = round1(totals.net_savings);

    StatusSnapshot {
        uptime_sec,
        listen: cfg.listen.to_string(),
        routes,
        sessions,
        accounts,
        totals,
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

// ---- `switchboard stats` CLI ------------------------------------------------

/// Scan `logs_dir/*/summary.json` and print aggregate savings, either as a table
/// or JSON. Live sessions' summaries are at most one flush interval stale.
pub fn run_stats(logs_dir: &Path, as_json: bool) -> anyhow::Result<()> {
    let mut rows: Vec<(String, SummaryJson)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(logs_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let sid = entry.file_name().to_string_lossy().to_string();
                if let Some(summary) = read_summary(logs_dir, &sid) {
                    rows.push((sid, summary));
                }
            }
        }
    }
    // Most-savings first.
    rows.sort_by(|a, b| {
        b.1.net_savings
            .partial_cmp(&a.1.net_savings)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    if as_json {
        let list: Vec<_> = rows
            .iter()
            .map(|(sid, s)| {
                serde_json::json!({
                    "session_id": sid,
                    "warms_fired": s.warms_fired,
                    "episodes": s.episodes,
                    "cache_read_total": s.cache_read_total,
                    "rewrite_avoided_tokens": s.rewrite_avoided_tokens,
                    "warm_cost": s.warm_cost,
                    "rewrite_avoided_cost": s.rewrite_avoided_cost,
                    "net_savings": s.net_savings,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }

    if rows.is_empty() {
        println!("No sessions logged under {}", logs_dir.display());
        return Ok(());
    }

    // Table.
    println!(
        "{:<28} {:>6} {:>5} {:>12} {:>14} {:>12}",
        "session", "warms", "epis", "cache_read", "rewrite_avoid", "net_savings"
    );
    let mut t = SummaryJson::default();
    for (sid, s) in &rows {
        println!(
            "{:<28} {:>6} {:>5} {:>12} {:>14} {:>12.1}",
            truncate(sid, 28),
            s.warms_fired,
            s.episodes,
            s.cache_read_total,
            s.rewrite_avoided_tokens,
            s.net_savings
        );
        t.warms_fired += s.warms_fired;
        t.episodes += s.episodes;
        t.cache_read_total += s.cache_read_total;
        t.rewrite_avoided_tokens += s.rewrite_avoided_tokens;
        t.warm_cost += s.warm_cost;
        t.rewrite_avoided_cost += s.rewrite_avoided_cost;
        t.net_savings += s.net_savings;
    }
    println!(
        "{:<28} {:>6} {:>5} {:>12} {:>14} {:>12.1}",
        format!("TOTAL ({} sessions)", rows.len()),
        t.warms_fired,
        t.episodes,
        t.cache_read_total,
        t.rewrite_avoided_tokens,
        t.net_savings
    );
    println!(
        "\nnet_savings is in base-input-token units; multiply by your model's per-input-token price for dollars."
    );
    Ok(())
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…", &s[..max.saturating_sub(1)])
    }
}
