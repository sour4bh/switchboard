use std::time::Duration;

use crate::eventlog::Event;
use crate::state::{AppState, FlushAction, unix_now};

/// Apply a batch of flush actions: emit any session_end events, then write each
/// session's summary atomically through the writer thread. Must run outside the
/// sessions lock (emit re-locks).
fn apply(app: &AppState, actions: Vec<FlushAction>) {
    for action in actions {
        if let Some(main) = &action.end {
            app.emit(&action.session_id, main, Event::SessionEnd);
            // A retired session will never send again, so drop its account pin —
            // otherwise the pool's pin map grows for the daemon's whole lifetime.
            app.lock_pool().unpin(&action.session_id);
        }
        app.writer()
            .write_summary(action.session_id, action.summary_json);
    }
}

/// One flush pass: write dirty summaries and retire idle sessions.
pub fn flush_once(app: &AppState, now: f64, idle_timeout: f64) {
    let actions = app.collect_flush(now, idle_timeout);
    apply(app, actions);
}

/// Run the periodic flusher until aborted: on each tick, write dirty summaries and
/// retire idle sessions (session_end + final summary + eviction). Bounds daemon
/// memory over long uptimes and keeps summary.json fresh for `switchboard stats`.
pub async fn run(app: AppState) {
    let interval = Duration::from_secs_f64(app.cfg().logs.summary_flush_interval_sec.max(1.0));
    let idle_timeout = app.cfg().logs.session_idle_timeout_sec;
    loop {
        tokio::time::sleep(interval).await;
        flush_once(&app, unix_now(), idle_timeout);
    }
}

/// On shutdown: end + flush every live session so nothing is lost.
pub fn shutdown_flush(app: &AppState) {
    let actions = app.collect_all_for_shutdown();
    apply(app, actions);
}
