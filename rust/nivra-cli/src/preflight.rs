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
use crate::runtime::agent::AgentSettings;
use chrono::NaiveDate;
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
    planner_config: Option<PathBuf>,
    #[serde(default)]
    session: Option<NaiveDate>,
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
    // `prompts/`; a lane without one fails every turn.
    let prompts = settings
        .prompts
        .clone()
        .or_else(|| package.map(|package| package.join("prompts")));
    if !prompts.is_some_and(|dir| {
        settings
            .lanes
            .keys()
            .all(|lane| dir.join(format!("{}.md", lane.as_str())).is_file())
    }) {
        return Err("preflight_agent_prompts_missing");
    }
    Ok(())
}

/// Which configured lanes depend on each model. The agent answers one query
/// per distinct model, and a missing credential names the lanes it strands.
fn lane_models(settings: &AgentSettings) -> BTreeMap<(String, String), BTreeSet<&'static str>> {
    let mut models = BTreeMap::new();
    for (lane, settings) in &settings.lanes {
        for model in std::iter::once(&settings.model).chain(&settings.fallback) {
            models
                .entry((model.provider.clone(), model.id.clone()))
                .or_insert_with(BTreeSet::new)
                .insert(lane.as_str());
        }
    }
    models
}

/// Ask the agent which configured models it knows and has a credential for.
/// A model without one strands exactly the lanes that use it. The reply is
/// positional: the agent answers one entry per queried model, in order.
fn agent_credentials(settings: &AgentSettings) -> Result<(), Degraded> {
    let models = lane_models(settings);
    let every_lane = || Degraded::every_lane("preflight_agent_check_failed", settings);
    let query: Vec<_> = models
        .keys()
        .map(|(provider, id)| serde_json::json!({"provider":provider,"id":id}))
        .collect();
    let output = crate::runtime::agent::command(settings)
        .arg("--check")
        .arg(serde_json::Value::from(query).to_string())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|_| every_lane())?;
    let check: AgentCheckReply = serde_json::from_slice(&output.stdout)
        .ok()
        .filter(|check: &AgentCheckReply| {
            output.status.success() && check.models.len() == models.len()
        })
        .ok_or_else(every_lane)?;
    let mut degraded: Option<Degraded> = None;
    for (((_, _), lanes), reply) in models.iter().zip(check.models.iter()) {
        let code = match (reply.known, reply.auth) {
            (true, true) => continue,
            (false, _) => "preflight_agent_model_unknown",
            (true, false) => "preflight_agent_auth_missing",
        };
        let entry = degraded.get_or_insert(Degraded::new(code));
        entry
            .lanes
            .extend(lanes.iter().map(|lane| (*lane).to_owned()));
    }
    match degraded {
        Some(mut degraded) => {
            degraded.lanes.sort();
            degraded.lanes.dedup();
            Err(degraded)
        }
        None => Ok(()),
    }
}

/// Every lane needs the install, its prompt and a writable agent directory.
/// A missing one degrades the lanes; the controller still protects the book.
fn agent(settings: &AgentSettings) -> AgentCheck {
    if let Err(code) = agent_install(settings) {
        return AgentCheck::degraded(settings, code);
    }
    let (dir, uid) = match writable(&settings.agent_dir, "preflight_agent_dir_not_writable") {
        Ok(found) => found,
        Err(code) => return AgentCheck::degraded(settings, code),
    };
    if !fs::metadata(&dir).is_ok_and(|meta| meta.uid() == uid) {
        return AgentCheck::degraded(settings, "preflight_agent_dir_not_owned");
    }
    AgentCheck {
        dir: Some(dir),
        degraded: agent_credentials(settings).err(),
    }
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
    // Everything below runs one lane or one research turn. The controller
    // protects open positions at its deterministic exits without any of it, so
    // a missing model, prompt or credential is reported and never fatal.
    let mut degraded = Vec::new();
    if let Some(planner) = paths.planner_config.as_deref() {
        let loaded = match paths.session {
            Some(session) => {
                crate::runtime::planner::PlannerConfig::load_for_session(planner, session)
            }
            None => crate::runtime::planner::PlannerConfig::load(planner),
        };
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
        if let Some(env) = planner.as_ref().and_then(|p| p.research_env.as_ref())
            && nivra_sandbox::env::verified_site_packages(&env.env_dir, env.env_sha256.as_deref())
                .is_err()
        {
            degraded.push(Degraded::new("preflight_research_env_unavailable"));
        }
        if let Some(settings) = planner.as_ref().and_then(|p| p.agent.as_ref()) {
            let check = agent(settings);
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
        let code = root.join("analysis.py");
        let runtime = root.join("nivra-analysis");
        let input = root.join("dataset.json");
        fs::write(&code, b"print('fixture')\n").unwrap();
        fs::write(&runtime, b"runtime-fixture").unwrap();
        fs::write(&input, b"input-fixture").unwrap();
        let sha = |bytes: &[u8]| {
            use sha2::{Digest, Sha256};
            Sha256::digest(bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let planner = root.join("planner.json");
        let write_planner = |runtime: &Path, runtime_sha: &str| {
            fs::write(
                &planner,
                serde_json::to_vec(&serde_json::json!({
                    "enabled":false,
                    "research_tools":{
                        "queue":root.join("research.sqlite"),
                        "stage_root":root.join("research-stage"),
                        "registrations":[{
                            "analysis_id":"shared_core_backtest",
                            "dataset_id":"synthetic_no_quotes_fixture",
                            "code_file":code,"runtime_file":runtime,"input_file":input,
                            "code_sha256":sha(b"print('fixture')\n"),
                            "runtime_sha256":runtime_sha,
                            "input_sha256":sha(b"input-fixture"),
                            "memory_bytes":67108864,"wall_millis":5000,
                            "limits":{"cpu_millis":1000,"tasks":2,"workspace_bytes":1048576,"file_bytes":65536}
                        }]
                    }
                }))
                .unwrap(),
            )
            .unwrap();
        };
        let with_planner = root.join("config-planner.json");
        fs::write(
            &with_planner,
            serde_json::to_vec(&serde_json::json!({
                "directory":root,"sessions_root":root,"read_journal":journal,
                "planner_config":planner.clone(),"session":"2026-10-16"
            }))
            .unwrap(),
        )
        .unwrap();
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
    fn a_missing_agent_or_credential_degrades_lanes_and_never_stops_the_controller() {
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
        fs::write(prompts.join("equity.md"), "plan").unwrap();
        fs::write(prompts.join("review.md"), "review").unwrap();
        // `sh` stands in for node; the entry records its query and replies.
        let entry = package.join("main.js");
        fs::write(
            &entry,
            "printf '%s' \"$4\" > \"$2/query.json\"; cat \"$2/check.json\"\n",
        )
        .unwrap();
        let planner = root.join("planner.json");
        let write_planner = |node: &Path| {
            let lane = serde_json::json!({
                "model":{"provider":"openai-codex","id":"gpt-6.1-sol"},
                "fallback":{"provider":"mistral","id":"deepseek-v4-1-flash-1017","thinking":"high"},
                "daily_calls":10,"daily_cost_usd":1.0
            });
            fs::write(
                &planner,
                serde_json::json!({"enabled":true,"agent":{"mode":"paper","node":node,"entry":entry,
                    "agent_dir":agent_dir,"lanes":{"equity":lane,"review":lane}}})
                .to_string(),
            )
            .unwrap();
        };
        write_planner(Path::new("/bin/sh"));
        let config = root.join("config.json");
        fs::write(
            &config,
            serde_json::json!({"directory":root,"sessions_root":root,"read_journal":journal,
                "planner_config":planner})
            .to_string(),
        )
        .unwrap();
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
        let reply = |known: bool, auth: bool| {
            fs::write(
                agent_dir.join("check.json"),
                serde_json::json!({"models":[{"known":true,"auth":true},{"known":known,"auth":auth}]})
                    .to_string(),
            )
            .unwrap();
        };
        reply(true, true);
        assert_eq!(inspect(&config, Some(&unit)), Ok(vec![]));
        let query: serde_json::Value =
            serde_json::from_slice(&fs::read(agent_dir.join("query.json")).unwrap()).unwrap();
        assert_eq!(
            query,
            serde_json::json!([{"provider":"mistral","id":"deepseek-v4-1-flash-1017"},
                {"provider":"openai-codex","id":"gpt-6.1-sol"}])
        );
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
                lanes: vec!["equity".into(), "review".into()],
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
