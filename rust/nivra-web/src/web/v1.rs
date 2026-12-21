//! Authenticated v1 projections. No financial writes or execution authority.
use super::*;
use chrono::NaiveDate;
use nivra_core::execution::Portfolio;
use nivra_core::feature_store::FeatureStore;
use router::Route;

mod book;
mod journal;
mod market;
mod ops;
mod performance;
pub(crate) use performance::DayCache;
mod progress;
mod research;
mod revision;
mod selection;
pub mod series;
mod stream;
mod summary;
mod transcript;
use book::*;
use market::*;
use ops::*;
pub(crate) use revision::revisions;
use revision::*;
pub(crate) use series::ArchiveReader;
use series::*;
use stream::*;
pub(crate) use stream::{PriceBatches, poll_events, start_sse, wants_sse};
#[cfg(test)]
pub(crate) use summary::reset_prepared_summary;
use summary::*;
pub use summary::{ViewBuild, publish_built_summary, publish_summary, refresh_prepared_summary};

pub(crate) fn error(code: &'static str, reason: &str) -> Response {
    response(
        code,
        "application/json",
        serde_json::json!({"v":1,"error":reason}).to_string(),
    )
}
pub(crate) fn dispatch(
    route: std::result::Result<Route, &'static str>,
    head: &str,
    ctx: &Ctx,
    session_root: Option<&Path>,
) -> Response {
    let (view, settings) = (&ctx.view, &ctx.settings);
    let (features, equity) = (ctx.features.as_ref(), ctx.equity.as_ref());
    let (instrument_catalog, archive) = (ctx.instrument_catalog.as_ref(), ctx.archive.as_deref());
    match route {
        Ok(Route::Meta) => meta(head, view, settings, archive),
        Ok(Route::Summary) => summary(head, view, session_root),
        Ok(Route::Performance) => {
            performance::read(head, session_root, view, &ctx.performance_days)
        }
        Ok(Route::Portfolio) => portfolio(head, view),
        Ok(Route::Fills(query)) => fills(head, query, view),
        Ok(Route::Plans(query)) => plans(head, query, view),
        Ok(Route::Scanner(query)) => scanner(head, query, view, settings),
        Ok(Route::Instruments(query)) => instruments(head, query, view, instrument_catalog),
        Ok(Route::InstrumentChain(query)) => {
            instrument_chain(head, query, view, instrument_catalog)
        }
        Ok(Route::Sessions(query)) => sessions(head, query, view),
        Ok(Route::Health) => health(head, view),
        Ok(Route::Alerts(query)) => alerts(head, query, view),
        Ok(Route::Agent(query)) => agent_turns(head, query, session_root),
        Ok(Route::AgentTranscript(query)) => {
            transcript::agent_transcript(head, query, session_root, settings)
        }
        Ok(
            route @ (Route::Decisions
            | Route::Progress
            | Route::Qualification
            | Route::Scoreboard(_)),
        ) => progress::read(head, route, session_root, view),
        Ok(Route::Research) => research::research(head, session_root),
        Ok(Route::ResearchFiles(query)) => research::research_files(head, query, session_root),
        Ok(Route::Selection(query)) => selection::selection(head, query, session_root),
        Ok(Route::Series(query)) => {
            let source = if query
                .get("instrument")
                .is_some_and(|id| id.starts_with("NSE_INDEX|"))
            {
                ctx.index_features.as_ref().or(features)
            } else {
                features
            };
            series(head, query, view, settings, source, equity, archive)
        }
        Ok(Route::Events(query)) => poll_source(head, query, EventSource::Global, settings),
        Ok(_) => error("404 Not Found", "route_not_found"),
        Err("method_not_allowed") => error("405 Method Not Allowed", "method_not_allowed"),
        Err(reason) => error("400 Bad Request", reason),
    }
}

#[derive(Clone)]
pub(super) struct CachedReply {
    etag: String,
    json: Vec<u8>,
    gz: Option<Vec<u8>>,
}

impl CachedReply {
    pub(super) fn from_value(body: serde_json::Value) -> Self {
        let body = crate::transcript::redact(&body);
        let json = body.to_string().into_bytes();
        let etag = format!("\"{}\"", &digest(&json)[..16]);
        let gz = (json.len() >= 1024).then(|| super::gzip(&json, 1));
        Self { etag, json, gz }
    }

    pub(super) fn respond(&self, head: &str) -> Response {
        let matched = values(head, "if-none-match") == [self.etag.as_str()];
        if matched {
            let mut reply = response("304 Not Modified", "application/json", "");
            reply.cache = Cow::Borrowed("private, no-cache");
            reply.etag = Some(self.etag.clone());
            reply.vary = true;
            return reply;
        }
        let (body, encoding) = if let Some(gz) = &self.gz
            && super::accepts_gzip(head)
        {
            (gz.clone(), Some("gzip"))
        } else {
            (self.json.clone(), None)
        };
        let mut reply = response("200 OK", "application/json", body);
        reply.cache = Cow::Borrowed("private, no-cache");
        reply.etag = Some(self.etag.clone());
        if let Some(enc) = encoding {
            reply.encoding = Some(enc);
        }
        reply.vary = true;
        reply
    }
}

pub(super) fn file_stamp(path: &Path) -> Option<(u64, u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((meta.ino(), meta.len(), mtime_ns))
}

fn json_reply(head: &str, body: serde_json::Value) -> Response {
    let body = crate::transcript::redact(&body);
    let text = body.to_string();
    let etag = format!("\"{}\"", &digest(text.as_bytes())[..16]);
    tagged_reply(head, text, etag)
}
/// Like [`json_reply`], but the ETag covers `content`: the body without the
/// fields a repeat read may move while it means the same thing.
fn content_reply(head: &str, body: serde_json::Value, content: &serde_json::Value) -> Response {
    let text = crate::transcript::redact(&body).to_string();
    let etag = format!("\"{}\"", &digest(content.to_string().as_bytes())[..16]);
    tagged_reply(head, text, etag)
}
fn tagged_reply(head: &str, text: String, etag: String) -> Response {
    let matched = values(head, "if-none-match") == [etag.as_str()];
    if matched {
        let mut reply = response("304 Not Modified", "application/json", "");
        reply.cache = Cow::Borrowed("private, no-cache");
        reply.etag = Some(etag);
        reply.vary = true;
        return reply;
    }
    let (body, encoding) = if text.len() >= 1024 && super::accepts_gzip(head) {
        (super::gzip(text.as_bytes(), 1), Some("gzip"))
    } else {
        (text.into_bytes(), None)
    };
    let mut reply = response("200 OK", "application/json", body);
    reply.cache = Cow::Borrowed("private, no-cache");
    reply.etag = Some(etag);
    if let Some(enc) = encoding {
        reply.encoding = Some(enc);
    }
    reply.vary = true;
    reply
}
/// Order authority is explicit: paper mode executes against the deterministic
/// paper ledger, so it is reported as `paper`. A live order path is not
/// implemented here and stays unknown instead of implying a live broker (#24).
fn order_authority(live: bool) -> serde_json::Value {
    if live {
        serde_json::Value::Null
    } else {
        serde_json::json!("paper")
    }
}
fn envelope(view: &serde_json::Value) -> serde_json::Value {
    let live = LIVE_ENABLED || view["live_enabled"].as_bool().unwrap_or(false);
    let account = view["account"].as_str().unwrap_or("");
    let session = view["authorized_session"].as_str().unwrap_or("");
    serde_json::json!({
        "v":1,
        "mode":if live {"live"} else {"paper"},
        "paper_only":view["paper_only"].as_bool().unwrap_or(!live),
        "live_enabled":live,
        "account":account,
        "broker":{"data":"upstox","orders":order_authority(live)},
        "session":session,
        "binding":format!("upstox|{account}|{session}"),
        "as_of_ms":view["as_of_ms"],
        "execution_authority":false
    })
}
fn unavailable(mut body: serde_json::Value, reason: &str) -> serde_json::Value {
    body["unavailable"] = serde_json::json!(true);
    body["reason"] = serde_json::json!(reason);
    body
}

fn page_limit(
    query: &router::Query,
    key: &str,
    default: usize,
    max: usize,
) -> std::result::Result<usize, &'static str> {
    match query.get(key) {
        None => Ok(default),
        Some(value) if value.len() <= 6 && value.bytes().all(|b| b.is_ascii_digit()) => value
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=max).contains(n))
            .ok_or("page_limit_invalid"),
        Some(_) => Err("page_limit_invalid"),
    }
}
fn page_offset(query: &router::Query, key: &str) -> std::result::Result<usize, &'static str> {
    match query.get(key) {
        None => Ok(0),
        Some(value) if value.len() <= 12 && value.bytes().all(|b| b.is_ascii_digit()) => {
            value.parse::<usize>().map_err(|_| "page_cursor_invalid")
        }
        Some(_) => Err("page_cursor_invalid"),
    }
}
