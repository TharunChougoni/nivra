//! Action strategies: the `strategy_actions_luau_v1` contract.
//!
//! [`ActionVm`] calls a script's optional `on_start(params)` once and its
//! `on_observation(obs)` per observation. Replays run one in process.
//! [`run_action_worker_stdio`] serves one in a hardened process, so a script
//! never shares memory with the controller that owns the book.

mod input;
mod wire;

use super::{
    ACTION_MEMORY_LIMIT, LuauError, LuauErrorCode, LuauLimits, LuauVm, check_exact_i64,
    check_finite_f64, luau_runtime_fingerprint, params_table, strict_metatable, whole,
    wire::{Decoded, LuauWorker, run_worker_stdio},
};
use input::Input;
use mlua::{Function, Table, Value};
use nivra_core::{book::SleeveId, execution::Instrument, finance::Amount, quant::OptionKind};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

pub use wire::{decode_ready, decode_reply, max_reply_bytes};

pub const ACTION_ABI: &str = "strategy_actions_luau_v1";
pub const ACTION_ENTRYPOINT: &str = "on_observation";
const START_ENTRYPOINT: &str = "on_start";
/// Actions one call may return; more refuses the whole output.
pub const MAX_ACTIONS: usize = 32;
const MAX_RATIONALE: usize = 2048;
/// Room for a full script heap, full rings, the binary and one frame.
const WORKER_ADDRESS_SPACE: u64 = 2 * ACTION_MEMORY_LIMIT as u64 + 256 * 1024 * 1024;

/// The frozen input of one call. Prices and rupee amounts are whole paise,
/// times are epoch milliseconds, and only the keys in `instruments` may appear
/// in the output.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionObservation<'a> {
    pub at_ms: i64,
    pub prospects: Vec<ActionProspect<'a>>,
    pub quotes: Vec<(&'a str, ActionQuote)>,
    pub positions: Vec<(&'a str, ActionHeld)>,
    pub instruments: Vec<ActionInstrument<'a>>,
    pub book: ActionBook,
    /// The Nifty chain, for an options strategy only.
    pub options: Option<ActionOptionView<'a>>,
    pub sizing: ActionSizing,
    pub costs: ActionCosts,
}

/// One ranked prospect, best first.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionProspect<'a> {
    pub key: &'a str,
    pub rank: u64,
    pub score: f64,
    /// By `snake_case` name. One that is not finite is absent.
    pub features: Vec<(&'a str, f64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionQuote {
    pub bid_paise: Option<i64>,
    pub ask_paise: Option<i64>,
    pub last_paise: Option<i64>,
    pub bid_units: u64,
    pub ask_units: u64,
    pub at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionHeld {
    pub units: u64,
    pub entry_paise: i64,
    pub mark_paise: i64,
    pub marked_at_ms: i64,
    pub exit_intent: ActionExitIntent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActionExitIntent {
    pub target_paise: Option<i64>,
    pub stop_paise: Option<i64>,
    pub time_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionInstrument<'a> {
    pub key: &'a str,
    pub tick_paise: i64,
    pub lot_size: u64,
}

/// The sleeve a strategy trades from, as one call sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionBook {
    pub sleeve: SleeveId,
    pub equity_paise: i64,
    pub cash_paise: i64,
    pub open_positions: u64,
    pub max_positions: u64,
    pub realised_today_paise: i64,
    pub drawdown_bps: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ActionOptionView<'a> {
    pub underlying_key: &'a str,
    pub spot_paise: i64,
    pub spot_age_ms: i64,
    pub expiry: Cow<'a, str>,
    pub days_to_expiry: i64,
    pub expiry_day: bool,
    pub atm_strike_paise: i64,
    /// IST minute the session opens.
    pub open_minute: i64,
    pub entries_today: u64,
    pub last_exit_at_ms: Option<i64>,
    pub regime: nivra_core::quant::OptionChainRegime,
    pub spot_bars: Cow<'a, [ActionSpotBar]>,
    pub rows: Vec<ActionChainRow<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSpotBar {
    /// IST minute since midnight; 09:15 is 555.
    pub minute: i64,
    pub open_paise: i64,
    pub high_paise: i64,
    pub low_paise: i64,
    pub close_paise: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActionChainRow<'a> {
    pub instrument_key: &'a str,
    pub option: OptionKind,
    pub strike_paise: i64,
    /// Strikes away from the at-the-money strike; negative below it.
    pub offset: i64,
    pub lot_size: u64,
    pub bid_paise: i64,
    pub ask_paise: i64,
    pub spread_ticks: u64,
    pub depth_lots: u64,
    pub quote_age_ms: i64,
    pub open_interest: Option<u64>,
    pub lot_cash_paise: i64,
    pub affordable_lots: u64,
    pub round_trip_cost_bps: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionSizing {
    pub risk_per_trade_bps: u64,
    pub max_position_bps: u64,
    pub max_positions: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ActionCosts {
    pub slippage_bps: f64,
    pub brokerage_bps: f64,
    pub exchange_bps: f64,
    pub sebi_bps: f64,
    pub stamp_duty_buy_bps: f64,
    pub gst_bps: f64,
    pub buy_bps: f64,
    pub sell_bps: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionSide {
    Buy,
    Sell,
    /// Change the exit of a held position.
    ReviseExit,
}

/// One action a script returned. Its shape is checked; whether the book
/// admits it is not.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionOutput {
    pub instrument_key: String,
    pub side: ActionSide,
    /// Set for a buy or a sell.
    pub limit_price_paise: Option<i64>,
    pub units: Option<u64>,
    /// Scales a buy's risk budget.
    pub conviction: Option<f64>,
    pub rationale: String,
    pub exit_intent: ActionExitIntent,
}

/// Turn a script's actions into the planner actions the decision cycle
/// judges, each as `nivra_core::decision::Intent` reads it. The script ran
/// untrusted, so what the VM checked is checked again here: at most
/// [`MAX_ACTIONS`], each on an instrument the call showed it.
pub fn planner_actions(
    outputs: Vec<ActionOutput>,
    shown: &[Instrument],
) -> Result<Vec<serde_json::Value>, &'static str> {
    if outputs.len() > MAX_ACTIONS {
        return Err("strategy_too_many_actions");
    }
    if outputs
        .iter()
        .any(|action| !shown.iter().any(|i| i.key == action.instrument_key))
    {
        return Err("strategy_unknown_instrument");
    }
    let price = |paise: Option<i64>| paise.map(|paise| Amount::from_paise(paise).to_string());
    Ok(outputs
        .into_iter()
        .map(|action| {
            let ActionExitIntent {
                target_paise,
                stop_paise,
                time_ms,
            } = action.exit_intent;
            serde_json::json!({
                "instrument_key": action.instrument_key,
                "side": action.side.as_str(),
                "units": action.units,
                "conviction": action.conviction.map(|value| value.to_string()),
                "max_price": price(action.limit_price_paise),
                "rationale": action.rationale,
                "exit_intent": {
                    "target": price(target_paise),
                    "stop": price(stop_paise),
                    "time": time_ms,
                },
            })
        })
        .collect())
}

/// What a finished call produced. `elapsed_us` is the time inside the VM.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionReply {
    pub elapsed_us: u64,
    pub outcome: Result<Vec<ActionOutput>, LuauError>,
}

/// Wall time of loading a script and of one call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionBudget {
    pub startup: Duration,
    pub call: Duration,
}

/// What a worker needs before its first observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionWorkerInit {
    pub source: String,
    pub params_json: String,
    pub budget: ActionBudget,
}

/// The identity of the code between an observation and the script, for hashing
/// into what a strategy was accepted against.
pub fn action_runner_sha256() -> String {
    let mut hash = Sha256::new();
    for source in [
        include_str!("../luau.rs"),
        include_str!("action.rs"),
        include_str!("action/input.rs"),
        include_str!("action/wire.rs"),
        include_str!("prelude.rs"),
        include_str!("wire.rs"),
        include_str!("../../../nivra-core/src/quant.rs"),
        luau_runtime_fingerprint(),
    ] {
        hash.update((source.len() as u64).to_be_bytes());
        hash.update(source);
    }
    nivra_core::hash::hex_encode(&hash.finalize())
}

/// One action strategy. Its globals last from one call to the next.
pub struct ActionVm {
    vm: LuauVm,
    on_observation: Function,
    params: Table,
    strict: Table,
    /// Built before the untrusted script loads so its fill helpers capture
    /// pristine stdlib functions; rebuilt only if a fill error leaves partial state.
    input: Option<Input>,
}

impl ActionVm {
    /// Compile a script, check its entrypoint and call its `on_start`.
    pub fn load(source: &str, params_json: &str, budget: ActionBudget) -> Result<Self, LuauError> {
        let vm = LuauVm::new(&LuauLimits {
            memory_limit_bytes: ACTION_MEMORY_LIMIT,
            wall_deadline: Some(budget.startup),
            ..LuauLimits::default()
        })?;
        let params = params_table(&vm, params_json)?;
        let (strict, input) = vm.trusted(|lua| {
            let strict = strict_metatable(lua)?;
            let input = Input::new(lua, &strict, &params)?;
            Ok((strict, input))
        })?;
        vm.load(source)?;
        vm.require(ACTION_ENTRYPOINT)?;
        if vm.has_function(START_ENTRYPOINT) {
            vm.call::<()>(START_ENTRYPOINT, &params)?;
        }
        let on_observation = vm.run(|lua| lua.globals().get(ACTION_ENTRYPOINT))?;
        vm.set_wall(budget.call);
        Ok(Self {
            vm,
            on_observation,
            params,
            strict,
            input: Some(input),
        })
    }

    /// Show the script one observation and read its actions. After an error the
    /// script's globals are whatever the failed call left, so drop the VM.
    pub fn on_observation(
        &mut self,
        obs: &ActionObservation<'_>,
    ) -> Result<Vec<ActionOutput>, LuauError> {
        let filled = self.vm.trusted(|lua| {
            let input = match &mut self.input {
                Some(input) => input,
                None => self
                    .input
                    .insert(Input::new(lua, &self.strict, &self.params)?),
            };
            match input.fill(lua, obs) {
                Ok(table) => Ok(Ok(table)),
                Err(error) => {
                    self.input = None;
                    if let mlua::Error::MemoryError(_) = error {
                        return Err(error);
                    }
                    Ok(Err((LuauErrorCode::InputInvalid, error.to_string())))
                }
            }
        })?;
        let input = match filled {
            Ok(table) => table,
            Err((code, message)) => return Err(LuauError::new(code, message)),
        };
        self.vm
            .run(|_| {
                let returned = self.on_observation.call::<Value>(input)?;
                Ok(actions(&returned, obs)?
                    .map_err(|message| (LuauErrorCode::OutputInvalid, message)))
            })?
            .map_err(|(code, message)| LuauError::new(code, message))
    }
}

/// Read an array of actions, or one in an `actions` field. The inner error says
/// what the script returned wrongly.
fn actions(
    returned: &Value,
    obs: &ActionObservation<'_>,
) -> mlua::Result<Result<Vec<ActionOutput>, String>> {
    let refuse = |message: String| Ok(Err(message));
    let Value::Table(returned) = returned else {
        return refuse(format!(
            "{ACTION_ENTRYPOINT} must return an array of actions, got {}",
            returned.type_name()
        ));
    };
    let list = match returned.raw_get::<Value>("actions")? {
        Value::Nil => returned.clone(),
        Value::Table(list) => {
            for field in returned.pairs::<Value, Value>() {
                let name = field?.0.to_string()?;
                if name != "actions" {
                    return refuse(format!("unknown field {name} beside actions"));
                }
            }
            list
        }
        other => {
            return refuse(format!(
                "actions must be an array, got {}",
                other.type_name()
            ));
        }
    };
    let mut found = Vec::new();
    for entry in list.pairs::<Value, Value>() {
        let (position, action) = entry?;
        if found.len() == MAX_ACTIONS {
            return refuse(format!("more than {MAX_ACTIONS} actions"));
        }
        let position = match whole(&position, "action position") {
            Ok(position) => position,
            Err(message) => return refuse(message),
        };
        match action_output(&action, obs)? {
            Ok(action) => found.push((position, action)),
            Err(message) => return refuse(format!("action {position}: {message}")),
        }
    }
    found.sort_unstable_by_key(|(position, _)| *position);
    // The keys of a table are distinct, so this leaves exactly 1 to the count.
    if found.first().is_some_and(|first| first.0 != 1)
        || found
            .last()
            .is_some_and(|last| last.0 != found.len() as i64)
    {
        return refuse("actions must be an array without gaps".into());
    }
    Ok(Ok(found.into_iter().map(|(_, action)| action).collect()))
}

/// `nil` and `false` both stand for an absent value, as in an observation.
fn present(value: &Value) -> bool {
    !matches!(value, Value::Nil | Value::Boolean(false))
}

fn optional_whole(value: &Value, label: &str) -> Result<Option<i64>, String> {
    present(value).then(|| whole(value, label)).transpose()
}

fn optional_price(value: &Value, label: &str) -> Result<Option<i64>, String> {
    match optional_whole(value, label)? {
        Some(paise) if paise <= 0 => Err(format!("{label} must be positive, got {paise}")),
        price => Ok(price),
    }
}

fn string(value: &Value, label: &str) -> Result<String, String> {
    match value {
        Value::String(text) => text
            .to_str()
            .map(|text| text.to_owned())
            .map_err(|_| format!("{label} must be UTF-8")),
        other => Err(format!(
            "{label} must be a string, got {}",
            other.type_name()
        )),
    }
}

fn action_output(
    action: &Value,
    obs: &ActionObservation<'_>,
) -> mlua::Result<Result<ActionOutput, String>> {
    let Value::Table(action) = action else {
        return Ok(Err(format!("must be a table, got {}", action.type_name())));
    };
    const FIELDS: [&str; 9] = [
        "instrument_key",
        "side",
        "limit_price_paise",
        "max_price_paise",
        "min_price_paise",
        "units",
        "conviction",
        "rationale",
        "exit_intent",
    ];
    if let Some(name) = unknown_field(action, &FIELDS)? {
        return Ok(Err(format!("unknown field {name}")));
    }
    let [
        instrument_key,
        side,
        limit,
        max,
        min,
        units,
        conviction,
        rationale,
        exit,
    ] = fields(action, FIELDS)?;
    let exit = match &exit {
        Value::Table(exit) => {
            const FIELDS: [&str; 3] = ["target_paise", "stop_paise", "time_ms"];
            if let Some(name) = unknown_field(exit, &FIELDS)? {
                return Ok(Err(format!("unknown field exit_intent.{name}")));
            }
            Some(fields(exit, FIELDS)?)
        }
        absent if !present(absent) => None,
        other => {
            return Ok(Err(format!(
                "exit_intent must be a table, got {}",
                other.type_name()
            )));
        }
    };
    Ok((|| {
        let instrument_key = string(&instrument_key, "instrument_key")?;
        if !obs.instruments.iter().any(|i| i.key == instrument_key) {
            return Err(format!("{instrument_key} is not in obs.instruments"));
        }
        let side = string(&side, "side")?;
        let side = match side.to_ascii_lowercase().as_str() {
            "buy" => ActionSide::Buy,
            "sell" => ActionSide::Sell,
            "revise_exit" => ActionSide::ReviseExit,
            _ => return Err("side must be buy, sell or revise_exit".into()),
        };
        let (named, other, label) = match side {
            ActionSide::Sell => (&min, &max, "min_price_paise"),
            _ => (&max, &min, "max_price_paise"),
        };
        if present(other) {
            return Err(format!("price a {} with {label}", side.as_str()));
        }
        let limit_price_paise = match (
            optional_price(&limit, "limit_price_paise")?,
            optional_price(named, label)?,
        ) {
            (Some(_), Some(_)) => {
                return Err(format!("set {label} or limit_price_paise, not both"));
            }
            (limit, named) => limit.or(named),
        };
        match (side, limit_price_paise) {
            (ActionSide::ReviseExit, Some(_)) => {
                return Err("revise_exit takes no price".into());
            }
            (ActionSide::Buy | ActionSide::Sell, None) => {
                return Err(format!("{label} is missing"));
            }
            _ => {}
        }
        let units = optional_whole(&units, "units")?
            .map(|units| {
                u64::try_from(units).map_err(|_| format!("units must not be negative, got {units}"))
            })
            .transpose()?;
        let conviction = match &conviction {
            Value::Number(value) => Some(check_finite_f64(*value, "conviction")?),
            Value::Integer(value) => Some(*value as f64),
            absent if !present(absent) => None,
            other => {
                return Err(format!(
                    "conviction must be a number, got {}",
                    other.type_name()
                ));
            }
        };
        let rationale = string(&rationale, "rationale")?;
        if rationale.len() > MAX_RATIONALE {
            return Err(format!("rationale is longer than {MAX_RATIONALE} bytes"));
        }
        let exit_intent = match &exit {
            Some([target, stop, time]) => ActionExitIntent {
                target_paise: optional_price(target, "exit_intent.target_paise")?,
                stop_paise: optional_price(stop, "exit_intent.stop_paise")?,
                time_ms: optional_whole(time, "exit_intent.time_ms")?,
            },
            None if side == ActionSide::Sell => ActionExitIntent::default(),
            None => return Err("exit_intent is missing".into()),
        };
        Ok(ActionOutput {
            instrument_key,
            side,
            limit_price_paise,
            units,
            conviction,
            rationale,
            exit_intent,
        })
    })())
}

impl ActionSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
            Self::ReviseExit => "revise_exit",
        }
    }
}

fn fields<const N: usize>(table: &Table, names: [&str; N]) -> mlua::Result<[Value; N]> {
    let mut values = [const { Value::Nil }; N];
    for (value, name) in values.iter_mut().zip(names) {
        *value = table.raw_get(name)?;
    }
    Ok(values)
}

fn unknown_field(table: &Table, known: &[&str]) -> mlua::Result<Option<String>> {
    for field in table.pairs::<Value, Value>() {
        let name = field?.0.to_string()?;
        if !known.contains(&name.as_str()) {
            return Ok(Some(name.chars().take(64).collect()));
        }
    }
    Ok(None)
}

impl LuauWorker for ActionVm {
    const NAME: &'static str = "action_worker";
    const ADDRESS_SPACE: u64 = WORKER_ADDRESS_SPACE;

    fn init(frame: &[u8], reply: &mut Vec<u8>) -> Decoded<Option<Self>> {
        let init = ActionWorkerInit::decode(frame)?;
        let loaded = Self::load(&init.source, &init.params_json, init.budget);
        wire::encode_ready(loaded.as_ref().map(|_| ()), reply);
        Ok(loaded.ok())
    }

    fn handle(&mut self, frame: &[u8], reply: &mut Vec<u8>) -> Decoded<bool> {
        let observation = ActionObservation::decode(frame)?;
        let started = Instant::now();
        let outcome = self.on_observation(&observation);
        let ok = outcome.is_ok();
        ActionReply {
            elapsed_us: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            outcome,
        }
        .encode(reply);
        Ok(ok)
    }
}

/// Validate UTF-8 and source size, compile `source` in the action sandbox,
/// run its top level, and verify it defines `on_observation`.
pub fn static_check(source: &[u8], wall_deadline: Duration) -> Result<(), Vec<String>> {
    let limits = LuauLimits {
        memory_limit_bytes: ACTION_MEMORY_LIMIT,
        wall_deadline: Some(wall_deadline),
        ..LuauLimits::default()
    };
    if source.len() > limits.max_source_bytes {
        return Err(vec![format!(
            "source_too_large: {} bytes, limit {}",
            source.len(),
            limits.max_source_bytes
        )]);
    }
    let source = std::str::from_utf8(source).map_err(|_| vec!["invalid_utf8".to_owned()])?;
    super::compile_check(source, &[ACTION_ENTRYPOINT], &limits)
        .map_err(|error| vec![error.to_string()])
}

/// Serve one strategy over stdin and stdout until stdin closes or the script
/// fails. Call it first in a process of its own: it takes away the process's
/// files, network and children before it reads anything.
pub fn run_action_worker_stdio() -> Result<(), String> {
    run_worker_stdio::<ActionVm>()
}

#[cfg(test)]
mod tests;
