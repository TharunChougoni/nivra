use super::*;

pub(crate) fn portfolio_equity(portfolio: &serde_json::Value) -> Option<String> {
    serde_json::from_value::<Portfolio>(portfolio.clone())
        .ok()
        .and_then(|p| p.equity().ok())
        .map(|equity| equity.to_string())
}
/// The equity the controller computed for this view, or the portfolio's own
/// when a view does not carry one.
fn view_equity(view: &serde_json::Value) -> Option<String> {
    match view.get("portfolio_equity") {
        Some(equity) => equity.as_str().map(str::to_owned),
        None => portfolio_equity(&view["portfolio"]),
    }
}
/// Held marks the view records as older than the executable bound. The view's
/// `as_of_ms` is the only clock used; a view without one proves nothing stale.
/// The controller's own list at that clock is used when the view carries it.
pub(crate) fn stale_held_marks(view: &serde_json::Value) -> Vec<nivra_core::execution::StaleMark> {
    let at = view["as_of_ms"].as_i64().unwrap_or(0);
    if at <= 0 {
        return Vec::new();
    }
    if let Some(marks) = view.get("portfolio_stale_marks") {
        return Vec::deserialize(marks).unwrap_or_default();
    }
    serde_json::from_value::<Portfolio>(view["portfolio"].clone())
        .map(|portfolio| portfolio.stale_marks(at))
        .unwrap_or_default()
}

/// How much of the reported equity rests on older marks. The equity keeps the
/// recorded marks; this only says whether they are inside the bound.
pub(crate) fn portfolio_valuation(view: &serde_json::Value) -> serde_json::Value {
    use serde_json::json;
    let stale = stale_held_marks(view);
    json!({
        "basis": "recorded_position_marks",
        "marks_fresh": stale.is_empty(),
        "stale_mark_count": stale.len(),
        "stale_instruments": stale.iter().map(|mark| mark.instrument_key.clone()).collect::<Vec<_>>(),
        "oldest_mark_age_ms": stale.iter().map(|mark| mark.age_ms).max(),
        "max_age_ms": nivra_core::market::MAX_FINANCIAL_AGE_MS,
    })
}

pub(crate) fn portfolio_positions(portfolio: &serde_json::Value) -> Vec<serde_json::Value> {
    portfolio["positions"]
        .as_object()
        .map(|positions| positions.values().cloned().collect())
        .unwrap_or_default()
}
pub(crate) fn fill_fees(portfolio: &serde_json::Value) -> Option<String> {
    let fills = portfolio["fills"].as_array()?;
    fills
        .iter()
        .try_fold(nivra_core::finance::Amount::ZERO, |sum, fill| {
            let fee = nivra_core::finance::Amount::parse(fill["fee"].as_str()?).ok()?;
            sum.checked_add(fee).ok()
        })
        .map(|total| total.to_string())
}
pub(crate) fn expected_operator_stop(portfolio: &serde_json::Value) -> bool {
    portfolio["stopped"] == true && portfolio["halted"] == false && portfolio["closed"] == false
}
pub(crate) fn stop_classification(portfolio: &serde_json::Value) -> Option<&'static str> {
    (portfolio["stopped"] == true).then(|| {
        if expected_operator_stop(portfolio) {
            "expected_not_failure"
        } else {
            "operator_review_required"
        }
    })
}
/// True while the controller is in an active trading session. A sleeping or
/// closed book carries overnight marks that are expected to be old, so its
/// held-quote freshness is valuation context, not an operator alert. Older
/// views without the explicit flag fall back to `closed` and the status line.
fn session_active(view: &serde_json::Value) -> bool {
    if let Some(active) = view.get("session_active").and_then(|value| value.as_bool()) {
        return active;
    }
    if view["portfolio"]["closed"] == true {
        return false;
    }
    !view["status"]
        .as_str()
        .is_some_and(|status| status.starts_with("sleeping_"))
}
/// `reason` for a book latch, `reason:sleeve` for a sleeve latch.
fn risk_latch_code(latch: &serde_json::Value) -> Option<String> {
    let reason = latch["reason"].as_str()?;
    Some(match latch["scope"]["sleeve"].as_str() {
        Some(sleeve) => format!("{reason}:{sleeve}"),
        None => reason.to_string(),
    })
}

pub(crate) fn derived_alerts(view: &serde_json::Value) -> Vec<serde_json::Value> {
    use serde_json::json;
    let at = view["as_of_ms"].as_i64().unwrap_or(0);
    let mut alerts = Vec::new();
    let mut push = |id: &str, severity: &str, message: &str, source: &str| {
        alerts.push(json!({
            "id":id,"severity":severity,"message":message,"source":source,
            "observed_at_ms":at,"delivery":"workspace_only","execution_authority":false
        }));
    };
    if view["portfolio"]["halted"] == true {
        push(
            "book_halted",
            "critical",
            "The paper book is halted; protective exits only.",
            "portfolio",
        );
    }
    if view["risk"]["mode"] == "reducing" {
        let codes: Vec<String> = view["risk"]["latches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(risk_latch_code)
            .collect();
        let detail = if codes.is_empty() {
            String::new()
        } else {
            format!(" ({})", codes.join(", "))
        };
        push(
            "risk_reducing",
            "warning",
            &format!("Risk latch active{detail}; new entries blocked while exits continue."),
            "risk",
        );
    }
    if view["portfolio"]["stopped"] == true {
        push(
            "book_stopped",
            if expected_operator_stop(&view["portfolio"]) {
                "info"
            } else {
                "critical"
            },
            if expected_operator_stop(&view["portfolio"]) {
                "Expected protection (expected_not_failure): the operator-stopped paper book requires explicit reviewed resume."
            } else {
                "The paper controller is stopped; inspect original halt and book state."
            },
            "portfolio",
        );
    }
    if view["portfolio"]["closed"] == true {
        push(
            "book_closed",
            "info",
            "The paper book is closed.",
            "portfolio",
        );
    }
    if view["read_failure_reason"].is_string() {
        push(
            "read_failure",
            "error",
            "The last market read failed; a valid receipt is required.",
            "market_data",
        );
    }
    if matches!(
        view["market_feed"]["state"].as_str(),
        Some("stale" | "unavailable" | "disconnected")
    ) {
        push(
            "feed_stale",
            "warning",
            "The market feed is not currently fresh.",
            "market_feed",
        );
    }
    if view["readiness"]["status"]
        .as_str()
        .is_some_and(|status| status.starts_with("model_roles_blocked"))
    {
        push(
            "model_roles_blocked",
            "warning",
            "At least one configured model identity is blocked.",
            "readiness",
        );
    }
    if view["history_preparation"]["status"]
        .as_str()
        .is_some_and(|status| matches!(status, "PARTIAL" | "FAILED" | "BLOCKED"))
    {
        push(
            "history_partial",
            "info",
            "History preparation is incomplete; gaps stay explicit.",
            "history_preparation",
        );
    }
    if view["operational_health"]["disk_space"]["status"] == "low" {
        push(
            "low_disk_space",
            "warning",
            "Available disk space on the data volume is below the configured threshold.",
            "operational_health",
        );
    }
    if session_active(view) {
        for mark in stale_held_marks(view) {
            alerts.push(json!({
                "id":format!("held_quote_stale:{}", mark.instrument_key),
                "severity":"warning",
                "message":format!(
                    "{} has no executable quote; entries in the {} sleeve wait for a fresh mark.",
                    mark.instrument_key,
                    mark.sleeve.as_str()
                ),
                "source":"portfolio","observed_at_ms":at,
                "delivery":"workspace_only","execution_authority":false
            }));
        }
    }
    alerts
}
#[derive(Clone, Debug)]
pub(crate) struct PreparedSummary {
    pub(crate) json: String,
    pub(crate) gz: Vec<u8>,
    pub(crate) etag: String,
    pub(crate) revisions: serde_json::Value,
}

static PREPARED_SUMMARY: std::sync::RwLock<Option<Arc<PreparedSummary>>> =
    std::sync::RwLock::new(None);
static PUBLISH_GATE: Mutex<PublishGate> = Mutex::new(PublishGate::new());

/// Least time between two `summary_changed` frames.
const ANNOUNCE_MIN_MS: i64 = 1_000;
/// A summary with no announced change is still announced this often, so its
/// own figures (feed age, cash, clock) keep refreshing.
const REFRESH_MS: i64 = 5_000;
/// Least time between two announced changes of one revision; others have none.
const ROLL_MIN_MS: &[(&str, i64)] = &[("scanner", 15_000)];

/// Chooses which revisions clients are told about, and when.
pub(super) struct PublishGate {
    /// Each announced revision with the time it last rolled forward.
    announced: std::collections::BTreeMap<String, (serde_json::Value, i64)>,
    /// When `summary_changed` last fired.
    announced_at_ms: Option<i64>,
}

impl PublishGate {
    pub(super) const fn new() -> Self {
        Self {
            announced: std::collections::BTreeMap::new(),
            announced_at_ms: None,
        }
    }

    /// Folds in the current revisions at `now_ms` and says whether to fire
    /// `summary_changed`. A revision rolls forward only when its minimum
    /// interval has passed and the frame fires.
    pub(super) fn step(&mut self, current: &serde_json::Value, now_ms: i64) -> bool {
        let since = |at: i64| now_ms.saturating_sub(at);
        let rolled = current
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, revision)| match self.announced.get(key.as_str()) {
                None => true,
                Some((held, at)) => {
                    let min = ROLL_MIN_MS
                        .iter()
                        .find(|(name, _)| name == key)
                        .map_or(0, |(_, min)| *min);
                    held != *revision && since(*at) >= min
                }
            })
            .collect::<Vec<_>>();
        let quiet = self.announced_at_ms.map_or(i64::MAX, since);
        let fire = (!rolled.is_empty() && quiet >= ANNOUNCE_MIN_MS) || quiet >= REFRESH_MS;
        if fire {
            for (key, revision) in rolled {
                self.announced
                    .insert(key.clone(), (revision.clone(), now_ms));
            }
            self.announced_at_ms = Some(now_ms);
        }
        fire
    }

    /// The revisions the summary body embeds: the announced ones, never
    /// newer, because clients compare them to choose what to fetch.
    pub(super) fn announced(&self) -> serde_json::Value {
        self.announced
            .iter()
            .map(|(key, (revision, _))| (key.clone(), revision.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
}

pub(crate) fn update_prepared_summary(
    view: &serde_json::Value,
    root: Option<&Path>,
) -> Arc<PreparedSummary> {
    replace_prepared_summary(view, revisions(view, root))
}

pub fn refresh_prepared_summary(view: &serde_json::Value, root: Option<&Path>) {
    let _ = update_prepared_summary(view, root);
}

/// Builds one dashboard view on the publisher thread from what the caller
/// captured. `None` keeps the last view.
pub type ViewBuild = Box<dyn FnOnce() -> Option<serde_json::Value> + Send>;

/// A view waiting for the summary publisher thread.
struct SummaryJob {
    view: JobView,
    root: Option<PathBuf>,
}

enum JobView {
    Ready(serde_json::Value),
    /// Built on the publisher thread, then stored in `shared` for the other
    /// routes, so the caller never builds, copies or locks the view.
    Build {
        build: ViewBuild,
        shared: Arc<Mutex<serde_json::Value>>,
    },
}

/// One coalescing slot: a newer view replaces one not yet encoded, and the
/// publisher always encodes the newest view before it sleeps, so the final
/// state is never dropped.
struct PublisherSlot {
    pending: Option<SummaryJob>,
    encoding: bool,
}

static PUBLISHER: Mutex<PublisherSlot> = Mutex::new(PublisherSlot {
    pending: None,
    encoding: false,
});
static PUBLISHER_CHANGED: std::sync::Condvar = std::sync::Condvar::new();
static PUBLISHER_STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn publisher_slot() -> std::sync::MutexGuard<'static, PublisherSlot> {
    match PUBLISHER.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_publisher(
    slot: std::sync::MutexGuard<'static, PublisherSlot>,
) -> std::sync::MutexGuard<'static, PublisherSlot> {
    match PUBLISHER_CHANGED.wait(slot) {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn start_publisher() -> bool {
    std::thread::Builder::new()
        .name("dashboard-summary".into())
        .spawn(|| {
            loop {
                let job = {
                    let mut slot = publisher_slot();
                    loop {
                        if let Some(job) = slot.pending.take() {
                            slot.encoding = true;
                            break job;
                        }
                        slot = wait_publisher(slot);
                    }
                };
                // A failed build or encode keeps the previous summary; it
                // must not stop later views. The job is consumed either way.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    encode_summary(job);
                }));
                publisher_slot().encoding = false;
                PUBLISHER_CHANGED.notify_all();
            }
        })
        .is_ok()
}

/// Hands the loop's view to the publisher thread, which redacts, hashes and
/// compresses it and announces it when [`PublishGate`] fires. The controller
/// thread only swaps the view into the slot.
pub fn publish_summary(view: serde_json::Value, root: Option<&Path>) {
    publish_job(SummaryJob {
        view: JobView::Ready(view),
        root: root.map(Path::to_path_buf),
    });
}

/// [`publish_summary`] for the controller's shared view: the publisher thread
/// runs `build`, stores the view in `shared` and encodes it, after the
/// controller has moved on. A build not yet started is replaced by a newer one.
pub fn publish_built_summary(
    shared: &Arc<Mutex<serde_json::Value>>,
    root: Option<&Path>,
    build: ViewBuild,
) {
    publish_job(SummaryJob {
        view: JobView::Build {
            build,
            shared: Arc::clone(shared),
        },
        root: root.map(Path::to_path_buf),
    });
}

fn publish_job(job: SummaryJob) {
    if !*PUBLISHER_STARTED.get_or_init(start_publisher) {
        // Without a publisher thread the view is encoded here, never lost.
        encode_summary(job);
        return;
    }
    publisher_slot().pending = Some(job);
    PUBLISHER_CHANGED.notify_all();
}

fn encode_summary(job: SummaryJob) {
    let SummaryJob { view, root } = job;
    let (view, shared) = match view {
        JobView::Ready(view) => (view, None),
        JobView::Build { build, shared } => match build() {
            Some(view) => (view, Some(shared)),
            None => return,
        },
    };
    let current = revisions(&view, root.as_deref());
    let (fire, announced) = {
        let mut gate = match PUBLISH_GATE.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        (gate.step(&current, millis()), gate.announced())
    };
    let prepared = replace_prepared_summary(&view, announced);
    // Before the announcement, so a client that follows it reads this view.
    if let Some(shared) = shared {
        *shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = view;
    }
    if fire {
        crate::event_feed::summary_changed(&prepared.etag, &prepared.revisions);
    }
}

/// Wait until every view handed to the publisher is encoded.
#[cfg(test)]
pub(crate) fn flush_summary() {
    let mut slot = publisher_slot();
    while slot.pending.is_some() || slot.encoding {
        slot = wait_publisher(slot);
    }
}

fn replace_prepared_summary(
    view: &serde_json::Value,
    revisions: serde_json::Value,
) -> Arc<PreparedSummary> {
    let mut body = build_summary_envelope(view);
    body["revisions"] = revisions.clone();
    let body = crate::transcript::redact(&body);
    let text = body.to_string();
    let etag = format!("\"{}\"", &digest(text.as_bytes())[..16]);
    let gz = super::super::gzip(text.as_bytes(), 1);
    let prepared = Arc::new(PreparedSummary {
        json: text,
        gz,
        etag,
        revisions,
    });
    let mut lock = match PREPARED_SUMMARY.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *lock = Some(Arc::clone(&prepared));
    prepared
}

pub(crate) fn get_prepared_summary() -> Option<Arc<PreparedSummary>> {
    let lock = match PREPARED_SUMMARY.read() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    lock.clone()
}

#[cfg(test)]
pub(crate) fn reset_prepared_summary() {
    flush_summary();
    let mut lock = match PREPARED_SUMMARY.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    *lock = None;
    *PUBLISH_GATE.lock().unwrap() = PublishGate::new();
}

pub(crate) fn build_summary_envelope(view: &serde_json::Value) -> serde_json::Value {
    let portfolio = &view["portfolio"];
    let mut body = envelope(view);
    body["status"] = view["status"].clone();
    body["model_status"] = view["model_status"].clone();
    body["entry_status"] = view["entry_status"].clone();
    body["model_led"] = view["model_led"].clone();
    body["capital"] = view["capital"].clone();
    body["sleeves"] = view["sleeves"].clone();
    body["chart_indices"] = view["chart_indices"].clone();
    body["cash"] = portfolio["cash"].clone();
    body["equity"] = view_equity(view)
        .map(serde_json::Value::String)
        .unwrap_or(serde_json::Value::Null);
    body["valuation"] = portfolio_valuation(view);
    body["counts"] = serde_json::json!({
        "positions":portfolio["positions"].as_object().map_or(0,|v|v.len()),
        "fills":portfolio["fills"].as_array().map_or(0,|v|v.len()),
        "universe":view["universe_size"],
        "scanned":view["scanned_count"],
        "pending":view["pending_count"]
    });
    body["state"] = serde_json::json!({
        "stopped":portfolio["stopped"],"halted":portfolio["halted"],"closed":portfolio["closed"],
        "health":portfolio["health"],"phase":view["status"],"stop_classification":stop_classification(portfolio)
    });
    body["market_feed"] = view["market_feed"].clone();
    body["instrument_display"] = view["instrument_display"].clone();
    body["readiness"] = serde_json::json!({
        "status":view["readiness"]["status"],"reason":view["readiness"]["lifecycle"]["reason"],
        "history":view["readiness"]["history"]
    });
    body["planner"] = serde_json::json!({
        "status":view["planner"]["status"],"decision_id":view["planner"]["decision_id"],
        "pending_attempt":view["planner"]["pending_attempt"],"pending_events":view["planner"]["pending_events"]
    });
    body["research_library"] = view["research_library"].clone();
    // Copy the controller's already-captured read-only projections verbatim.
    // This GET never samples a clock, reads the queue/state, recomputes the
    // research status or renews freshness; an absent field stays absent.
    if let Some(value) = view.get("research_tasks") {
        body["research_tasks"] = value.clone();
    }
    if let Some(value) = view.get("research_loop").filter(|value| !value.is_null()) {
        body["research_loop"] = value.clone();
    }
    if let Some(operational) = view.get("operational_health") {
        body["operational_health"] = operational.clone();
    }
    if let Some(latency) = view.get("controller_latency") {
        body["controller_latency"] = latency.clone();
    }
    if let Some(strategy) = view.get("strategy_execution") {
        body["strategy_execution"] = strategy.clone();
    }
    if let Some(authority) = view.get("options_authority").filter(|v| !v.is_null()) {
        body["options_authority"] = authority.clone();
    }
    if let Some(swing_plan) = view.get("swing_plan").filter(|v| !v.is_null()) {
        body["swing_plan"] = swing_plan.clone();
    }
    if let Some(risk) = view.get("risk").filter(|value| !value.is_null()) {
        body["risk"] = risk.clone();
    }
    body["oldest_scan_age_ms"] = view["oldest_scan_age_ms"].clone();
    let alerts = derived_alerts(view);
    body["alert_count"] = serde_json::json!(alerts.len());
    body["alerts"] = serde_json::json!(alerts);
    body
}

pub(super) fn process_memory() -> serde_json::Value {
    read_process_memory(Path::new("/proc/self/status"))
}

pub(super) fn read_process_memory(path: &Path) -> serde_json::Value {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_process_memory(&text),
        Err(_) => unavailable_process_memory("proc_status_unavailable"),
    }
}

pub(super) fn parse_process_memory(text: &str) -> serde_json::Value {
    let mut rss_anon = None;
    let mut vm_rss = None;
    let mut vm_hwm = None;
    let mut vm_swap = None;
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let slot = match key {
            "RssAnon" => &mut rss_anon,
            "VmRSS" => &mut vm_rss,
            "VmHWM" => &mut vm_hwm,
            "VmSwap" => &mut vm_swap,
            _ => continue,
        };
        let mut parts = rest.split_whitespace();
        let Some(value) = parts.next().and_then(|v| v.parse::<u64>().ok()) else {
            return unavailable_process_memory("proc_status_unparsable");
        };
        if parts.next() != Some("kB") || parts.next().is_some() {
            return unavailable_process_memory("proc_status_unparsable");
        }
        *slot = Some(value);
    }
    match (rss_anon, vm_rss, vm_hwm, vm_swap) {
        (Some(rss_anon_kib), Some(vm_rss_kib), Some(vm_hwm_kib), Some(vm_swap_kib)) => {
            serde_json::json!({
                "status": "available",
                "unavailable": false,
                "source": "/proc/self/status",
                "unit": "KiB",
                "rss_anon_kib": rss_anon_kib,
                "vm_rss_kib": vm_rss_kib,
                "vm_hwm_kib": vm_hwm_kib,
                "vm_swap_kib": vm_swap_kib,
            })
        }
        _ => unavailable_process_memory("proc_status_unparsable"),
    }
}

fn unavailable_process_memory(reason: &'static str) -> serde_json::Value {
    serde_json::json!({
        "status": "unavailable",
        "unavailable": true,
        "source": "/proc/self/status",
        "unit": "KiB",
        "reason": reason,
    })
}

pub(crate) fn summary(
    head: &str,
    view: &Arc<Mutex<serde_json::Value>>,
    root: Option<&Path>,
) -> Response {
    let prepared = if let Some(p) = get_prepared_summary() {
        p
    } else {
        let Ok(view) = view.lock() else {
            return error("503 Service Unavailable", "status_unavailable");
        };
        update_prepared_summary(&view, root)
    };
    let matched = values(head, "if-none-match") == [prepared.etag.as_str()];
    if matched {
        let mut reply = response("304 Not Modified", "application/json", "");
        reply.cache = Cow::Borrowed("private, no-cache");
        reply.etag = Some(prepared.etag.clone());
        return reply;
    }
    let (body, encoding) = if super::super::accepts_gzip(head) {
        (prepared.gz.clone(), Some("gzip"))
    } else {
        (prepared.json.as_bytes().to_vec(), None)
    };
    let mut reply = response("200 OK", "application/json", body);
    reply.cache = Cow::Borrowed("private, no-cache");
    reply.etag = Some(prepared.etag.clone());
    if let Some(enc) = encoding {
        reply.encoding = Some(enc);
    }
    reply.vary = true;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn held_quote_stale_alerts_only_fire_while_the_session_is_active() {
        let base = json!({
            "as_of_ms": 1_795_000_000_000_i64,
            "status": "strategy_execution_active",
            "session_active": true,
            "portfolio_stale_marks": [{
                "instrument_key": "NSE_EQ|GCSL",
                "sleeve": "cash_swing",
                "age_ms": 36_000_000
            }]
        });
        let active = derived_alerts(&base);
        assert!(
            active
                .iter()
                .any(|alert| alert["id"] == "held_quote_stale:NSE_EQ|GCSL")
        );

        let mut sleeping = base.clone();
        sleeping["session_active"] = json!(false);
        sleeping["status"] = json!("sleeping_until_configured_session");
        assert!(derived_alerts(&sleeping).iter().all(|alert| {
            !alert["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("held_quote_stale:"))
        }));

        // Views from older builds infer closure from the book and phase.
        let mut closed = base.clone();
        closed.as_object_mut().unwrap().remove("session_active");
        closed["portfolio"] = json!({"closed": true});
        assert!(derived_alerts(&closed).iter().all(|alert| {
            !alert["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("held_quote_stale:"))
        }));
    }
}
