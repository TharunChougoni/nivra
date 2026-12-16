//! `GET /api/v1/agent/transcript`: one pi lane as a chat. Each pi session
//! file under `model/agent/pi/<lane>/` is read through the journal cache,
//! parsed once into [`Line`] values and folded into exchanges (one brief and
//! the reply it drew). Read only; nothing here can place or change an order.
use super::journal::{self, Journal, Project};
use super::*;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Bounded server-side cache of folded, redacted, pre-gzipped transcript
/// responses so unchanged reads return 304 in <1 ms and reloads skip re-folding
/// and re-compressing megabytes of session JSONL.
const MAX_TRANSCRIPT_CACHE: usize = 8;
/// Total retained plain and gzipped response bytes across cached transcripts.
const MAX_TRANSCRIPT_CACHE_BYTES: usize = 12 * 1024 * 1024;

type FileMetaStamp = Option<(u64, u64, u64, i64, i64)>;

#[derive(Clone, PartialEq, Eq)]
struct TranscriptCacheKey {
    lane: String,
    limit: usize,
    offset: usize,
    text_cap: usize,
    args_cap: usize,
    max_bytes: usize,
    gzip_min_bytes: usize,
    older_files: bool,
    files: Vec<(PathBuf, FileMetaStamp)>,
}

struct CachedTranscript {
    key: TranscriptCacheKey,
    etag: String,
    plain: Arc<[u8]>,
    gz: Option<Arc<[u8]>>,
}

static TRANSCRIPT_CACHE: Mutex<VecDeque<CachedTranscript>> = Mutex::new(VecDeque::new());

fn file_meta_stamp(path: &Path) -> FileMetaStamp {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| {
            (
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
            )
        })
}

fn reply_from_cached(head: &str, entry: &CachedTranscript) -> Response {
    let matched = values(head, "if-none-match") == [entry.etag.as_str()];
    let mut reply = response(
        if matched {
            "304 Not Modified"
        } else {
            "200 OK"
        },
        "application/json",
        "",
    );
    reply.cache = Cow::Borrowed("private, no-cache");
    reply.etag = Some(entry.etag.clone());
    reply.vary = true;
    if !matched {
        if let Some(gz) = entry
            .gz
            .as_ref()
            .filter(|_| super::super::accepts_gzip(head))
        {
            reply.body = gz.to_vec();
            reply.encoding = Some("gzip");
        } else {
            reply.body = entry.plain.to_vec();
        }
    }
    reply
}

fn cached_bytes(entry: &CachedTranscript) -> usize {
    entry.plain.len() + entry.gz.as_ref().map_or(0, |gz| gz.len())
}

fn insert_transcript(
    cache: &mut VecDeque<CachedTranscript>,
    entry: CachedTranscript,
    max_entries: usize,
    max_bytes: usize,
) {
    let entry_bytes = cached_bytes(&entry);
    cache.retain(|existing| existing.key != entry.key);
    if entry_bytes > max_bytes {
        return;
    }
    let mut total: usize = cache.iter().map(cached_bytes).sum();
    while !cache.is_empty()
        && (cache.len() >= max_entries || total.saturating_add(entry_bytes) > max_bytes)
    {
        let Some(evicted) = cache.pop_front() else {
            break;
        };
        total = total.saturating_sub(cached_bytes(&evicted));
    }
    cache.push_back(entry);
}

fn lookup_cached(
    cache: &mut VecDeque<CachedTranscript>,
    key: &TranscriptCacheKey,
    head: &str,
) -> Option<Response> {
    let position = cache.iter().position(|entry| entry.key == *key)?;
    let entry = cache.remove(position)?;
    let reply = reply_from_cached(head, &entry);
    cache.push_back(entry);
    Some(reply)
}

/// Newest session files read per lane.
const MAX_FILES: usize = 8;
/// Newest nightly archive directories scanned per autonomous folder.
const MAX_SCAN_DIRS: usize = 8;
/// Minimum newest night-plan files retained on the research lane even when
/// many goal or book session files exist.
const MIN_PLAN_FILES: usize = 4;
/// Newest bytes held per session file.
const FILE_WINDOW_BYTES: u64 = 4 * 1024 * 1024;
/// A turn row is stamped this long, at most, before its user message. Cold
/// session startup or model switches can take several seconds before pi stamps
/// the user message.
const TURN_LEAD_MS: i64 = 60_000;

static NULL: Value = Value::Null;

/// Keeps the named fields of `from`, in the order given.
fn pick(from: &mut Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| from.remove(*key).map(|value| ((*key).to_owned(), value)))
        .collect()
}

/// Reduces one pi session line to what the transcript shows: the system
/// message, usage, signatures and paths are dropped before the line is held.
/// Anything else becomes null and parses as [`Line::Ignored`].
fn project_line(line: Value) -> Value {
    let Value::Object(mut line) = line else {
        return Value::Null;
    };
    let kind = line.get("type").and_then(Value::as_str).unwrap_or("");
    let kept = match kind {
        "session" => pick(&mut line, &["type", "id", "timestamp"]),
        "model_change" => pick(&mut line, &["type", "provider", "modelId"]),
        "thinking_level_change" => pick(&mut line, &["type", "thinkingLevel"]),
        "compaction" => pick(&mut line, &["type"]),
        "message" => {
            let mut kept = pick(&mut line, &["type", "timestamp"]);
            let Some(Value::Object(mut message)) = line.remove("message") else {
                return Value::Null;
            };
            if !matches!(
                message.get("role").and_then(Value::as_str),
                Some("user" | "assistant" | "toolResult")
            ) {
                return Value::Null;
            }
            let mut message_kept = pick(
                &mut message,
                &[
                    "role",
                    "timestamp",
                    "stopReason",
                    "errorMessage",
                    "toolCallId",
                    "isError",
                    "durationMs",
                ],
            );
            if let Some(content) = message.remove("content") {
                message_kept.insert("content".to_owned(), strip_signatures(content));
            }
            kept.insert("message".to_owned(), Value::Object(message_kept));
            kept
        }
        _ => return Value::Null,
    };
    Value::Object(kept)
}

fn strip_signatures(content: Value) -> Value {
    let Value::Array(blocks) = content else {
        return content;
    };
    Value::Array(
        blocks
            .into_iter()
            .map(|block| match block {
                Value::Object(mut block) => Value::Object(pick(
                    &mut block,
                    &["type", "text", "thinking", "id", "name", "arguments"],
                )),
                other => other,
            })
            .collect(),
    )
}

/// One tool call the model made and, once it arrived, its result.
struct Tool<'a> {
    id: &'a str,
    name: &'a str,
    args: &'a Value,
    outcome: Option<Outcome<'a>>,
}

struct Outcome<'a> {
    text: Cow<'a, str>,
    is_error: bool,
    duration_ms: Option<u64>,
}

enum Item<'a> {
    Thinking(&'a str),
    Text(&'a str),
    Tool(Tool<'a>),
    Error(&'a str),
    Note(&'static str),
}

/// One projected session line, typed at the boundary.
enum Line<'a> {
    Session {
        id: Option<&'a str>,
        started_ms: Option<i64>,
    },
    ModelChange {
        provider: Option<&'a str>,
        model: Option<&'a str>,
    },
    ThinkingChange(Option<&'a str>),
    Compaction,
    User {
        at_ms: i64,
        text: Cow<'a, str>,
    },
    Assistant {
        at_ms: i64,
        items: Vec<Item<'a>>,
        /// The model stopped for a reason other than asking for tools.
        finished: bool,
    },
    ToolResult {
        at_ms: i64,
        call_id: &'a str,
        outcome: Outcome<'a>,
    },
    Ignored,
}

fn rfc3339_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The text blocks of a message body, which pi writes as a string or an array.
fn text_of(content: &Value) -> Cow<'_, str> {
    let Some(blocks) = content.as_array() else {
        return Cow::Borrowed(content.as_str().unwrap_or(""));
    };
    let mut texts = blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str());
    match (texts.next(), texts.next()) {
        (None, _) => Cow::Borrowed(""),
        (Some(only), None) => Cow::Borrowed(only),
        (Some(first), Some(second)) => {
            let mut joined = format!("{first}\n{second}");
            for text in texts {
                joined.push('\n');
                joined.push_str(text);
            }
            Cow::Owned(joined)
        }
    }
}

fn assistant_items(content: &Value) -> Vec<Item<'_>> {
    if let Some(text) = content.as_str() {
        return vec![Item::Text(text)];
    }
    let mut items = Vec::new();
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("thinking") => items.extend(
                block["thinking"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(Item::Thinking),
            ),
            Some("text") => items.extend(
                block["text"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .map(Item::Text),
            ),
            Some("toolCall") => {
                if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                    items.push(Item::Tool(Tool {
                        id,
                        name,
                        args: block.get("arguments").unwrap_or(&NULL),
                        outcome: None,
                    }));
                }
            }
            _ => {}
        }
    }
    items
}

impl<'a> Line<'a> {
    fn parse(row: &'a Value) -> Self {
        match row["type"].as_str() {
            Some("session") => Line::Session {
                id: row["id"].as_str(),
                started_ms: row["timestamp"].as_str().and_then(rfc3339_ms),
            },
            Some("model_change") => Line::ModelChange {
                provider: row["provider"].as_str(),
                model: row["modelId"].as_str(),
            },
            Some("thinking_level_change") => Line::ThinkingChange(row["thinkingLevel"].as_str()),
            Some("compaction") => Line::Compaction,
            Some("message") => Self::parse_message(row),
            _ => Line::Ignored,
        }
    }

    fn parse_message(row: &'a Value) -> Self {
        let message = &row["message"];
        let at_ms = message["timestamp"]
            .as_i64()
            .or_else(|| row["timestamp"].as_str().and_then(rfc3339_ms))
            .unwrap_or(0);
        match message["role"].as_str() {
            Some("user") => Line::User {
                at_ms,
                text: text_of(&message["content"]),
            },
            Some("assistant") => {
                let mut items = assistant_items(&message["content"]);
                items.extend(
                    message["errorMessage"]
                        .as_str()
                        .filter(|text| !text.is_empty())
                        .map(Item::Error),
                );
                Line::Assistant {
                    at_ms,
                    items,
                    finished: message["stopReason"].as_str() != Some("toolUse"),
                }
            }
            Some("toolResult") => match message["toolCallId"].as_str() {
                Some(call_id) => Line::ToolResult {
                    at_ms,
                    call_id,
                    outcome: Outcome {
                        text: text_of(&message["content"]),
                        is_error: message["isError"].as_bool().unwrap_or(false),
                        duration_ms: message["durationMs"].as_u64(),
                    },
                },
                None => Line::Ignored,
            },
            _ => Line::Ignored,
        }
    }
}

/// One pi session file.
struct Session<'a> {
    file: &'a str,
    id: &'a str,
    started_ms: Option<i64>,
    provider: Option<&'a str>,
    model: Option<&'a str>,
    thinking: Option<&'a str>,
}

impl<'a> Session<'a> {
    /// A file without its header line (an older window) is named
    /// `<timestamp>_<id>.jsonl`.
    fn new(file: &'a str) -> Self {
        let id = file
            .strip_suffix(".jsonl")
            .and_then(|stem| stem.rsplit_once('_'))
            .map_or(file, |(_, id)| id);
        Self {
            file,
            id,
            started_ms: None,
            provider: None,
            model: None,
            thinking: None,
        }
    }
}

/// One brief and the model's reply to it.
struct Exchange<'a> {
    session: usize,
    at_ms: i64,
    ended_ms: Option<i64>,
    complete: bool,
    brief: Cow<'a, str>,
    items: Vec<Item<'a>>,
}

/// Folds ordered lines, oldest first, into sessions and exchanges.
#[derive(Default)]
struct Folder<'a> {
    sessions: Vec<Session<'a>>,
    exchanges: Vec<Exchange<'a>>,
    /// The last exchange still takes replies.
    open: bool,
    /// Tool call id to its item index in the open exchange.
    calls: HashMap<&'a str, usize>,
}

impl<'a> Folder<'a> {
    fn start_file(&mut self, file: &'a str) {
        self.sessions.push(Session::new(file));
        self.open = false;
        self.calls.clear();
    }

    fn push(&mut self, line: Line<'a>) {
        let Some(session) = self.sessions.last_mut() else {
            return;
        };
        let exchange = if self.open {
            self.exchanges.last_mut()
        } else {
            None
        };
        match line {
            Line::Session { id, started_ms } => {
                session.id = id.unwrap_or(session.id);
                session.started_ms = started_ms;
            }
            Line::ModelChange { provider, model } => {
                session.provider = provider;
                session.model = model;
            }
            Line::ThinkingChange(level) => session.thinking = level,
            Line::Compaction => {
                if let Some(exchange) = exchange {
                    exchange.items.push(Item::Note("context compacted"));
                }
            }
            Line::User { at_ms, text } => {
                self.exchanges.push(Exchange {
                    session: self.sessions.len() - 1,
                    at_ms,
                    ended_ms: None,
                    complete: false,
                    brief: text,
                    items: Vec::new(),
                });
                self.open = true;
                self.calls.clear();
            }
            Line::Assistant {
                at_ms,
                items,
                finished,
            } => {
                let Some(exchange) = exchange else { return };
                for item in items {
                    if let Item::Tool(tool) = &item {
                        self.calls.insert(tool.id, exchange.items.len());
                    }
                    exchange.items.push(item);
                }
                exchange.ended_ms = Some(at_ms);
                exchange.complete |= finished;
            }
            Line::ToolResult {
                at_ms,
                call_id,
                outcome,
            } => {
                let Some(exchange) = exchange else { return };
                let slot = self
                    .calls
                    .get(call_id)
                    .and_then(|index| exchange.items.get_mut(*index));
                if let Some(Item::Tool(tool)) = slot {
                    tool.outcome = Some(outcome);
                    exchange.ended_ms = Some(at_ms);
                }
            }
            Line::Ignored => {}
        }
    }
}

/// The longest prefix of `text` within `max` bytes that ends on a char boundary.
fn clip(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    (&text[..text.floor_char_boundary(max)], true)
}

struct Caps {
    text: usize,
    args: usize,
}

impl Caps {
    fn text(&self, text: &str) -> Value {
        let (text, truncated) = clip(text, self.text);
        json!({"text":text,"truncated":truncated})
    }

    /// Tool arguments as compact JSON text. A string value that holds JSON is
    /// parsed and compacted; any other string is shown as written.
    fn args(&self, args: &Value) -> Value {
        let rendered = match args {
            Value::String(raw) => serde_json::from_str::<Value>(raw)
                .map_or_else(|_| raw.clone(), |parsed| parsed.to_string()),
            other => other.to_string(),
        };
        let (text, truncated) = clip(&rendered, self.args);
        json!({"text":text,"truncated":truncated})
    }

    fn item(&self, item: &Item<'_>) -> Value {
        match item {
            Item::Thinking(text) => {
                let mut body = self.text(text);
                body["kind"] = json!("thinking");
                body
            }
            Item::Text(text) => {
                let mut body = self.text(text);
                body["kind"] = json!("text");
                body
            }
            Item::Error(text) => {
                let mut body = self.text(text);
                body["kind"] = json!("error");
                body
            }
            Item::Note(text) => json!({"kind":"note","text":text}),
            Item::Tool(tool) => json!({
                "kind":"tool","id":tool.id,"name":tool.name,"args":self.args(tool.args),
                "result":tool.outcome.as_ref().map(|outcome| self.text(&outcome.text)),
                "is_error":tool.outcome.as_ref().map(|outcome| outcome.is_error),
                "duration_ms":tool.outcome.as_ref().and_then(|outcome| outcome.duration_ms)
            }),
        }
    }

    /// One exchange bounded to `budget` serialized bytes. The fixed envelope
    /// is measured first; trailing items are then added only while they fit,
    /// so one huge session line cannot blow up response memory.
    fn bounded_exchange(
        &self,
        exchange: &Exchange<'_>,
        id: &str,
        turn: Option<&Value>,
        budget: usize,
    ) -> Option<(Value, usize)> {
        if budget == 0 {
            return None;
        }
        let build = |items: Vec<Value>| {
            let mut brief = self.text(&exchange.brief);
            brief["bytes"] = json!(exchange.brief.len());
            json!({
                "session":id,"at_ms":exchange.at_ms,"ended_ms":exchange.ended_ms,
                "complete":exchange.complete,"brief":brief,
                "items":items,"turn":turn
            })
        };
        let base_len = serde_json::to_vec(&build(Vec::new())).ok()?.len();
        if base_len > budget {
            return None;
        }
        let remaining = budget - base_len;
        let mut items = Vec::new();
        let mut items_len = 0usize;
        for item in &exchange.items {
            let value = self.item(item);
            let len = serde_json::to_vec(&value).ok()?.len();
            let added = if items.is_empty() { len } else { len + 1 };
            if items_len + added > remaining {
                break;
            }
            items_len += added;
            items.push(value);
        }
        let size = base_len + items_len;
        Some((build(items), size))
    }
}

/// The latest turn row of `lane` stamped within [`TURN_LEAD_MS`] before
/// `at_ms`, preferring a turn whose recorded `session_file` matches `file`.
fn turn_for<'t>(turns: &[&'t Value], file: &str, at_ms: i64) -> Option<&'t Value> {
    let window = at_ms - TURN_LEAD_MS..=at_ms;
    let pick = |require_file: bool| {
        turns
            .iter()
            .filter(|turn| !require_file || turn["artifact"]["session_file"].as_str() == Some(file))
            .filter_map(|turn| Some((turn["at_ms"].as_i64()?, *turn)))
            .filter(|(turn_ms, _)| window.contains(turn_ms))
            .max_by_key(|(turn_ms, _)| *turn_ms)
            .map(|(_, turn)| turn)
    };
    pick(true).or_else(|| pick(false))
}

fn lane_is_valid(lane: &str) -> bool {
    let mut chars = lane.bytes();
    lane.len() <= 32
        && chars.next().is_some_and(|b| b.is_ascii_lowercase())
        && chars.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn bounded(
    query: &router::Query,
    key: &str,
    range: std::ops::RangeInclusive<usize>,
    default: usize,
    reason: &'static str,
) -> std::result::Result<usize, &'static str> {
    match query.get(key) {
        None => Ok(default),
        Some(value) if value.len() <= 6 && value.bytes().all(|b| b.is_ascii_digit()) => value
            .parse()
            .ok()
            .filter(|n| range.contains(n))
            .ok_or(reason),
        Some(_) => Err(reason),
    }
}

/// One discovered session file with its last-modified time and folder tag.
struct SessionFile {
    name: String,
    path: PathBuf,
    mtime: (i64, i64),
    is_plan: bool,
}

/// Names and paths of regular `*.jsonl` files directly in `dir`. Symlinks,
/// directories and other names are skipped. A missing directory has none.
fn collect_jsonl(dir: &Path, is_plan: bool, out: &mut Vec<SessionFile>) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(std::io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Ok(name) = entry.file_name().into_string()
            && name.ends_with(".jsonl")
        {
            let path = entry.path();
            let mtime = entry
                .metadata()
                .map(|m| (m.mtime(), m.mtime_nsec()))
                .unwrap_or((0, 0));
            out.push(SessionFile {
                name,
                path,
                mtime,
                is_plan,
            });
        }
    }
    Ok(())
}

/// Names and paths of the newest [`MAX_FILES`] regular `*.jsonl` files for
/// `lane`, ordered by modification time (oldest first), across both the book's
/// `model/agent/pi/<lane>/` and the autonomous research loop's
/// `<sessions_root>/research/pi/<folder>/<night>/`, and whether older ones were
/// left out. The research lane always retains its newest night-plan sessions
/// beside goal sessions so planner runs are never evicted or misordered when a
/// session file is reused across replans or midnight boundaries.
fn session_files(root: &Path, lane: &str) -> std::io::Result<(Vec<(String, PathBuf)>, bool)> {
    use std::os::unix::fs::MetadataExt;
    let mut found = Vec::new();
    let book_dir = root.join("model").join("agent").join("pi").join(lane);
    collect_jsonl(&book_dir, false, &mut found)?;
    let folders: &[&str] = if lane == "research" {
        &["research", "plan"]
    } else {
        &[lane]
    };
    let mut skipped_dirs = false;
    if let Some(sessions_root) = root.parent() {
        for &folder in folders {
            let research_lane = sessions_root.join("research").join("pi").join(folder);
            if let Ok(meta) = std::fs::symlink_metadata(&research_lane)
                && meta.is_dir()
            {
                let mut dirs = Vec::new();
                for entry in std::fs::read_dir(&research_lane)? {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        let mtime = entry
                            .metadata()
                            .map(|m| (m.mtime(), m.mtime_nsec()))
                            .unwrap_or((0, 0));
                        dirs.push((entry.file_name(), mtime, entry.path()));
                    }
                }
                // Night directories are dated. Scan only the newest ones so
                // an unbounded archive never turns into an unbounded walk.
                dirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                if dirs.len() > MAX_SCAN_DIRS {
                    skipped_dirs = true;
                }
                dirs.truncate(MAX_SCAN_DIRS);
                for (_, _, path) in dirs {
                    collect_jsonl(&path, folder == "plan", &mut found)?;
                }
            }
        }
    }
    // Sort by (mtime, filename, path) so actively appended files stay newest
    // even when their creation filename is older.
    found.sort_by(|a, b| {
        a.mtime
            .cmp(&b.mtime)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    let older = found.len() > MAX_FILES || skipped_dirs;
    let kept = if found.len() <= MAX_FILES {
        found
    } else {
        let split = found.len() - MAX_FILES;
        let tail = found.split_off(split);
        let plan_in_tail = tail.iter().filter(|f| f.is_plan).count();
        if lane == "research" && plan_in_tail < MIN_PLAN_FILES {
            let needed = MIN_PLAN_FILES - plan_in_tail;
            let extra_plans: Vec<SessionFile> = found
                .into_iter()
                .filter(|f| f.is_plan)
                .rev()
                .take(needed)
                .collect();
            let mut merged = tail;
            merged.extend(extra_plans);
            merged.sort_by(|a, b| {
                a.mtime
                    .cmp(&b.mtime)
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| a.path.cmp(&b.path))
            });
            merged
        } else {
            tail
        }
    };
    Ok((kept.into_iter().map(|f| (f.name, f.path)).collect(), older))
}

pub(crate) fn agent_transcript(
    head: &str,
    query: router::Query,
    root: Option<&Path>,
    settings: &DashboardSettings,
) -> Response {
    let Some(root) = root else {
        return error("503 Service Unavailable", "session_unavailable");
    };
    let lane = match query.get("lane") {
        Some(lane) if lane_is_valid(lane) => lane,
        _ => return error("400 Bad Request", "transcript_lane_invalid"),
    };
    let limit = match bounded(&query, "limit", 1..=50, 20, "transcript_limit_invalid") {
        Ok(limit) => limit,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let offset = match bounded(
        &query,
        "cursor",
        0..=100_000,
        0,
        "transcript_cursor_invalid",
    ) {
        Ok(offset) => offset,
        Err(reason) => return error("400 Bad Request", reason),
    };
    let unavailable = || error("503 Service Unavailable", "agent_transcript_unavailable");
    let agent = root.join("model").join("agent");
    let Ok((session_entries, older_files)) = session_files(root, lane) else {
        return unavailable();
    };
    let mut files: Vec<(PathBuf, Project, u64)> = session_entries
        .iter()
        .map(|(_, path)| (path.clone(), project_line as Project, FILE_WINDOW_BYTES))
        .collect();
    files.push((
        agent.join(AGENT_FILES[0]),
        agent_turn_row as Project,
        AGENT_JOURNAL_MAX_BYTES,
    ));
    let caps = Caps {
        text: settings.transcript_text_max_bytes,
        args: settings.transcript_args_max_bytes,
    };
    let cache_key = TranscriptCacheKey {
        lane: lane.to_owned(),
        limit,
        offset,
        text_cap: caps.text,
        args_cap: caps.args,
        max_bytes: settings.transcript_max_bytes,
        gzip_min_bytes: settings.gzip_min_bytes,
        older_files,
        files: files
            .iter()
            .map(|(path, _, _)| (path.clone(), file_meta_stamp(path)))
            .collect(),
    };
    if let Ok(mut cache) = TRANSCRIPT_CACHE.lock()
        && let Some(reply) = lookup_cached(&mut cache, &cache_key, head)
    {
        return reply;
    }
    let max_bytes = settings.transcript_max_bytes;
    let read = journal::with_journal_list(&files, |held: &[&Journal]| {
        let (turns, sessions) = held.split_last().expect("the turn journal is last");
        let mut folder = Folder::default();
        for ((name, _), journal) in session_entries.iter().zip(sessions) {
            folder.start_file(name);
            for row in journal.rows() {
                folder.push(Line::parse(row));
            }
        }
        // Interleaved session files (book after-close, night plan, goal turns,
        // replans) must appear in actual exchange timestamp order rather than
        // file creation order.
        folder.exchanges.sort_by_key(|exchange| exchange.at_ms);
        let lane_turns: Vec<&Value> = turns.rows().filter(|turn| turn["lane"] == lane).collect();
        let total = folder.exchanges.len();
        let wanted = total.saturating_sub(offset).min(limit);
        let truncated_journals =
            older_files || sessions.iter().any(|journal| journal.not_loaded > 0);
        let sessions_json: Vec<Value> = folder
            .sessions
            .iter()
            .map(|s| {
                json!({
                    "id":s.id,"file":s.file,"started_ms":s.started_ms,
                    "provider":s.provider,"model":s.model,"thinking":s.thinking
                })
            })
            .collect();
        let envelope_bytes = serde_json::to_vec(&json!({
            "v":1,"lane":lane,"sessions":sessions_json.clone(),
            "exchanges":[],"total":total,"next":null,
            "truncated":truncated_journals,"execution_authorized":false
        }))
        .map_or(16 * 1024, |bytes| bytes.len());
        let mut budget = max_bytes.saturating_sub(envelope_bytes.saturating_add(256));
        loop {
            let mut page: Vec<Value> = Vec::new();
            let mut used = 0usize;
            let mut byte_truncated = false;
            if wanted > 0 && budget > 0 {
                for exchange in folder.exchanges.iter().rev().skip(offset).take(wanted) {
                    let session = &folder.sessions[exchange.session];
                    let turn = turn_for(&lane_turns, session.file, exchange.at_ms);
                    let remaining = budget.saturating_sub(used);
                    let Some((value, size)) =
                        caps.bounded_exchange(exchange, session.id, turn, remaining)
                    else {
                        byte_truncated = true;
                        break;
                    };
                    used += size;
                    page.push(value);
                }
            }
            let next = (offset + page.len() < total).then(|| (offset + page.len()).to_string());
            let truncated = truncated_journals || byte_truncated || page.len() < wanted;
            let body = json!({
                "v":1,"lane":lane,"sessions":sessions_json.clone(),
                "exchanges":page,"total":total,"next":next,
                "truncated":truncated,"execution_authorized":false
            });
            let plain = crate::transcript::redact(&body).to_string().into_bytes();
            if plain.len() <= max_bytes || page.is_empty() {
                return plain;
            }
            let excess = plain.len() - max_bytes;
            budget = budget.saturating_sub(excess.saturating_add(1024));
        }
    });
    match read {
        Ok(plain) => {
            let etag = format!("\"{}\"", &digest(&plain)[..16]);
            let gz = (plain.len() > settings.gzip_min_bytes)
                .then(|| Arc::from(super::super::gzip(&plain, 1)));
            let entry = CachedTranscript {
                key: cache_key,
                etag,
                plain: Arc::from(plain),
                gz,
            };
            let reply = reply_from_cached(head, &entry);
            if let Ok(mut cache) = TRANSCRIPT_CACHE.lock() {
                insert_transcript(
                    &mut cache,
                    entry,
                    MAX_TRANSCRIPT_CACHE,
                    MAX_TRANSCRIPT_CACHE_BYTES,
                );
            }
            reply
        }
        Err(_) => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(lane: &str) -> TranscriptCacheKey {
        TranscriptCacheKey {
            lane: lane.to_owned(),
            limit: 20,
            offset: 0,
            text_cap: 1024,
            args_cap: 256,
            max_bytes: 65_536,
            gzip_min_bytes: 1024,
            older_files: false,
            files: Vec::new(),
        }
    }

    fn entry(lane: &str, plain: usize, gz: usize) -> CachedTranscript {
        CachedTranscript {
            key: key(lane),
            etag: format!("\"{lane}\""),
            plain: Arc::from(vec![b'p'; plain]),
            gz: (gz > 0).then(|| Arc::from(vec![b'g'; gz])),
        }
    }

    #[test]
    fn transcript_cache_evicts_over_byte_budget_and_reuses_lru() {
        let mut cache = VecDeque::new();
        insert_transcript(&mut cache, entry("a", 400, 100), 8, 1_000);
        insert_transcript(&mut cache, entry("b", 400, 100), 8, 1_000);
        assert_eq!(cache.len(), 2);
        insert_transcript(&mut cache, entry("c", 400, 100), 8, 1_000);
        assert_eq!(cache.len(), 2);
        assert!(cache.iter().all(|cached| cached.key.lane != "a"));
        assert!(cache.iter().map(cached_bytes).sum::<usize>() <= 1_000);

        let head = "GET / HTTP/1.1\r\nIf-None-Match: \"b\"\r\n";
        let reply = lookup_cached(&mut cache, &key("b"), head).expect("cached reply");
        assert_eq!(reply.code, "304 Not Modified");
        assert_eq!(cache.back().unwrap().key.lane, "b");
        insert_transcript(&mut cache, entry("b", 300, 0), 8, 1_000);
        assert_eq!(
            cache.iter().filter(|cached| cached.key.lane == "b").count(),
            1
        );
    }

    #[test]
    fn transcript_enforces_max_bytes_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("2026-10-29");
        let dir = root.join("model/agent/pi/research");
        std::fs::create_dir_all(&dir).unwrap();
        let big = "x".repeat(20_000);
        let mut body = String::new();
        for i in 0..20 {
            let ts = format!("2026-10-29T10:{i:02}:00.000Z");
            body.push_str(&format!(
                "{}\n",
                json!({"type":"session","version":3,"id":"big","timestamp":ts})
            ));
            body.push_str(&format!(
                "{}\n",
                json!({"type":"message","timestamp":ts,"message":{"role":"user","content":[{"type":"text","text":format!("Brief {i}: {big}")}]}})
            ));
            body.push_str(&format!(
                "{}\n",
                json!({"type":"message","timestamp":ts,"message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":big}]}})
            ));
        }
        std::fs::write(dir.join("2026-10-29T10-00-00-000Z_big.jsonl"), body).unwrap();
        let settings = DashboardSettings {
            transcript_max_bytes: 65_536,
            ..DashboardSettings::default()
        };
        let query = router::Query::parse("lane=research", &["lane", "limit", "cursor"]).unwrap();
        let reply = agent_transcript(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:8771\r\n",
            query,
            Some(&root),
            &settings,
        );
        assert_eq!(reply.code, "200 OK");
        assert!(
            reply.body.len() <= settings.transcript_max_bytes,
            "{} > {}",
            reply.body.len(),
            settings.transcript_max_bytes
        );
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["total"], 20);
        assert_eq!(body["truncated"], true);
        assert!(body["exchanges"].as_array().unwrap().len() < 20);
    }
}
