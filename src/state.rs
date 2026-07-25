use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{Duration, SystemTime};

use http::HeaderMap;
use parking_lot::{Mutex, MutexGuard};
use serde_json::Value;

use crate::auth::pool::AccountPool;
use crate::auth::store;
use crate::config::Config;
use crate::eventlog::{Event, EventRecord, EventWriterHandle, SummaryJson, read_summary};
use crate::lineage::LineageId;
use crate::usage::Usage;

/// Current unix time in seconds (fractional). Wall-clock, matching thermos parity
/// (event timestamps and idle math share this clock).
pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn summary_line(entry: &SessionEntry) -> String {
    serde_json::to_string(&entry.accum.to_json()).unwrap_or_default()
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

// ---- Per-lineage / per-session state ---------------------------------------

/// Mutable state for one cacheable-prefix lineage.
#[derive(Debug, Clone)]
pub struct LineageState {
    pub lineage_id: LineageId,
    pub first_seen: f64,
    pub last_request_sent: f64,
    /// NEG_INFINITY until the first response completes.
    pub last_response_end: f64,
    pub in_flight: u32,
    pub request_count: u64,
    /// Captured forward headers (auth included) for warm replay. Memory-only;
    /// never serialized to disk, /status, or logs.
    pub auth_headers: HeaderMap,
    pub last_request_body: Option<Arc<Value>>,
    pub has_tools: bool,
    pub route: String,
}

impl LineageState {
    fn new(lineage_id: LineageId, now: f64) -> LineageState {
        LineageState {
            lineage_id,
            first_seen: now,
            last_request_sent: now,
            last_response_end: f64::NEG_INFINITY,
            in_flight: 0,
            request_count: 0,
            auth_headers: HeaderMap::new(),
            last_request_body: None,
            has_tools: false,
            route: String::new(),
        }
    }
}

/// All lineages seen for one Claude Code session.
pub struct SessionState {
    pub session_id: String,
    lineages: HashMap<LineageId, LineageState>,
}

impl SessionState {
    pub(crate) fn new(session_id: String) -> SessionState {
        SessionState {
            session_id,
            lineages: HashMap::new(),
        }
    }

    pub fn on_request(
        &mut self,
        lineage: LineageId,
        body: Arc<Value>,
        headers: HeaderMap,
        route: &str,
        now: f64,
    ) {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let state = self
            .lineages
            .entry(lineage.clone())
            .or_insert_with(|| LineageState::new(lineage, now));
        state.in_flight += 1;
        state.request_count += 1;
        state.last_request_sent = now;
        state.auth_headers = headers;
        state.last_request_body = Some(body);
        state.has_tools = has_tools;
        state.route = route.to_string();
    }

    pub fn on_response(&mut self, lineage: &LineageId, now: f64) {
        if let Some(state) = self.lineages.get_mut(lineage) {
            state.in_flight = state.in_flight.saturating_sub(1);
            state.last_response_end = now;
        }
    }

    pub fn lineage(&self, id: &LineageId) -> Option<&LineageState> {
        self.lineages.get(id)
    }

    pub fn lineage_count(&self) -> usize {
        self.lineages.len()
    }

    pub fn total_in_flight(&self) -> u32 {
        self.lineages.values().map(|l| l.in_flight).sum()
    }

    /// The main lineage id: earliest first_seen (ties broken by id) among
    /// tool-bearing lineages.
    pub fn main_lineage_id(&self) -> Option<LineageId> {
        self.lineages
            .values()
            .filter(|s| s.has_tools)
            .min_by(|a, b| {
                a.first_seen
                    .partial_cmp(&b.first_seen)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.lineage_id.as_str().cmp(b.lineage_id.as_str()))
            })
            .map(|s| s.lineage_id.clone())
    }

    pub fn main_lineage(&self) -> Option<&LineageState> {
        let id = self.main_lineage_id()?;
        self.lineages.get(&id)
    }

    pub fn main_lineage_mut(&mut self) -> Option<&mut LineageState> {
        let id = self.main_lineage_id()?;
        self.lineages.get_mut(&id)
    }

    pub fn is_main_idle(&self, now: f64, idle_threshold_sec: f64) -> bool {
        match self.main_lineage() {
            Some(m) => m.in_flight == 0 && now - m.last_response_end >= idle_threshold_sec,
            None => false,
        }
    }

    pub fn subagent_active(&self, now: f64, window_sec: f64) -> bool {
        let main = self.main_lineage_id();
        for (id, s) in &self.lineages {
            if Some(id) == main.as_ref() {
                continue;
            }
            if s.in_flight > 0 {
                return true;
            }
            if now - s.last_request_sent.max(s.last_response_end) < window_sec {
                return true;
            }
        }
        false
    }
}

// ---- Warming episode + summary rollup --------------------------------------

/// Per-session warming state for one idle-with-active-subagent episode. Reset on
/// main resume or subagent quiescence.
#[derive(Debug, Clone)]
pub struct Episode {
    pub warm_count: u32,
    pub last_warm_sent: f64,
    pub in_progress: bool,
    pub cap_emitted: bool,
    pub main_request_count: Option<u64>,
}

impl Default for Episode {
    fn default() -> Episode {
        Episode {
            warm_count: 0,
            last_warm_sent: f64::NEG_INFINITY,
            in_progress: false,
            cap_emitted: false,
            main_request_count: None,
        }
    }
}

/// Running rollup of a session's warming payoff. State machine mirrors thermos
/// exactly: warm_fired counts; warm_result banks the last warm's cache_read as the
/// episode's at-risk prefix; resume_detected converts that prefix into an avoided
/// rewrite.
#[derive(Debug, Clone, Default)]
pub struct SummaryAccum {
    warms_fired: u64,
    cache_read_total: u64,
    episodes: u64,
    rewrite_avoided_tokens: u64,
    episode_prefix_tokens: u64,
}

impl SummaryAccum {
    pub fn observe(&mut self, event: &Event) {
        match event {
            Event::WarmFired { .. } => self.warms_fired += 1,
            Event::WarmResult { usage, .. } => {
                self.cache_read_total += usage.cache_read;
                self.episode_prefix_tokens = usage.cache_read;
            }
            Event::ResumeDetected if self.episode_prefix_tokens > 0 => {
                self.episodes += 1;
                self.rewrite_avoided_tokens += self.episode_prefix_tokens;
                self.episode_prefix_tokens = 0;
            }
            _ => {}
        }
    }

    /// Seed from a previously written summary so a resurrected session keeps its
    /// totals monotonic (episode_prefix is transient and legitimately resets).
    pub fn seed_from(prev: &SummaryJson) -> SummaryAccum {
        SummaryAccum {
            warms_fired: prev.warms_fired,
            cache_read_total: prev.cache_read_total,
            episodes: prev.episodes,
            rewrite_avoided_tokens: prev.rewrite_avoided_tokens,
            episode_prefix_tokens: 0,
        }
    }

    pub fn to_json(&self) -> SummaryJson {
        let warm_cost = 0.1 * self.cache_read_total as f64;
        let rewrite_avoided_cost = 1.25 * self.rewrite_avoided_tokens as f64;
        SummaryJson {
            warms_fired: self.warms_fired,
            cache_read_total: self.cache_read_total,
            rewrite_avoided_tokens: self.rewrite_avoided_tokens,
            episodes: self.episodes,
            warm_cost: round1(warm_cost),
            rewrite_avoided_cost: round1(rewrite_avoided_cost),
            net_savings: round1(rewrite_avoided_cost - warm_cost),
        }
    }
}

/// Everything the daemon tracks for one live session.
pub struct SessionEntry {
    pub state: SessionState,
    pub episode: Episode,
    pub accum: SummaryAccum,
    pub usage_totals: Usage,
    pub seen_lineages: HashSet<LineageId>,
    pub last_activity: f64,
    pub dirty: bool,
}

impl SessionEntry {
    fn new(session_id: String, accum: SummaryAccum, now: f64) -> SessionEntry {
        SessionEntry {
            state: SessionState::new(session_id),
            episode: Episode::default(),
            accum,
            usage_totals: Usage::default(),
            seen_lineages: HashSet::new(),
            last_activity: now,
            dirty: false,
        }
    }
}

/// Outcome of recording a request, telling the caller which first-sight events
/// to emit.
pub struct RequestObs {
    pub new_session: bool,
    pub new_lineage: bool,
    pub has_tools: bool,
}

/// One session's pending disk work, produced under the lock and applied outside it.
pub struct FlushAction {
    pub session_id: String,
    pub summary_json: String,
    /// Present when the session is being retired/ended: the main lineage id to
    /// stamp on the session_end event.
    pub end: Option<LineageId>,
}

// ---- Shared application state ----------------------------------------------

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

struct Inner {
    cfg: Config,
    http: reqwest::Client,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    /// Per-route request counters. Keys are fixed at startup, so lookups are
    /// lock-free reads and increments are atomic.
    route_hits: HashMap<String, AtomicU64>,
    writer: EventWriterHandle,
    started_at: SystemTime,
    /// Managed credentials. Behind its own lock so account selection never
    /// contends with session bookkeeping; same discipline as `sessions` — the
    /// guard must not be held across an `.await`.
    pool: Mutex<AccountPool>,
}

impl AppState {
    pub fn new(cfg: Config, writer: EventWriterHandle) -> anyhow::Result<AppState> {
        // No total request timeout: one streaming turn can run many minutes.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        let route_hits = cfg
            .routes
            .keys()
            .map(|k| (k.clone(), AtomicU64::new(0)))
            .collect();
        // Credentials are loaded once at startup; `switchboard accounts` writes
        // the files, and a restart picks them up.
        let credentials = store::load_all(&cfg.accounts.dir);
        let pool = AccountPool::new(credentials, cfg.accounts.pool);
        Ok(AppState(Arc::new(Inner {
            cfg,
            http,
            sessions: Mutex::new(HashMap::new()),
            route_hits,
            writer,
            started_at: SystemTime::now(),
            pool: Mutex::new(pool),
        })))
    }

    pub fn cfg(&self) -> &Config {
        &self.0.cfg
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.0.http
    }

    /// Lock the account pool. Never hold the guard across an `.await`.
    pub fn lock_pool(&self) -> MutexGuard<'_, AccountPool> {
        self.0.pool.lock()
    }

    pub fn writer(&self) -> &EventWriterHandle {
        &self.0.writer
    }

    pub fn started_at(&self) -> SystemTime {
        self.0.started_at
    }

    pub fn route_hit(&self, route: &str) {
        if let Some(counter) = self.0.route_hits.get(route) {
            counter.fetch_add(1, AtomicOrdering::Relaxed);
        }
    }

    pub fn route_hits(&self) -> Vec<(String, u64)> {
        self.0
            .route_hits
            .iter()
            .map(|(k, v)| (k.clone(), v.load(AtomicOrdering::Relaxed)))
            .collect()
    }

    /// Lock the sessions map. Callers (warmer, flusher, /status, embedders) must
    /// never hold this guard across an `.await`, and must never call
    /// `emit`/`observe_*` while holding it (those re-lock — parking_lot is not
    /// reentrant).
    pub fn lock_sessions(&self) -> MutexGuard<'_, HashMap<String, SessionEntry>> {
        self.0.sessions.lock()
    }

    /// Record a request and return which first-sight events to emit. Seeds a new
    /// session's summary from disk so a resurrected session stays monotonic.
    pub fn observe_request(
        &self,
        session_id: &str,
        lineage: &LineageId,
        body: Arc<Value>,
        headers: HeaderMap,
        route: &str,
        now: f64,
    ) -> RequestObs {
        // First sight of a session needs its prior summary off disk to seed the
        // accumulator. Read it BEFORE locking: the critical section must stay
        // synchronous and allocation-light, never blocked on file I/O. Racing
        // readers would load the same file, so a redundant seed is discarded
        // harmlessly by or_insert_with below.
        let seed = if self.0.sessions.lock().contains_key(session_id) {
            None
        } else {
            Some(
                read_summary(&self.0.cfg.logs.dir, session_id)
                    .map(|prev| SummaryAccum::seed_from(&prev))
                    .unwrap_or_default(),
            )
        };

        let mut sessions = self.0.sessions.lock();
        let entry = sessions.entry(session_id.to_string()).or_insert_with(|| {
            SessionEntry::new(session_id.to_string(), seed.unwrap_or_default(), now)
        });
        let new_session = entry.seen_lineages.is_empty();
        let new_lineage = !entry.seen_lineages.contains(lineage);
        entry
            .state
            .on_request(lineage.clone(), body, headers, route, now);
        if new_lineage {
            entry.seen_lineages.insert(lineage.clone());
        }
        entry.last_activity = now;
        let has_tools = entry
            .state
            .lineage(lineage)
            .map(|l| l.has_tools)
            .unwrap_or(false);
        RequestObs {
            new_session,
            new_lineage,
            has_tools,
        }
    }

    /// Record a completed response (decrement in_flight). Called exactly once per
    /// request by the tee Finalizer or the send-failure path.
    pub fn observe_response(&self, session_id: &str, lineage: &LineageId, now: f64) {
        let mut sessions = self.0.sessions.lock();
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.state.on_response(lineage, now);
            entry.last_activity = now;
        }
    }

    /// One periodic flush pass: write summaries for dirty sessions, and for
    /// sessions idle beyond `idle_timeout` emit a session_end + final summary and
    /// retire them from the map. Collect-under-lock, apply-outside.
    pub fn collect_flush(&self, now: f64, idle_timeout: f64) -> Vec<FlushAction> {
        let mut actions = Vec::new();
        let mut sessions = self.0.sessions.lock();
        let mut retire: Vec<String> = Vec::new();
        for (sid, entry) in sessions.iter_mut() {
            // Never retire a session with work outstanding. A proxied request
            // (in_flight) or an in-progress warm both span an .await during which
            // their completion re-locks this map; evicting underneath them drops
            // the response/warm_result accounting on the floor and leaves the
            // summary skewed (e.g. warm_fired banked with no matching cache_read).
            let busy = entry.state.total_in_flight() > 0 || entry.episode.in_progress;
            if !busy && now - entry.last_activity > idle_timeout {
                actions.push(FlushAction {
                    session_id: sid.clone(),
                    summary_json: summary_line(entry),
                    end: Some(
                        entry
                            .state
                            .main_lineage_id()
                            .unwrap_or_else(LineageId::empty),
                    ),
                });
                retire.push(sid.clone());
            } else if entry.dirty {
                entry.dirty = false;
                actions.push(FlushAction {
                    session_id: sid.clone(),
                    summary_json: summary_line(entry),
                    end: None,
                });
            }
        }
        for sid in retire {
            sessions.remove(&sid);
        }
        actions
    }

    /// Shutdown: end + flush every live session and clear the map.
    pub fn collect_all_for_shutdown(&self) -> Vec<FlushAction> {
        let mut sessions = self.0.sessions.lock();
        let actions: Vec<FlushAction> = sessions
            .iter()
            .map(|(sid, entry)| FlushAction {
                session_id: sid.clone(),
                summary_json: summary_line(entry),
                end: Some(
                    entry
                        .state
                        .main_lineage_id()
                        .unwrap_or_else(LineageId::empty),
                ),
            })
            .collect();
        sessions.clear();
        actions
    }

    /// The single event-emission entry point: fold the event into the summary
    /// accumulator, mark the session dirty, then hand a serialized line to the
    /// writer thread. MUST NOT be called while holding the sessions lock.
    pub fn emit(&self, session_id: &str, lineage: &LineageId, event: Event) {
        let now = unix_now();
        {
            let mut sessions = self.0.sessions.lock();
            if let Some(entry) = sessions.get_mut(session_id) {
                entry.accum.observe(&event);
                entry.dirty = true;
                entry.last_activity = now;
                if let Event::Usage { usage } = &event {
                    entry.usage_totals.uncached_input += usage.uncached_input;
                    entry.usage_totals.cache_read += usage.cache_read;
                    entry.usage_totals.cache_creation += usage.cache_creation;
                    entry.usage_totals.output += usage.output;
                }
            }
        }
        let record = EventRecord {
            ts: round3(now),
            lineage_id: lineage.clone(),
            event,
        };
        self.0
            .writer
            .append(session_id.to_string(), record.to_line());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(model: &str, tools: bool) -> Arc<Value> {
        let tools = if tools {
            json!([{"name": "Read"}])
        } else {
            json!([])
        };
        Arc::new(json!({"model": model, "tools": tools}))
    }

    #[test]
    fn main_lineage_is_earliest_tool_bearing() {
        let mut s = SessionState::new("s".into());
        // A subagent (tools) at t=1, main (tools) at t=0.5, a tool-less lineage at t=0.
        s.on_request(
            LineageId::from_request_body(&json!({"model":"x"})),
            body("x", false),
            HeaderMap::new(),
            "r",
            0.0,
        );
        let main_id =
            LineageId::from_request_body(&json!({"model":"main","tools":[{"name":"Read"}]}));
        s.on_request(
            main_id.clone(),
            body("main", true),
            HeaderMap::new(),
            "r",
            0.5,
        );
        s.on_request(
            LineageId::from_request_body(&json!({"model":"sub","tools":[{"name":"Read"}]})),
            body("sub", true),
            HeaderMap::new(),
            "r",
            1.0,
        );
        assert_eq!(s.main_lineage_id().unwrap(), main_id);
    }

    #[test]
    fn idle_and_subagent_active_transitions() {
        let mut s = SessionState::new("s".into());
        let main_id =
            LineageId::from_request_body(&json!({"model":"main","tools":[{"name":"Read"}]}));
        let sub_id =
            LineageId::from_request_body(&json!({"model":"sub","tools":[{"name":"Read"}]}));

        s.on_request(
            main_id.clone(),
            body("main", true),
            HeaderMap::new(),
            "r",
            0.0,
        );
        s.on_response(&main_id, 1.0); // main done at t=1
        s.on_request(
            sub_id.clone(),
            body("sub", true),
            HeaderMap::new(),
            "r",
            2.0,
        ); // sub in flight

        // At t=300, main idle for 299s (>=270), subagent still in flight.
        assert!(s.is_main_idle(300.0, 270.0));
        assert!(s.subagent_active(300.0, 540.0));

        // Sub responds; then far in the future it's no longer active.
        s.on_response(&sub_id, 305.0);
        assert!(!s.subagent_active(305.0 + 600.0, 540.0));
    }

    #[test]
    fn in_flight_never_goes_negative() {
        let mut s = SessionState::new("s".into());
        let id = LineageId::from_request_body(&json!({"model":"m"}));
        s.on_request(id.clone(), body("m", false), HeaderMap::new(), "r", 0.0);
        s.on_response(&id, 1.0);
        s.on_response(&id, 2.0); // extra response — saturating
        assert_eq!(s.lineage(&id).unwrap().in_flight, 0);
    }

    #[test]
    fn summary_accum_matches_thermos_state_machine() {
        let mut a = SummaryAccum::default();
        let l = LineageId::empty();
        let _ = &l;
        // Fire two warms, second banks 1000 cache_read as the at-risk prefix.
        a.observe(&Event::WarmFired {
            cycle: 1,
            idle_for_sec: 0.0,
            subagent_active: true,
        });
        a.observe(&Event::WarmResult {
            cycle: 1,
            usage: Usage {
                cache_read: 900,
                ..Default::default()
            },
            ttl_refreshed: true,
        });
        a.observe(&Event::WarmFired {
            cycle: 2,
            idle_for_sec: 0.0,
            subagent_active: true,
        });
        a.observe(&Event::WarmResult {
            cycle: 2,
            usage: Usage {
                cache_read: 1000,
                ..Default::default()
            },
            ttl_refreshed: true,
        });
        // Resume converts the last prefix (1000) into an avoided rewrite.
        a.observe(&Event::ResumeDetected);
        let s = a.to_json();
        assert_eq!(s.warms_fired, 2);
        assert_eq!(s.cache_read_total, 1900);
        assert_eq!(s.episodes, 1);
        assert_eq!(s.rewrite_avoided_tokens, 1000);
        assert_eq!(s.warm_cost, round1(0.1 * 1900.0));
        assert_eq!(s.rewrite_avoided_cost, round1(1.25 * 1000.0));
        assert_eq!(s.net_savings, round1(1.25 * 1000.0 - 0.1 * 1900.0));

        // Resume without an intervening warm banks nothing.
        a.observe(&Event::ResumeDetected);
        assert_eq!(a.to_json().episodes, 1);
    }

    #[test]
    fn seed_from_preserves_totals() {
        let prev = SummaryJson {
            warms_fired: 5,
            cache_read_total: 1234,
            rewrite_avoided_tokens: 999,
            episodes: 2,
            ..Default::default()
        };
        let seeded = SummaryAccum::seed_from(&prev).to_json();
        assert_eq!(seeded.warms_fired, 5);
        assert_eq!(seeded.cache_read_total, 1234);
        assert_eq!(seeded.rewrite_avoided_tokens, 999);
        assert_eq!(seeded.episodes, 2);
    }
}
