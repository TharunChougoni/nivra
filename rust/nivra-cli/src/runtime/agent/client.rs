//! One long-lived agent process, driven over its stdin/stdout.
use super::protocol::{
    Fallback, FromAgent, NativeTools, SessionRef, ToAgent, TurnStatus, Usage, VERSION,
};
use super::{AgentSettings, Lane, ModelSpec};
use crate::runtime::Result;
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an aborted turn may take to report before the agent is presumed hung.
const ABORT_GRACE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);
const MAX_LINE_BYTES: usize = 8_000_000;
const MAX_EVENTS: usize = 4_096;

/// Runs one bridged tool call for the turn in progress.
pub(crate) trait ToolHost: Send {
    fn call(
        &mut self,
        call_id: &str,
        name: &str,
        args: &Value,
    ) -> std::result::Result<Value, String>;
    /// The turn's usage so far, after each model request pi reports.
    fn usage(&mut self, _usage: &Usage) {}
}

pub(crate) struct TurnRequest {
    pub id: String,
    pub lane: Lane,
    pub session: SessionRef,
    pub model: ModelSpec,
    pub fallback: Option<ModelSpec>,
    pub trigger: Value,
    pub brief: Value,
    pub tools: Vec<Value>,
    pub native_tools: Option<NativeTools>,
    pub compact_at_tokens: Option<u64>,
}

/// What a turn may still spend: model requests and US dollars.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Allowance {
    pub calls: u64,
    pub cost_usd: f64,
    pub max_tool_calls: usize,
    pub timeout: Duration,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ToolCallRecord {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub error: Option<String>,
    pub duration_ms: u128,
    /// A pi coding tool the agent ran itself; `false` for a bridged Rust tool.
    pub native: bool,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TurnOutcome {
    pub id: String,
    pub lane: Lane,
    pub status: TurnStatus,
    pub error: Option<String>,
    pub text: String,
    pub usage: Usage,
    pub model: String,
    pub provider: String,
    pub session_file: Option<String>,
    pub prompt_sha256: String,
    pub fallback: Option<Fallback>,
    pub tool_calls: Vec<ToolCallRecord>,
    pub events: Vec<Value>,
    pub elapsed_ms: u128,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Ready {
    pub pi_version: String,
    pub node: String,
    pub pid: u32,
    pub startup_ms: u128,
}

/// What a turn produced before its result arrived, kept if the agent dies.
#[derive(Default)]
struct Partial {
    usage: Usage,
    events: Vec<Value>,
    tool_calls: Vec<ToolCallRecord>,
    fallback: Option<Fallback>,
}

impl Partial {
    /// Charge one model request pi reported: an assistant message or a
    /// compaction summary, so a crash before `turn_result` still pays for both.
    fn record(&mut self, event: &Value) -> bool {
        let charged = matches!(event["kind"].as_str(), Some("message" | "compaction_end"))
            && event["usage"].is_object();
        if charged {
            self.charge(&event["usage"]);
        }
        charged
    }
    /// Journal a pi coding tool the agent ran itself. Its output stays in the
    /// pi session file.
    fn record_native(&mut self, event: &Value) {
        if event["kind"] != "tool_end" || event["native"] != true {
            return;
        }
        let ok = event["is_error"] == false;
        self.tool_calls.push(ToolCallRecord {
            call_id: event["pi_call_id"].as_str().unwrap_or_default().to_owned(),
            name: event["name"].as_str().unwrap_or_default().to_owned(),
            ok,
            error: (!ok).then(|| "native_tool_failed".to_owned()),
            duration_ms: u128::from(event["duration_ms"].as_u64().unwrap_or(0)),
            native: true,
        });
    }
    /// Bridged calls served so far, which `max_tool_calls` bounds. Native calls
    /// are bounded by the turn's time, model calls and cost.
    fn bridged_calls(&self) -> usize {
        self.tool_calls.iter().filter(|call| !call.native).count()
    }
    /// Accept the agent's switch to the lane fallback only if it names this
    /// turn's primary and fallback and no tool call was served yet.
    fn switch(&mut self, request: &TurnRequest, event: &Value) -> bool {
        let Ok(fallback) = serde_json::from_value::<Fallback>(event.clone()) else {
            return false;
        };
        let accepted = self.fallback.is_none()
            && self.tool_calls.is_empty()
            && same(&request.model, &fallback.from)
            && request
                .fallback
                .as_ref()
                .is_some_and(|to| same(to, &fallback.to));
        if accepted {
            self.fallback = Some(fallback);
        }
        accepted
    }
    /// The model the turn ran on last.
    fn model<'a>(&'a self, request: &'a TurnRequest) -> (&'a str, &'a str) {
        match &self.fallback {
            Some(fallback) => (&fallback.to.provider, &fallback.to.id),
            None => (&request.model.provider, &request.model.id),
        }
    }
    fn charge(&mut self, usage: &Value) {
        let count = |field: &str| usage[field].as_u64().unwrap_or(0);
        self.usage.input += count("input");
        self.usage.output += count("output");
        self.usage.cache_read += count("cache_read");
        self.usage.cache_write += count("cache_write");
        self.usage.cost_usd += usage["cost_usd"].as_f64().unwrap_or(0.0);
        self.usage.calls += 1;
    }
}

/// The agent process with its reviewed environment. Nothing is inherited, so
/// no provider keys or cloud credentials reach pi unless the owner names them
/// in `pass_env`.
pub(crate) fn command(settings: &AgentSettings) -> Command {
    let mut command = Command::new(&settings.node);
    command.env_clear().env("HOME", &settings.agent_dir);
    for name in std::iter::once("PATH").chain(settings.pass_env.iter().map(String::as_str)) {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .arg(&settings.entry)
        .arg("--agent-dir")
        .arg(&settings.agent_dir);
    command
}

pub(crate) struct AgentClient {
    writer: Box<dyn Write + Send>,
    lines: Receiver<std::io::Result<String>>,
    child: Option<Child>,
    pub ready: Ready,
}

fn read_lines(reader: impl Read + Send + 'static) -> Receiver<std::io::Result<String>> {
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            match (&mut reader)
                .take(MAX_LINE_BYTES as u64 + 1)
                .read_line(&mut line)
            {
                Ok(0) => return,
                Ok(n) if n > MAX_LINE_BYTES => {
                    let _ = sender.send(Err(std::io::Error::other("agent_line_too_long")));
                    return;
                }
                Ok(_) => {
                    if sender.send(Ok(line)).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    return;
                }
            }
        }
    });
    receiver
}

fn abort_reason(
    deadline: Instant,
    spent: &Usage,
    partial: &Usage,
    allowance: Allowance,
    preempt: &dyn Fn() -> bool,
) -> Option<&'static str> {
    let calls = spent.calls.saturating_add(partial.calls);
    let cost_usd = spent.cost_usd + partial.cost_usd;
    if Instant::now() >= deadline {
        Some("agent_turn_timeout")
    } else if calls >= allowance.calls || cost_usd >= allowance.cost_usd {
        Some("agent_budget_exhausted")
    } else if preempt() {
        Some("agent_preempted")
    } else {
        None
    }
}

impl AgentClient {
    /// Start the agent process. `extra` adds arguments such as an offline `--fake` script.
    pub(crate) fn spawn(settings: &AgentSettings, extra: &[std::ffi::OsString]) -> Result<Self> {
        let started = Instant::now();
        let mut command = command(settings);
        if let Some(prompts) = &settings.prompts {
            command.arg("--prompts").arg(prompts);
        }
        let mut child = command
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|_| "agent_spawn_failed")?;
        let writer = child.stdin.take().ok_or("agent_spawn_failed")?;
        let reader = child.stdout.take().ok_or("agent_spawn_failed")?;
        Self::connect(reader, writer, Some(child), started)
    }

    /// Wait for the agent's `ready` line on an already connected stream.
    pub(crate) fn connect(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
        child: Option<Child>,
        started: Instant,
    ) -> Result<Self> {
        let lines = read_lines(reader);
        let mut client = Self {
            writer: Box::new(writer),
            lines,
            child,
            ready: Ready {
                pi_version: String::new(),
                node: String::new(),
                pid: 0,
                startup_ms: 0,
            },
        };
        match client.next(READY_TIMEOUT.saturating_sub(started.elapsed()))? {
            Some(FromAgent::Ready {
                pi_version,
                node,
                pid,
                ..
            }) => {
                client.ready = Ready {
                    pi_version,
                    node,
                    pid,
                    startup_ms: started.elapsed().as_millis(),
                };
                Ok(client)
            }
            Some(_) => Err("agent_protocol_invalid".into()),
            None => Err("agent_ready_timeout".into()),
        }
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn send(&mut self, message: &ToAgent<'_>) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .and_then(|()| self.writer.flush())
            .map_err(|_| "agent_exited".into())
    }

    /// The next message within `wait`; `None` when none arrived.
    fn next(&mut self, wait: Duration) -> Result<Option<FromAgent>> {
        match self.lines.recv_timeout(wait) {
            Ok(Ok(line)) => {
                let message: FromAgent =
                    serde_json::from_str(&line).map_err(|_| "agent_protocol_invalid")?;
                if message.version() != VERSION {
                    return Err("agent_protocol_version".into());
                }
                Ok(Some(message))
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => Err("agent_exited".into()),
            Err(RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    /// Run one turn to its result. `spent` is what the lane already used this
    /// session date; the turn is aborted as soon as pi's usage reports cross
    /// the allowance, and `preempt` aborts it for a higher-priority turn.
    pub(crate) fn run_turn(
        &mut self,
        request: &TurnRequest,
        host: &mut dyn ToolHost,
        spent: &Usage,
        allowance: Allowance,
        preempt: &dyn Fn() -> bool,
    ) -> Result<TurnOutcome> {
        if spent.calls >= allowance.calls || spent.cost_usd >= allowance.cost_usd {
            return Err("agent_budget_exhausted".into());
        }
        let started = Instant::now();
        let mut partial = Partial::default();
        match self.drive(
            request,
            host,
            spent,
            allowance,
            preempt,
            started,
            &mut partial,
        ) {
            Ok(outcome) => Ok(outcome),
            // The agent is gone or hung after the turn started: what pi already
            // reported is still charged, and the turn ends as an error.
            Err(error) => Ok(TurnOutcome {
                id: request.id.clone(),
                lane: request.lane,
                status: TurnStatus::Error,
                error: Some(error.to_string()),
                text: String::new(),
                model: partial.model(request).1.to_owned(),
                provider: partial.model(request).0.to_owned(),
                usage: partial.usage,
                session_file: None,
                prompt_sha256: String::new(),
                fallback: partial.fallback,
                tool_calls: partial.tool_calls,
                events: partial.events,
                elapsed_ms: started.elapsed().as_millis(),
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drive(
        &mut self,
        request: &TurnRequest,
        host: &mut dyn ToolHost,
        spent: &Usage,
        allowance: Allowance,
        preempt: &dyn Fn() -> bool,
        started: Instant,
        partial: &mut Partial,
    ) -> Result<TurnOutcome> {
        self.send(&ToAgent::Turn {
            v: VERSION,
            id: &request.id,
            lane: request.lane,
            session: &request.session,
            model: &request.model,
            fallback: request.fallback.as_ref(),
            trigger: &request.trigger,
            brief: &request.brief,
            tools: &request.tools,
            native_tools: request.native_tools.as_ref(),
            compact_at_tokens: request.compact_at_tokens,
        })?;
        let mut deadline = started + allowance.timeout;
        let mut aborted: Option<&'static str> = None;
        loop {
            if aborted.is_some() && Instant::now() >= deadline {
                return Err("agent_turn_unresponsive".into());
            }
            if aborted.is_none()
                && let Some(reason) =
                    abort_reason(deadline, spent, &partial.usage, allowance, preempt)
            {
                self.send(&ToAgent::Abort {
                    v: VERSION,
                    turn_id: &request.id,
                    reason,
                })?;
                aborted = Some(reason);
                deadline = Instant::now() + ABORT_GRACE;
            }
            let Some(message) = self.next(POLL)? else {
                continue;
            };
            match message {
                FromAgent::ToolCall {
                    turn_id,
                    call_id,
                    name,
                    args,
                    ..
                } if turn_id == request.id => {
                    let tool_started = Instant::now();
                    let mut aborted_during_call = false;
                    let result = if aborted.is_some() {
                        Err("agent_turn_aborted".to_owned())
                    } else if partial.bridged_calls() >= allowance.max_tool_calls {
                        Err("agent_tool_budget_exhausted".to_owned())
                    } else {
                        let host_ref: &mut dyn ToolHost = host;
                        let writer = &mut self.writer;
                        let mut abort_if_due = || -> Result<bool> {
                            if aborted.is_none()
                                && let Some(reason) = abort_reason(
                                    deadline,
                                    spent,
                                    &partial.usage,
                                    allowance,
                                    preempt,
                                )
                            {
                                let mut line = serde_json::to_vec(&ToAgent::Abort {
                                    v: VERSION,
                                    turn_id: &request.id,
                                    reason,
                                })?;
                                line.push(b'\n');
                                writer
                                    .write_all(&line)
                                    .and_then(|()| writer.flush())
                                    .map_err(|_| "agent_exited")?;
                                aborted = Some(reason);
                                deadline = Instant::now() + ABORT_GRACE;
                                return Ok(true);
                            }
                            Ok(false)
                        };
                        let call_id_ref = call_id.as_str();
                        let name_ref = name.as_str();
                        let args_ref = &args;
                        let res: Result<std::result::Result<Value, String>> =
                            std::thread::scope(|scope| {
                                let (tx, rx) = channel();
                                scope.spawn(move || {
                                    let _ = tx.send(host_ref.call(call_id_ref, name_ref, args_ref));
                                });
                                loop {
                                    match rx.recv_timeout(POLL) {
                                        Ok(res) => break Ok(res),
                                        Err(RecvTimeoutError::Timeout) => {
                                            if abort_if_due()? {
                                                aborted_during_call = true;
                                            }
                                        }
                                        Err(RecvTimeoutError::Disconnected) => {
                                            break Ok(Err("agent_tool_panicked".to_owned()));
                                        }
                                    }
                                }
                            });
                        res?
                    };
                    if !aborted_during_call {
                        let (ok, output, error) = match &result {
                            Ok(value) => (true, Some(value), None),
                            Err(error) => (false, None, Some(error.as_str())),
                        };
                        self.send(&ToAgent::ToolResult {
                            v: VERSION,
                            turn_id: &request.id,
                            call_id: &call_id,
                            ok,
                            output,
                            error,
                        })?;
                    }
                    let (ok, err) = match result {
                        Ok(_) => (true, None),
                        Err(e) => (false, Some(e)),
                    };
                    partial.tool_calls.push(ToolCallRecord {
                        call_id,
                        name,
                        ok,
                        error: err,
                        duration_ms: tool_started.elapsed().as_millis(),
                        native: false,
                    });
                }
                FromAgent::Event { turn_id, event, .. } if turn_id == request.id => {
                    if event["kind"] == "fallback"
                        && !partial.switch(request, &event)
                        && aborted.is_none()
                    {
                        self.send(&ToAgent::Abort {
                            v: VERSION,
                            turn_id: &request.id,
                            reason: "agent_fallback_refused",
                        })?;
                        aborted = Some("agent_fallback_refused");
                        deadline = Instant::now() + ABORT_GRACE;
                    }
                    partial.record_native(&event);
                    if partial.record(&event) {
                        host.usage(&partial.usage);
                    }
                    if partial.events.len() < MAX_EVENTS {
                        partial.events.push(event);
                    }
                }
                FromAgent::TurnResult {
                    id,
                    status,
                    error,
                    output,
                    usage,
                    model,
                    provider,
                    session_file,
                    prompt_sha256,
                    fallback,
                    ..
                } if id == request.id => {
                    // The result must name the model the accepted switch (or
                    // its absence) implies; anything else is never committed.
                    let unreported = fallback.as_deref() != partial.fallback.as_ref()
                        || partial.model(request) != (provider.as_str(), model.as_str());
                    let (status, error) = match aborted {
                        Some(reason) => (TurnStatus::Aborted, Some(reason.to_owned())),
                        None if unreported => (
                            TurnStatus::Error,
                            Some("agent_fallback_unreported".to_owned()),
                        ),
                        None => (status, error),
                    };
                    return Ok(TurnOutcome {
                        id,
                        lane: request.lane,
                        status,
                        error,
                        text: output.text,
                        usage,
                        model,
                        provider,
                        session_file,
                        prompt_sha256,
                        fallback: partial.fallback.take(),
                        tool_calls: std::mem::take(&mut partial.tool_calls),
                        events: std::mem::take(&mut partial.events),
                        elapsed_ms: started.elapsed().as_millis(),
                    });
                }
                FromAgent::Error { error, .. } => {
                    if partial.events.len() < MAX_EVENTS {
                        partial
                            .events
                            .push(json!({"kind":"protocol_error","error":error}));
                    }
                }
                // A late line from an earlier, already settled turn. It is
                // recorded and dropped; its tool call is never served.
                FromAgent::ToolCall { turn_id, .. }
                | FromAgent::Event { turn_id, .. }
                | FromAgent::TurnResult { id: turn_id, .. }
                | FromAgent::ReviewStrategyResult { id: turn_id, .. } => {
                    if partial.events.len() < MAX_EVENTS {
                        partial
                            .events
                            .push(json!({"kind":"stale_line","turn_id":turn_id}));
                    }
                }
                FromAgent::Ready { .. } => return Err("agent_protocol_invalid".into()),
            }
        }
    }

    /// Ask the agent to evaluate strategy source safety in an ephemeral
    /// tool-less session.
    pub(crate) fn review_strategy(
        &mut self,
        id: &str,
        model: &ModelSpec,
        fallback: Option<&ModelSpec>,
        source: &str,
        source_sha256: &str,
        timeout: Duration,
    ) -> Result<(
        String,
        crate::runtime::strategy_library::review::ReviewVerdict,
    )> {
        self.send(&ToAgent::ReviewStrategy {
            v: VERSION,
            id,
            model,
            fallback,
            source,
            source_sha256,
        })?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("strategy_review_timeout".into());
            }
            match self.next(remaining.min(POLL))? {
                Some(FromAgent::ReviewStrategyResult {
                    id: reply_id,
                    status,
                    error,
                    verdict,
                    reasons,
                    model,
                    provider,
                    ..
                }) if reply_id == id => {
                    if status != TurnStatus::Ok {
                        let code = error.unwrap_or_else(|| "strategy_review_model_error".into());
                        return Err(code.into());
                    }
                    return Ok((
                        format!("{provider}:{model}"),
                        crate::runtime::strategy_library::review::ReviewVerdict {
                            verdict,
                            reasons,
                        },
                    ));
                }
                Some(FromAgent::Error { error, .. }) => return Err(error.into()),
                Some(FromAgent::Ready { .. }) => return Err("agent_protocol_invalid".into()),
                Some(_) => {}
                None => {}
            }
        }
    }

    /// Ask the agent to exit and reap it.
    pub(crate) fn shutdown(mut self) -> Result<()> {
        let _ = self.send(&ToAgent::Shutdown { v: VERSION });
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if child.try_wait()?.is_some() {
                    return Ok(());
                }
                std::thread::sleep(POLL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }
}

impl Drop for AgentClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Turn errors after which the process is not trusted with another turn.
const FATAL: [&str; 4] = [
    "agent_exited",
    "agent_turn_unresponsive",
    "agent_protocol_invalid",
    "agent_protocol_version",
];
const RESTART_MIN_MS: i64 = 1_000;
const RESTART_MAX_MS: i64 = 60_000;

pub(crate) type Spawner = Box<dyn FnMut() -> Result<AgentClient> + Send>;

/// The agent process under supervision. A process that dies, hangs or breaks
/// the protocol is killed and started again after a bounded backoff; the turn
/// it was serving ends as an error and is never sent again.
pub(crate) struct Agent {
    spawn: Spawner,
    client: Option<AgentClient>,
    failures: u32,
    retry_at_ms: i64,
}

impl Agent {
    pub(crate) fn new(spawn: Spawner) -> Self {
        Self {
            spawn,
            client: None,
            failures: 0,
            retry_at_ms: 0,
        }
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.client.as_ref().and_then(AgentClient::pid)
    }

    pub(crate) fn restarts(&self) -> u32 {
        self.failures
    }

    /// When a stopped process may start again; `None` while one runs.
    pub(crate) fn retry_at_ms(&self) -> Option<i64> {
        self.client.is_none().then_some(self.retry_at_ms)
    }

    fn fail(&mut self, now_ms: i64) {
        self.client = None;
        self.failures = self.failures.saturating_add(1);
        let backoff = RESTART_MIN_MS
            .saturating_mul(1 << self.failures.saturating_sub(1).min(6))
            .min(RESTART_MAX_MS);
        self.retry_at_ms = now_ms.saturating_add(backoff);
    }

    /// The running process, started first when there is none and the backoff
    /// after the last failure has passed.
    pub(crate) fn client(&mut self, now_ms: i64) -> Result<&mut AgentClient> {
        if self.client.is_none() {
            if now_ms < self.retry_at_ms {
                return Err("agent_restart_backoff".into());
            }
            match (self.spawn)() {
                Ok(client) => self.client = Some(client),
                Err(error) => {
                    self.fail(now_ms);
                    return Err(error);
                }
            }
        }
        self.client
            .as_mut()
            .ok_or_else(|| "agent_unavailable".into())
    }

    pub(crate) fn run_turn(
        &mut self,
        now_ms: i64,
        request: &TurnRequest,
        host: &mut dyn ToolHost,
        spent: &Usage,
        allowance: Allowance,
        preempt: &dyn Fn() -> bool,
    ) -> Result<TurnOutcome> {
        let outcome = self
            .client(now_ms)?
            .run_turn(request, host, spent, allowance, preempt)?;
        if outcome
            .error
            .as_deref()
            .is_some_and(|error| FATAL.contains(&error))
        {
            self.fail(now_ms);
        } else {
            self.failures = 0;
        }
        Ok(outcome)
    }

    pub(crate) fn shutdown(mut self) -> Result<()> {
        match self.client.take() {
            Some(client) => client.shutdown(),
            None => Ok(()),
        }
    }
}

fn same(spec: &ModelSpec, model: &super::protocol::ModelRef) -> bool {
    spec.provider == model.provider && spec.id == model.id
}
