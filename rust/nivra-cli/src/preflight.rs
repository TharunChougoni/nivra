//! Offline sandbox admission; never opens credentials, journals or books.
//! Provider credential presence is asked of the pi agent, which reports only
//! whether each configured provider has one.
//!
//! The admission contract is what protection needs: a config that parses, a
//! book, a sessions root and a ledger directory the unit grants and this user
//! can write. Everything else runs one lane or one research turn, and a
//! missing install, prompt, model or credential only degrades the lanes that
//! need it. A restarted controller with open positions must reach its
//! deterministic exits; it never waits for a model credential.
use crate::runtime::agent::{AgentSettings, ModelSpec};

use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::{Command, ExitCode},
};
#[derive(Deserialize)]
struct Paths {
    directory: PathBuf,
    sessions_root: Option<PathBuf>,
    read_journal: PathBuf,
    #[serde(default)]
    planner: Option<serde_json::Value>,
}
fn absolute(path: &Path) -> Result<PathBuf, &'static str> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("preflight_path_invalid");
    }
    fs::canonicalize(path).map_err(|_| "preflight_path_unavailable")
}
fn grants(text: &str, home: &str) -> Result<Vec<PathBuf>, &'static str> {
    let mut granted = Vec::new();
    for word in text.split_whitespace() {
        // systemd ignores a `-` entry whose path does not exist; it grants nothing.
        let optional = word.starts_with('-');
        let word = word.trim_start_matches(['-', '+']);
        let expanded = word.replace("%h", home);
        if expanded.contains('%') || expanded.contains(['"', '\'']) {
            return Err("preflight_unit_syntax_unsupported");
        }
        match absolute(Path::new(&expanded)) {
            Ok(path) => granted.push(path),
            Err("preflight_path_unavailable") if optional => {}
            Err(error) => return Err(error),
        }
    }
    Ok(granted)
}
/// Create and remove a private probe file; returns the canonical directory and
/// the probe's owner, which is the effective user.
fn writable(path: &Path, code: &'static str) -> Result<(PathBuf, u32), &'static str> {
    let path = absolute(path).map_err(|_| code)?;
    let probe = path.join(format!(".nivra-preflight-{}", std::process::id()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
        .map_err(|_| code)?;
    let uid = file.metadata().map_err(|_| code)?.uid();
    drop(file);
    fs::remove_file(probe).map_err(|_| code)?;
    Ok((path, uid))
}

#[derive(Deserialize)]
struct AgentCheckReply {
    models: Vec<CheckedModel>,
}

#[derive(Deserialize)]
struct CheckedModel {
    known: bool,
    auth: bool,
}

/// One finding that degrades lanes instead of stopping the controller. The
/// paper book protects open positions at deterministic exits; a model, prompt
/// or credential that is missing only stops the lanes that need it.
#[derive(Debug, PartialEq, Eq)]
struct Degraded {
    code: String,
    lanes: Vec<String>,
}

impl Degraded {
    fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            lanes: Vec::new(),
        }
    }

    fn every_lane(code: impl Into<String>, settings: &AgentSettings) -> Self {
        Self {
            code: code.into(),
            lanes: settings
                .lanes
                .keys()
                .map(|lane| lane.as_str().to_owned())
                .collect(),
        }
    }
}

/// The agent directory the unit must grant, plus why the lanes cannot run.
struct AgentCheck {
    dir: Option<PathBuf>,
    degraded: Option<Degraded>,
}

impl AgentCheck {
    fn degraded(settings: &AgentSettings, code: &'static str) -> Self {
        Self {
            dir: None,
            degraded: Some(Degraded::every_lane(code, settings)),
        }
    }
}

/// The research-loop task prompts `<prompts_dir>/tasks/*.md` must exist and be
/// non-empty, because an autonomous turn loads one fresh on every step.
const REQUIRED_TASKS: [&str; 4] = [
    "autoresearch_plan",
    "autoresearch_goal",
    "autoresearch_goal_continuing",
    "skill_review",
];

/// The pi agent install and prompts every lane needs. A missing one degrades
/// the lanes; it never stops the controller.
fn agent_install(settings: &AgentSettings) -> Result<(), &'static str> {
    if !fs::metadata(&settings.node)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    {
        return Err("preflight_agent_node_missing");
    }
    if !settings.entry.is_file() {
        return Err("preflight_agent_entry_missing");
    }
    let package = settings
        .entry
        .ancestors()
        .find(|dir| dir.join("package.json").is_file());
    let installed = package.is_some_and(|package| {
        package
            .join("node_modules/@earendil-works/pi-coding-agent/package.json")
            .is_file()
    });
    if !installed {
        return Err("preflight_agent_modules_missing");
    }
    // The agent reads `<lane>.md` from `--prompts`, or from its package's
    // `prompts/`; a lane without one fails every turn. Autonomous research
    // turns also load `<prompts>/tasks/<name>.md` on every step.
    let prompts = settings.prompts_dir();
    if !prompts.is_some_and(|dir| {
        settings
            .lanes
            .keys()
            .all(|lane| dir.join(format!("{}.md", lane.as_str())).is_file())
            && REQUIRED_TASKS.iter().all(|name| {
                fs::read_to_string(dir.join("tasks").join(format!("{name}.md")))
                    .is_ok_and(|text| !text.trim().is_empty())
            })
    }) {
        return Err("preflight_agent_prompts_missing");
    }
    Ok(())
}

/// What a model failure strands: the night's autoresearch plan step, which
/// runs on its own model rather than a lane's.
const PLAN_STEP: &str = "autoresearch_plan";

/// Which configured lanes depend on each model, plus the autoresearch plan
/// step. The agent answers one query per distinct model, and a missing
/// credential names the lanes it strands.
fn lane_models(
    settings: &AgentSettings,
    plan: Option<&ModelSpec>,
) -> BTreeMap<(String, String), BTreeSet<&'static str>> {
    let mut models = BTreeMap::new();
    let lanes = settings.lanes.iter().flat_map(|(lane, settings)| {
        std::iter::once(&settings.model)
            .chain(&settings.fallback)
            .map(|model| (lane.as_str(), model))
    });
    for (user, model) in lanes.chain(plan.map(|model| (PLAN_STEP, model))) {
        models
            .entry((model.provider.clone(), model.id.clone()))
            .or_insert_with(BTreeSet::new)
            .insert(user);
    }
    models
}

/// Ask the agent which configured models it knows and has a credential for.
/// A failed plan model check refuses the config. Credential failures for
/// lane-only models degrade the lanes that use them. The agent answers one
/// entry per queried model, in order.
fn agent_credentials(
    settings: &AgentSettings,
    plan: Option<&ModelSpec>,
) -> Result<Option<Degraded>, &'static str> {
    let models = lane_models(settings, plan);
    let every_lane = || Degraded::every_lane("preflight_agent_check_failed", settings);
    let query: Vec<_> = models
        .keys()
        .map(|(provider, id)| serde_json::json!({"provider":provider,"id":id}))
        .collect();
    let check = crate::runtime::agent::command(settings)
        .arg("--check")
        .arg(serde_json::Value::from(query).to_string())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<AgentCheckReply>(&output.stdout).ok())
        .filter(|check| check.models.len() == models.len());
    let Some(check) = check else {
        return Ok(Some(every_lane()));
    };
    let mut degraded: Option<Degraded> = None;
    for (((_, _), lanes), reply) in models.iter().zip(check.models.iter()) {
        let code = match (reply.known, reply.auth, lanes.contains(PLAN_STEP)) {
            (true, true, _) => continue,
            (false, _, true) => return Err("preflight_autoresearch_plan_model_unknown"),
            (true, false, true) => return Err("preflight_autoresearch_plan_auth_missing"),
            (false, _, false) => "preflight_agent_model_unknown",
            (true, false, false) => "preflight_agent_auth_missing",
        };
        let entry = degraded.get_or_insert(Degraded::new(code));
        entry
            .lanes
            .extend(lanes.iter().map(|lane| (*lane).to_owned()));
    }
    if let Some(finding) = &mut degraded {
        finding.lanes.sort();
        finding.lanes.dedup();
    }
    Ok(degraded)
}

/// Every lane needs the install, its prompt and a writable agent directory.
fn agent(settings: &AgentSettings, plan: Option<&ModelSpec>) -> Result<AgentCheck, &'static str> {
    if let Err(code) = agent_install(settings) {
        return Ok(AgentCheck::degraded(settings, code));
    }
    let (dir, uid) = match writable(&settings.agent_dir, "preflight_agent_dir_not_writable") {
        Ok(found) => found,
        Err(code) => return Ok(AgentCheck::degraded(settings, code)),
    };
    if !fs::metadata(&dir).is_ok_and(|meta| meta.uid() == uid) {
        return Ok(AgentCheck::degraded(
            settings,
            "preflight_agent_dir_not_owned",
        ));
    }
    Ok(AgentCheck {
        dir: Some(dir),
        degraded: agent_credentials(settings, plan)?,
    })
}

fn inspect(config: &Path, unit: Option<&Path>) -> Result<Vec<Degraded>, &'static str> {
    let paths: Paths =
        serde_json::from_slice(&fs::read(config).map_err(|_| "preflight_config_unreadable")?)
            .map_err(|_| "preflight_config_invalid")?;
    let home = std::env::var("HOME").map_err(|_| "preflight_home_unavailable")?;
    let root = paths
        .sessions_root
        .unwrap_or_else(|| PathBuf::from(&home).join("nivra-data/sessions"));
    let journal = paths
        .read_journal
        .parent()
        .ok_or("preflight_path_invalid")?;
    let required: [(&Path, &str); 3] = [
        (&paths.directory, "preflight_legacy_not_writable"),
        (&root, "preflight_sessions_not_writable"),
        (journal, "preflight_journal_dir_not_writable"),
    ];
    let mut resolved: Vec<(PathBuf, bool)> = Vec::new();
    for (path, code) in required {
        resolved.push((writable(path, code)?.0, false));
    }
    // Agent issues normally degrade the lanes. A credential check that
    // rejects the configured night plan model refuses the config.
    let mut degraded = Vec::new();
    if let Some(planner) = paths.planner {
        let loaded = serde_json::from_value::<crate::runtime::planner::PlannerConfig>(planner)
            .map_err(|_| -> Box<dyn std::error::Error> { "planner_config_invalid".into() })
            .and_then(|planner| planner.validate().map(|()| planner));
        let planner = match loaded {
            Ok(planner) => Some(planner),
            Err(_) => {
                degraded.push(Degraded::new("preflight_planner_config_invalid"));
                None
            }
        };
        if let Some(research) = planner.as_ref().and_then(|p| p.research_tools.as_ref()) {
            // Registered research bytes are reviewed inputs. Check them before a
            // post-close review call instead of discovering a stale path later.
            if let Err(code) = crate::runtime::harness::validate_research_files(research) {
                degraded.push(Degraded::new(code));
            }
        }
        if let Some(settings) = planner.as_ref().and_then(|p| p.agent.as_ref()) {
            let plan = planner.as_ref().and_then(|p| p.autoresearch_plan_model());
            let check = agent(settings, plan)?;
            if let Some(dir) = check.dir {
                resolved.push((dir, true));
            }
            degraded.extend(check.degraded);
        }
    }
    let coverage = if let Some(unit) = unit {
        let text = fs::read_to_string(unit).map_err(|_| "preflight_unit_unreadable")?;
        let mut service = false;
        let mut values = String::new();
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                service = line == "[Service]";
            }
            if service && let Some(value) = line.strip_prefix("ReadWritePaths=") {
                if value.is_empty() {
                    values.clear();
                } else {
                    values.push(' ');
                    values.push_str(value);
                }
            }
        }
        Some(values)
    } else if std::env::var_os("INVOCATION_ID").is_some() {
        let output = Command::new("systemctl")
            .args([
                "--user",
                "show",
                "nivra-paper.service",
                "--property=ReadWritePaths",
                "--value",
            ])
            .output()
            .map_err(|_| "preflight_unit_query_failed")?;
        if !output.status.success() {
            return Err("preflight_unit_query_failed");
        }
        Some(String::from_utf8(output.stdout).map_err(|_| "preflight_unit_query_failed")?)
    } else {
        None
    };
    if let Some(coverage) = coverage {
        let allowed = grants(&coverage, &home)?;
        for (path, lane) in &resolved {
            if allowed.iter().any(|a| path.starts_with(a)) {
                continue;
            }
            if *lane {
                degraded.push(Degraded::new("preflight_agent_dir_uncovered"));
                continue;
            }
            return Err("preflight_unit_path_uncovered");
        }
    }
    Ok(degraded)
}
/// Calendar expiry is a warning, never a degraded lane or a refused start;
/// the controller still queues its own alert and refuses uncovered dates.
fn calendar_warning(config: &Path) -> Option<String> {
    match crate::runtime::preflight_calendar_coverage(config) {
        Ok(Some(coverage)) if coverage.expired || coverage.expiring => {
            let code = if coverage.expired {
                "calendar_coverage_expired"
            } else {
                "calendar_coverage_expiring"
            };
            Some(format!(
                "preflight_warning code={code} source={} covered_to={} days_remaining={}",
                coverage.source, coverage.covered_to, coverage.days_remaining
            ))
        }
        Ok(_) => None,
        Err(code) => Some(format!("preflight_warning code={code}")),
    }
}
pub fn entry(config: &Path, unit: Option<&Path>) -> ExitCode {
    match inspect(config, unit) {
        Ok(degraded) => {
            for finding in &degraded {
                if finding.lanes.is_empty() {
                    eprintln!("preflight_degraded code={}", finding.code);
                } else {
                    eprintln!(
                        "preflight_degraded code={} lanes={}",
                        finding.code,
                        finding.lanes.join(",")
                    );
                }
            }
            if let Some(warning) = calendar_warning(config) {
                eprintln!("{warning}");
            }
            println!("preflight_ok");
            ExitCode::SUCCESS
        }
        Err(code) => {
            eprintln!("{code}");
            ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_and_unit_coverage_fail_closed_without_touching_journal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let journal = root.join("journal");
        fs::write(&journal, "original").unwrap();
        let config = root.join("config.json");
        fs::write(
            &config,
            serde_json::to_vec(
                &serde_json::json!({"directory":root,"sessions_root":root,"read_journal":journal}),
            )
            .unwrap(),
        )
        .unwrap();
        let unit = root.join("paper.service");
        fs::write(
            &unit,
            format!("[Service]\nReadWritePaths={}\n", root.display()),
        )
        .unwrap();
        assert_eq!(inspect(&config, Some(&unit)), Ok(vec![]));
        // A missing optional entry grants nothing; a missing required one refuses.
        let missing = root.join("absent-research");
        fs::write(
            &unit,
            format!(
                "[Service]\nReadWritePaths={}\nReadWritePaths=-{}\n",
                root.display(),
                missing.display()
            ),
        )
        .unwrap();
        assert_eq!(inspect(&config, Some(&unit)), Ok(vec![]));
        fs::write(
            &unit,
            format!(
                "[Service]\nReadWritePaths={} {}\n",
                root.display(),
                missing.display()
            ),
        )
        .unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            Err("preflight_path_unavailable")
        );
        fs::write(&unit, "[Service]\nReadWritePaths=/tmp\nReadWritePaths=\n").unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            Err("preflight_unit_path_uncovered")
        );
        fs::write(&config, serde_json::to_vec(&serde_json::json!({"directory":journal,"sessions_root":root,"read_journal":journal})).unwrap()).unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            Err("preflight_legacy_not_writable")
        );
        for (field, code) in [
            ("sessions_root", "preflight_sessions_not_writable"),
            ("read_journal", "preflight_journal_dir_not_writable"),
        ] {
            let mut value =
                serde_json::json!({"directory":root,"sessions_root":root,"read_journal":journal});
            value[field] = serde_json::json!(root.join("missing").join("file"));
            fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
            assert_eq!(inspect(&config, Some(&unit)), Err(code));
        }
        fs::write(
            &unit,
            format!("[Service]\nReadWritePaths={}\n", root.display()),
        )
        .unwrap();
        let code = root.join("analysis.luau");
        let runtime = root.join("nivra-analysis");
        let input = root.join("dataset.json");
        fs::write(&code, b"-- fixture\n").unwrap();
        fs::write(&runtime, b"runtime-fixture").unwrap();
        fs::write(&input, b"input-fixture").unwrap();
        let sha = nivra_core::hash::sha256_hex;
        let with_planner = root.join("config-planner.json");
        let write_planner = |runtime: &Path, runtime_sha: &str| {
            fs::write(
                &with_planner,
                serde_json::to_vec(&serde_json::json!({
                "directory":root,"sessions_root":root,"read_journal":journal,
                "planner":{
                    "enabled":false,
                    "research_tools":{
                        "queue":root.join("research.sqlite"),
                        "stage_root":root.join("research-stage"),
                        "registrations":[{
                            "analysis_id":"shared_core_backtest",
                            "dataset_id":"synthetic_no_quotes_fixture",
                            "code_file":code,"runtime_file":runtime,"input_file":input,
                            "code_sha256":sha(b"-- fixture\n"),
                            "runtime_sha256":runtime_sha,
                            "input_sha256":sha(b"input-fixture"),
                            "memory_bytes":67108864,"wall_millis":5000,
                            "limits":{"cpu_millis":1000,"tasks":2,"workspace_bytes":1048576,"file_bytes":65536}
                        }]
                    }
                }}))
                .unwrap(),
            )
            .unwrap();
        };
        write_planner(&runtime, &sha(b"runtime-fixture"));
        assert_eq!(inspect(&with_planner, Some(&unit)), Ok(vec![]));
        // A stale research input degrades the review lane; it never stops a
        // controller that has open positions to protect.
        write_planner(&root.join("stale-nivra-analysis"), &sha(b"runtime-fixture"));
        assert_eq!(
            inspect(&with_planner, Some(&unit)),
            Ok(vec![Degraded::new("research_runtime_unreadable")])
        );
        fs::write(root.join("stale-nivra-analysis"), b"replaced").unwrap();
        assert_eq!(
            inspect(&with_planner, Some(&unit)),
            Ok(vec![Degraded::new("research_registered_bytes_changed")])
        );
        assert_eq!(fs::read_to_string(journal).unwrap(), "original");
    }

    #[test]
    fn preflight_degrades_unavailable_lanes_and_refuses_an_invalid_plan_model() {
        let dir = tempfile::tempdir().unwrap();
        let pi = tempfile::tempdir().unwrap();
        let (root, agent_dir) = (dir.path(), pi.path());
        let journal = root.join("journal");
        fs::write(&journal, "original").unwrap();
        let package = root.join("agent");
        let modules = package.join("node_modules/@earendil-works/pi-coding-agent");
        fs::create_dir_all(&modules).unwrap();
        fs::write(package.join("package.json"), "{}").unwrap();
        fs::write(modules.join("package.json"), "{}").unwrap();
        let prompts = package.join("prompts");
        fs::create_dir(&prompts).unwrap();
        fs::write(prompts.join("desk.md"), "plan").unwrap();
        fs::write(prompts.join("review.md"), "review").unwrap();
        let tasks = prompts.join("tasks");
        fs::create_dir(&tasks).unwrap();
        for name in REQUIRED_TASKS {
            fs::write(tasks.join(format!("{name}.md")), "task").unwrap();
        }
        // `sh` stands in for node; the entry records its query and replies.
        let entry = package.join("main.js");
        fs::write(
            &entry,
            "printf '%s' \"$4\" > \"$2/query.json\"; cat \"$2/check.json\"\n",
        )
        .unwrap();
        let config = root.join("config.json");
        let write_planner = |node: &Path| {
            let lane = serde_json::json!({
                "model":{"provider":"openai-codex","id":"gpt-6.1-sol"},
                "fallback":{"provider":"mistral","id":"deepseek-v4-1-flash-1017","thinking":"high"},
                "daily_calls":10,"daily_cost_usd":1.0
            });
            fs::write(
                &config,
                serde_json::json!({"directory":root,"sessions_root":root,"read_journal":journal,
                    "planner":{"enabled":true,"agent":{"mode":"paper","node":node,"entry":entry,
                    "agent_dir":agent_dir,"lanes":{"desk":lane,"review":lane}},
                    "autoresearch":{"plan":{"model":{"provider":"openai-codex","id":"gpt-6.3-astra"}}}}})
                .to_string(),
            )
            .unwrap();
        };
        write_planner(Path::new("/bin/sh"));
        let unit = root.join("paper.service");
        let grant = |paths: &[&Path]| {
            let paths: Vec<_> = paths.iter().map(|p| p.display().to_string()).collect();
            fs::write(
                &unit,
                format!("[Service]\nReadWritePaths={}\n", paths.join(" ")),
            )
            .unwrap();
        };
        grant(&[root, agent_dir]);
        // One reply per queried model, in query order: the fallback, the lane
        // model, then the autoresearch plan model.
        let reply_each = |models: [(bool, bool); 3]| {
            let models: Vec<_> = models
                .iter()
                .map(|(known, auth)| serde_json::json!({"known":known,"auth":auth}))
                .collect();
            fs::write(
                agent_dir.join("check.json"),
                serde_json::json!({ "models": models }).to_string(),
            )
            .unwrap();
        };
        let reply =
            |known: bool, auth: bool| reply_each([(true, true), (known, auth), (true, true)]);
        reply(true, true);
        assert_eq!(inspect(&config, Some(&unit)), Ok(vec![]));
        let query: serde_json::Value =
            serde_json::from_slice(&fs::read(agent_dir.join("query.json")).unwrap()).unwrap();
        assert_eq!(
            query,
            serde_json::json!([{"provider":"mistral","id":"deepseek-v4-1-flash-1017"},
                {"provider":"openai-codex","id":"gpt-6.1-sol"},
                {"provider":"openai-codex","id":"gpt-6.3-astra"}])
        );
        // An unknown or unauthenticated plan model refuses the config.
        for (reply, code) in [
            ((false, true), "preflight_autoresearch_plan_model_unknown"),
            ((true, false), "preflight_autoresearch_plan_auth_missing"),
        ] {
            reply_each([(true, true), (true, true), reply]);
            assert_eq!(inspect(&config, Some(&unit)), Err(code));
        }
        // Disabling `autoresearch.plan` keeps the saved model block without
        // querying or requiring its provider credentials during preflight.
        {
            let mut disabled: serde_json::Value =
                serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
            disabled["planner"]["autoresearch"]["plan"]["enabled"] = serde_json::json!(false);
            fs::write(&config, disabled.to_string()).unwrap();
            fs::write(
                agent_dir.join("check.json"),
                serde_json::json!({ "models": [{"known":true,"auth":true},{"known":true,"auth":true}] })
                    .to_string(),
            )
            .unwrap();
            assert_eq!(inspect(&config, Some(&unit)), Ok(vec![]));
            let query: serde_json::Value =
                serde_json::from_slice(&fs::read(agent_dir.join("query.json")).unwrap()).unwrap();
            assert_eq!(
                query,
                serde_json::json!([{"provider":"mistral","id":"deepseek-v4-1-flash-1017"},
                    {"provider":"openai-codex","id":"gpt-6.1-sol"}])
            );
            write_planner(Path::new("/bin/sh"));
        }
        reply(true, true);
        // The book's directories are what protection needs; a unit that does not
        // grant them still refuses to start.
        grant(&[agent_dir]);
        assert_eq!(
            inspect(&config, Some(&unit)),
            Err("preflight_unit_path_uncovered")
        );
        // An uncovered agent directory only strands the lanes that write it.
        grant(&[root]);
        assert_eq!(
            inspect(&config, Some(&unit)),
            Ok(vec![Degraded::new("preflight_agent_dir_uncovered")])
        );
        grant(&[root, agent_dir]);
        let both = |code: &str| {
            Ok(vec![Degraded {
                code: code.into(),
                lanes: vec!["desk".into(), "review".into()],
            }])
        };
        // T1.7: a missing model credential degrades the lanes that use it. It
        // never keeps a restarted controller from protecting open positions.
        reply(true, false);
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_auth_missing")
        );
        reply(false, true);
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_model_unknown")
        );
        fs::write(agent_dir.join("check.json"), "not json").unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_check_failed")
        );
        fs::set_permissions(agent_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let readonly = inspect(&config, Some(&unit));
        fs::set_permissions(agent_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(readonly, both("preflight_agent_dir_not_writable"));
        // Missing or empty autonomous task prompts degrade the lanes too.
        fs::write(tasks.join("autoresearch_goal_continuing.md"), "   \n").unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_prompts_missing")
        );
        fs::write(tasks.join("autoresearch_goal_continuing.md"), "task").unwrap();
        fs::remove_file(tasks.join("skill_review.md")).unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_prompts_missing")
        );
        fs::write(tasks.join("skill_review.md"), "task").unwrap();
        fs::remove_file(prompts.join("review.md")).unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_prompts_missing")
        );
        fs::remove_file(modules.join("package.json")).unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_modules_missing")
        );
        fs::remove_file(&entry).unwrap();
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_entry_missing")
        );
        write_planner(&root.join("missing-node"));
        assert_eq!(
            inspect(&config, Some(&unit)),
            both("preflight_agent_node_missing")
        );
        assert_eq!(fs::read_to_string(journal).unwrap(), "original");
    }
}
