//! Opt-in planning. Models produce intents; the financial engine owns execution.
use super::*;
use nivra_core::book::SleeveId;
use nivra_core::execution::{Instrument, Portfolio};
use nivra_core::finance::{Amount, Price};
use serde_json::{Value, json};
use std::collections::BTreeMap;
mod turn;
pub(super) use turn::call_time_input;
mod guard;
pub(crate) use guard::CallGuard;
/// How much evidence the model sees in its user message. `ToolsOnly` is the
/// default: the host keeps the full bundle for tools, validation and audits,
/// while the model receives only a trigger envelope and fetches facts itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextMode {
    #[default]
    ToolsOnly,
    Projection,
}
impl ContextMode {
    fn is_tools_only(&self) -> bool {
        *self == Self::ToolsOnly
    }
}
/// Bounds what each model turn re-sends. The host still holds the full evidence:
/// tools answer for every allowlisted key and validation uses the full allowlist.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContextSettings {
    /// Feature rows inlined: held and scanned names first, then by traded value.
    /// Ignored in `tools_only` mode.
    pub universe_rows: usize,
    /// Inline the full validated allowlist (thousands of identities) in prompts.
    /// Ignored in `tools_only` mode.
    #[serde(default)]
    pub include_allowlist: bool,
    /// Decimal places kept for inlined floating-point features and scanner changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u32>,
    /// `tools_only` (default) or `projection` for exact v2 rollback. The
    /// default is omitted so an existing config's serialized policy bytes do
    /// not change on upgrade.
    #[serde(default, skip_serializing_if = "ContextMode::is_tools_only")]
    pub mode: ContextMode,
}
impl ContextSettings {
    fn validate(&self) -> Result<()> {
        if !(1..=10_000).contains(&self.universe_rows) || self.decimals.is_some_and(|d| d > 12) {
            return Err("planner_context_settings_invalid".into());
        }
        Ok(())
    }
}
/// Call-time tool bounds. Defaults preserve the previous hard caps and are
/// omitted from serialized configuration so sealed policy bytes stay stable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ToolsSettings {
    pub scanner_limit: usize,
    pub ranking_limit: usize,
    pub history_limit: usize,
    pub max_instrument_keys: usize,
    pub fill_limit: usize,
}
impl Default for ToolsSettings {
    fn default() -> Self {
        Self {
            scanner_limit: 40,
            ranking_limit: 50,
            history_limit: 5,
            max_instrument_keys: super::harness::MAX_INSTRUMENT_KEYS,
            fill_limit: 20,
        }
    }
}
impl ToolsSettings {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if !(1..=256).contains(&self.scanner_limit)
            || !(1..=256).contains(&self.ranking_limit)
            || !(1..=32).contains(&self.history_limit)
            || !(1..=super::harness::MAX_INSTRUMENT_KEYS).contains(&self.max_instrument_keys)
            || !(1..=200).contains(&self.fill_limit)
        {
            return Err("planner_tools_settings_invalid".into());
        }
        Ok(())
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlannerConfig {
    pub enabled: bool,
    /// Omission retains deployed selector semantics; explicit false disables planning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_led: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) discovery: Option<super::discovery::Settings>,
    /// Lane brief size controls. Omission means `tools_only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<ContextSettings>,
    /// Call-time retrieval bounds. Defaults are omitted from serialized policy.
    #[serde(default, skip_serializing_if = "ToolsSettings::is_default")]
    pub(crate) tools: ToolsSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub research_tools: Option<super::harness::ResearchSettings>,
    /// Lane workspace under the paper book. Omission exposes no workspace tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<super::workspace::WorkspaceSettings>,
    /// Lane web tools (#222). Omission exposes no web tool and makes no
    /// outbound call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) web_tools: Option<super::web_tools::WebToolsSettings>,
    /// pi agent service lanes (desk, research, review).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<super::agent::AgentSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) decision_evidence: Option<super::decision_evidence::Settings>,
    /// Frozen exit behaviour. Absent keeps the historical execute/liquidate path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_policy: Option<nivra_core::execution::ExitPolicy>,
    /// Research strategy acceptance thresholds. Absent uses the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) strategy_acceptance: Option<super::strategy_library::acceptance::Thresholds>,
    /// How a registered version qualifies through shadow sessions. Absent
    /// uses the defaults: one clean shadow session per sleeve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) strategy_qualification: Option<nivra_core::qualification::QualificationPolicy>,
    /// Run the library's active strategy on each scan. Absent or disabled
    /// leaves the paper controller exactly as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) strategy_execution: Option<StrategyExecution>,
    /// The autonomous research loop. Operational: it never enters the policy bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) autoresearch: Option<super::autoresearch::AutoresearchSettings>,
    /// Paper-book risk policy (daily loss, marked drawdown, sleeve loss,
    /// per-order/position/group exposure, buy/revision rate limits, quote age
    /// and trailing stop). Omitted leaves risk gates disabled on the book.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<nivra_core::risk::RiskPolicy>,
}
const DEFAULT_STRATEGY_CALL_DEADLINE_MS: u64 = 250;
fn default_strategy_call_deadline_ms() -> u64 {
    DEFAULT_STRATEGY_CALL_DEADLINE_MS
}
fn is_default_strategy_call_deadline_ms(value: &u64) -> bool {
    *value == DEFAULT_STRATEGY_CALL_DEADLINE_MS
}
/// The owner's switch for the strategy executor. Paper only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StrategyExecution {
    pub enabled: bool,
    /// Reference action strategies (`strategies/<name>.luau`), best first, that
    /// run labelled as fallback while no accepted library version can run on
    /// this build. Empty runs nothing until a version is accepted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<String>,
    /// Reference options strategies, best first. The desk lane's choice, else
    /// the first one, runs on the options sleeve while `nifty_options` is enabled. Empty leaves the
    /// sleeve without an entry writer.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options_fallback: Vec<String>,
    /// Reference daily `archive_bars_luau_v1` swing strategies, best first.
    /// Runs on the `cash_swing` sleeve when no accepted swing version has been
    /// selected or when the desk picks one explicitly. Empty runs nothing until
    /// an accepted swing version is chosen.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub swing_fallback: Vec<String>,
    /// Per-call monotonic deadline for the persistent strategy worker.
    #[serde(
        default = "default_strategy_call_deadline_ms",
        skip_serializing_if = "is_default_strategy_call_deadline_ms"
    )]
    pub call_deadline_ms: u64,
}
impl Default for StrategyExecution {
    fn default() -> Self {
        Self {
            enabled: false,
            fallback: Vec::new(),
            options_fallback: Vec::new(),
            swing_fallback: Vec::new(),
            call_deadline_ms: DEFAULT_STRATEGY_CALL_DEADLINE_MS,
        }
    }
}
impl StrategyExecution {
    pub(crate) fn validate(&self) -> Result<()> {
        use super::strategy_library::reference::validate_fallback;
        validate_fallback(SleeveId::CashIntraday, &self.fallback)?;
        validate_fallback(SleeveId::Options, &self.options_fallback)?;
        validate_fallback(SleeveId::CashSwing, &self.swing_fallback)?;
        if !(10..=5_000).contains(&self.call_deadline_ms) {
            return Err("strategy_execution_deadline_invalid".into());
        }
        Ok(())
    }
}
/// Operational allowances do not change the frozen trading policy.
pub(super) fn policy_bytes(cfg: &PlannerConfig) -> Result<Vec<u8>> {
    let mut cfg = cfg.clone();
    cfg.autoresearch = None;
    cfg.strategy_qualification = None;
    Ok(serde_json::to_vec(&cfg)?)
}
/// The settings a strategy choice depends on: what may run and the worker
/// deadline, the exit policy and the risk gates. Research, acceptance,
/// autoresearch, agent and dashboard settings stay out, so editing them keeps
/// the lane's accepted choice running.
fn choice_policy_bytes(cfg: &PlannerConfig) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&json!({
        "strategy_execution": cfg.strategy_execution,
        "exit_policy": cfg.exit_policy,
        "risk": cfg.risk,
    }))?)
}
impl PlannerConfig {
    /// The model the night's autoresearch plan step calls, when one is set.
    /// Preflight asks pi whether it knows it, as it does for the lane models.
    pub fn autoresearch_plan_model(&self) -> Option<&super::agent::ModelSpec> {
        self.autoresearch
            .as_ref()
            .and_then(|loop_settings| loop_settings.plan.as_ref())
            .map(|plan| &plan.model)
    }
    /// The qualification policy in force: the configured block, else the
    /// defaults.
    pub(crate) fn qualification_policy(&self) -> nivra_core::qualification::QualificationPolicy {
        self.strategy_qualification.clone().unwrap_or_default()
    }
    pub(crate) fn effective_strategy_worker(&self) -> super::strategy::WorkerConfig {
        let mut cfg = super::strategy::WorkerConfig::default();
        if let Some(exec) = &self.strategy_execution {
            cfg.call_deadline_ms = exec.call_deadline_ms;
        }
        cfg
    }
    pub(crate) fn runs_strategies(&self) -> bool {
        self.strategy_execution.as_ref().is_some_and(|s| s.enabled)
    }
    /// A strategy may hold entry authority over `sleeve` under this policy.
    pub(crate) fn runs_sleeve(&self, sleeve: SleeveId) -> bool {
        self.runs_strategies()
            && (sleeve == SleeveId::CashIntraday || !self.sleeve_fallback(sleeve).is_empty())
    }
    /// The options sleeve has an executor: this policy names an options
    /// reference and the book has the option mandate.
    pub(crate) fn runs_options(&self, c: &Config) -> bool {
        c.nifty_options.enabled && self.runs_sleeve(SleeveId::Options)
    }
    /// The cash fallbacks and the execution digest that strategy choices are
    /// bound to.
    pub(crate) fn strategy_policy(&self) -> Result<super::strategy_library::choice::ChoicePolicy> {
        self.sleeve_policy(SleeveId::CashIntraday)
    }
    pub(crate) fn sleeve_policy(
        &self,
        sleeve: SleeveId,
    ) -> Result<super::strategy_library::choice::ChoicePolicy> {
        Ok(super::strategy_library::choice::ChoicePolicy {
            sleeve,
            slot: None,
            fallback: self.sleeve_fallback(sleeve).to_vec(),
            policy_sha256: digest(&choice_policy_bytes(self)?),
        })
    }
    /// The configured cash fallbacks, best first; empty when execution is off.
    pub(crate) fn strategy_fallback(&self) -> &[String] {
        self.sleeve_fallback(SleeveId::CashIntraday)
    }
    fn sleeve_fallback(&self, sleeve: SleeveId) -> &[String] {
        match (&self.strategy_execution, sleeve) {
            (Some(s), SleeveId::CashIntraday) if s.enabled => &s.fallback,
            (Some(s), SleeveId::Options) if s.enabled => &s.options_fallback,
            (Some(s), SleeveId::CashSwing) if s.enabled => &s.swing_fallback,
            _ => &[],
        }
    }
    pub(crate) fn uses_pi_paper(&self) -> bool {
        self.agent
            .as_ref()
            .is_some_and(|agent| agent.mode == super::agent::AgentMode::Paper)
    }

    /// Prerequisites for the pi paper lanes. A disabled planner or an
    /// explicit `model_led: false` policy makes no model call and needs none.
    pub(crate) fn pi_lane_requirements(&self) -> Vec<&'static str> {
        if !self.enabled || self.model_led == Some(false) {
            return Vec::new();
        }
        let mut missing = Vec::new();
        if !self.uses_pi_paper() {
            missing.push("pi_paper_planner_required");
        }
        if !self
            .agent
            .as_ref()
            .is_some_and(|agent| agent.lanes.contains_key(&super::agent::Lane::Desk))
        {
            missing.push("pi_paper_desk_lane_required");
        }
        missing
    }
    pub(crate) fn validate_pi_lanes(&self) -> Result<()> {
        if let Some(reason) = self.pi_lane_requirements().first() {
            return Err((*reason).into());
        }
        Ok(())
    }
    /// Every check the planner's settings make of themselves.
    pub fn validate(&self) -> Result<()> {
        let c = self;
        if let Some(settings) = &c.decision_evidence {
            settings.validate()?;
        }
        if let Some(settings) = &c.agent {
            settings.validate()?;
        }
        if let Some(discovery) = &c.discovery {
            discovery.validate()?;
        }
        if let Some(context) = &c.context {
            context.validate()?;
        }
        c.tools.validate()?;
        c.validate_pi_lanes()?;
        if let Some(policy) = &c.exit_policy {
            policy.validate().map_err(|error| error.to_string())?;
        }
        if let Some(policy) = &c.risk {
            policy.validate().map_err(|error| error.to_string())?;
        }
        if let Some(research) = &c.research_tools {
            research.validate()?;
        }
        if let Some(workspace) = &c.workspace {
            workspace.validate()?;
        }
        if let Some(web_tools) = &c.web_tools {
            web_tools.validate()?;
        }
        if let Some(thresholds) = &c.strategy_acceptance {
            thresholds.validate()?;
        }
        if let Some(policy) = &c.strategy_qualification {
            policy.validate()?;
        }
        if let Some(execution) = &c.strategy_execution {
            execution.validate()?;
        }
        if let Some(loop_settings) = &c.autoresearch {
            loop_settings.validate()?;
            if loop_settings.enabled
                && (c.workspace.as_ref().is_none_or(|w| !w.enabled)
                    || c.research_tools
                        .as_ref()
                        .and_then(|r| r.candidate_compute.as_ref())
                        .is_none_or(|candidate| !candidate.enabled))
            {
                return Err("autoresearch_requires_workspace_and_candidate_compute".into());
            }
        }
        Ok(())
    }
}
pub(crate) trait Backend {
    /// Optional immutable controller context; absence is an explicit unavailable tool result.
    fn intraday_context(&mut self, _keys: &[String], _at: i64) -> Option<Result<Value>> {
        None
    }
    /// Only an explicitly constructed offline replay backend overrides quote reads.
    fn snapshot(&mut self, _bundle: &Value, _keys: &[String], _at: i64) -> Option<Result<Value>> {
        None
    }
}

fn reference_document(c: &Config, closes: &BTreeMap<String, (NaiveDate, Price)>) -> Value {
    let prices = closes
        .iter()
        .map(|(key, (_, price))| (key.clone(), *price))
        .collect::<BTreeMap<_, _>>();
    let dates = closes
        .iter()
        .map(|(key, (day, _))| (key.clone(), day.to_string()))
        .collect::<BTreeMap<_, _>>();
    json!({
        "session": c.session,
        "as_of": c.previous_session,
        "close_basis": "latest_daily_before_session",
        "closes": prices,
        "close_dates": dates,
    })
}
fn bundle_with_references(
    c: &Config,
    p: &Portfolio,
    instruments: &[Instrument],
    n: usize,
) -> Result<(Value, Value)> {
    use nivra_store::market_archive::{DailyBar, latest_daily_bars};
    let mut daily = BTreeMap::<String, Vec<DailyBar>>::new();
    if c.market_archive.is_some() {
        let keys: Vec<_> = instruments
            .iter()
            .map(|instrument| instrument.key.as_str())
            .collect();
        let mut db = market_archive::open(c)?;
        for row in latest_daily_bars(&mut db, &keys, c.session, c.daily_history_sessions as i64)? {
            daily.entry(row.key.clone()).or_default().push(row);
        }
    }
    let mut features = Vec::new();
    let mut historical_features = Vec::new();
    let mut reference_closes = BTreeMap::<String, (NaiveDate, Price)>::new();
    for i in instruments {
        let Some(rows) = daily.get(&i.key) else {
            continue;
        };
        if let Some(row) = rows.last() {
            reference_closes.insert(
                i.key.clone(),
                (
                    row.day,
                    Price::try_from(market_archive::from_paise(row.close_paise)?)?,
                ),
            );
        }
        if rows.len() < c.daily_history_sessions.max(21) {
            continue;
        }
        let bars = &rows[rows.len() - 21..];
        let last = &bars[20];
        let as_of = last.day;
        let closes: Vec<_> = bars
            .iter()
            .map(|row| row.close_paise as f64 / 100.0)
            .collect();
        let volumes: Vec<_> = bars.iter().map(|row| row.volume as f64).collect();
        let returns = closes
            .windows(2)
            .map(|w| w[1] / w[0] - 1.0)
            .collect::<Vec<_>>();
        let mean = returns.iter().sum::<f64>() / 20.0;
        let volatility = (returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / 20.0).sqrt();
        let vm = volumes[..20].iter().sum::<f64>() / 20.0;
        if vm <= 0.0 || !volatility.is_finite() {
            continue;
        }
        let vs = (volumes[..20].iter().map(|v| (v - vm).powi(2)).sum::<f64>() / 20.0).sqrt();
        let prior_close = Price::try_from(market_archive::from_paise(last.close_paise)?)?;
        let row = json!({"instrument":i,"last_close":closes[20],"prior_close":prior_close,"as_of":as_of,"return_1d":closes[20]/closes[19]-1.0,"return_5d":closes[20]/closes[15]-1.0,"return_20d":closes[20]/closes[0]-1.0,"volatility_20d":volatility,"volume_z_score":if vs>0.0 {Some((volumes[20]-vm)/vs)}else{None},"gap":(last.open_paise as f64 / 100.0)/closes[19]-1.0,"gap_as_of":as_of,"liquidity":vm*closes[20],"history_as_of":as_of,"history_current":as_of==c.previous_session});
        historical_features.push(row.clone());
        if as_of == c.previous_session {
            features.push(row);
        }
    }
    features.sort_by(|a, b| {
        b["liquidity"]
            .as_f64()
            .partial_cmp(&a["liquidity"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a["volatility_20d"]
                    .as_f64()
                    .partial_cmp(&b["volatility_20d"].as_f64())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                a["instrument"]["key"]
                    .as_str()
                    .cmp(&b["instrument"]["key"].as_str())
            })
    });
    let eligible_feature_count = features.len();
    features.truncate(n);
    Ok((
        json!({"session":c.session,"account":c.account,"cash":p.cash,"positions":p.positions,"allowlist":instruments,"shortlist":features,"historical_features":historical_features,"fees":p.costs.clone().ok_or("paper_costs_required")?,"data_selection":"descending trailing traded value, then ascending volatility; not a strategy","history_missing":daily.is_empty(),"eligible_feature_count":eligible_feature_count,"presented_feature_count":features.len(),"feature_coverage_partial":features.len()<eligible_feature_count}),
        reference_document(c, &reference_closes),
    ))
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Validate and describe the paper config's inline planner without
    /// credentials or model calls.
    ConfigCheck {
        #[arg(long)]
        config: PathBuf,
    },
}
pub fn entry(cmd: Command) -> ExitCode {
    match cmd {
        Command::ConfigCheck { config } => {
            let checked = Config::read(&config).and_then(|c| {
                c.validate()?;
                // A running book caps each buy at the daily loss room; a new
                // file must not ask one trade to risk more than the limit.
                if c.sleeves.trade_risk_above_loss_limit().next().is_some() {
                    return Err("sleeve_trade_risk_above_loss_limit".into());
                }
                let cfg = c.planner()?.ok_or("planner_config_missing")?;
                let book_binding = super::rollover::binding_status(&c)
                    .map(str::to_owned)
                    .unwrap_or_else(|error| failure_code(error.as_ref()));
                Ok((c.session, cfg, book_binding))
            });
            match checked {
                Ok((session, cfg, book_binding)) => {
                    println!(
                        "{}",
                        json!({
                            "status":"planner_config_valid","session":session,
                            "policy_sha256":digest(&policy_bytes(&cfg).expect("serializable")),
                            "enabled":cfg.enabled,"model_led":cfg.model_led,"discovery":cfg.discovery,
                            "agent_mode":cfg.agent.as_ref().map(|agent| agent.mode),
                            "agent_lanes":cfg.agent.as_ref().map(|agent| &agent.lanes),
                            "risk":cfg.risk,"book_binding":book_binding,
                            "paper_only":true,"model_calls":0
                        })
                    );
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("planner_config_refused: {}", failure_code(error.as_ref()));
                    ExitCode::FAILURE
                }
            }
        }
    }
}
