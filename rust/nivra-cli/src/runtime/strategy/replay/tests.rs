use super::Parameters;
use super::leg::{Leg, Shared, preflight};
use crate::runtime::strategy::WorkerConfig;
use nivra_core::decision::{Intent, Proposer, validate_actions};
use nivra_core::execution::{ExecutionSettings, Instrument};
use nivra_core::finance::Price;
use nivra_core::market::{OptionCatalog, OptionContract};
use nivra_core::sleeve::Sleeve;
use serde_json::json;

const SOURCE: &[u8] = include_bytes!("../../../../../../fixtures/strategy/strategy.py");
const MANIFEST: &[u8] = include_bytes!("../../../../../../fixtures/strategy/manifest.json");
const PARAMETERS: &[u8] = include_bytes!("../../../../../../fixtures/strategy/parameters.json");
const FIRST_AT_MS: i64 = 1_795_578_600_000;

fn worker_config() -> Option<WorkerConfig> {
    let c = WorkerConfig::default();
    c.python_path.is_file().then_some(c)
}

fn catalog() -> OptionCatalog {
    let fixture: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../../../fixtures/agent-check.json"
    ))
    .unwrap();
    let options = &fixture["options"];
    OptionCatalog::try_new(
        serde_json::from_value(options["session"].clone()).unwrap(),
        options["underlying_key"].as_str().unwrap(),
        options["underlying_symbol"].as_str().unwrap(),
        serde_json::from_value(options["expiry"].clone()).unwrap(),
        serde_json::from_value(options["spot"].clone()).unwrap(),
        serde_json::from_value::<Vec<OptionContract>>(options["contracts"].clone()).unwrap(),
    )
    .unwrap()
}

#[test]
fn a_replay_funds_cash_only_and_no_sleeve_inherits_its_sizing() {
    let Some(c) = worker_config() else { return };
    let parameters: Parameters = serde_json::from_slice(PARAMETERS).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(MANIFEST).unwrap();
    let capital = serde_json::from_value(manifest["capital"].clone()).ok();
    let costs: Option<nivra_core::finance::CostStack> =
        serde_json::from_value::<nivra_core::finance::CostStack>(manifest["paper_costs"].clone())
            .ok()
            .filter(|costs| costs.validate().is_ok());
    let shared = Shared {
        worker_config: &c,
        manifest: MANIFEST,
        capital,
        costs,
        execution: ExecutionSettings::default(),
        env_sha256: c.env_sha256().unwrap(),
        first_at_ms: FIRST_AT_MS,
    };
    let screen = preflight(SOURCE, &parameters, &c).unwrap();
    let leg = Leg::start(SOURCE, parameters.clone(), screen, None, &shared).unwrap();
    let policies = leg.portfolio.sizing.as_ref().unwrap();
    assert_eq!(
        policies.get(Sleeve::Cash),
        Some(parameters.sizing.as_ref().unwrap())
    );
    assert_eq!(policies.get(Sleeve::Options), None);
    let mut book = leg.portfolio.clone();
    book.options = Some(catalog());
    let option = Instrument {
        key: "NSE_FO|26000CE".into(),
        symbol: "NIFTY 26000".into(),
        series: "FO".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let buy = json!({"instrument_key":option.key,"side":"buy","max_price":"100",
        "rationale":"fixture","exit_intent":{"stop":"95"}});
    let verdicts = validate_actions(
        vec![Intent::from(buy)],
        &book,
        std::slice::from_ref(&option),
        FIRST_AT_MS,
        Proposer::Strategy,
        &|_| Some(1000),
    )
    .unwrap();
    assert_eq!(verdicts[0].reason, "action_sleeve_unfunded");
    // A 0.50 stop under a 100 ask risks 7.00 of the 7.50 budget on 10 units.
    let cash: Instrument = serde_json::from_value(
        json!({"key":"NSE_EQ|TESTA","symbol":"TESTA","series":"EQ","tick":"0.05"}),
    )
    .unwrap();
    let cash_buy = json!({"instrument_key":cash.key,"side":"buy","max_price":"100",
        "rationale":"fixture","exit_intent":{"stop":"99.5"}});
    let verdicts = validate_actions(
        vec![Intent::from(cash_buy)],
        &book,
        std::slice::from_ref(&cash),
        FIRST_AT_MS,
        Proposer::Strategy,
        &|_| Some(1000),
    )
    .unwrap();
    assert_eq!(
        (verdicts[0].reason.as_str(), verdicts[0].units),
        ("accepted", 10)
    );
}
