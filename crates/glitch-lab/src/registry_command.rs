use std::{error::Error, fs, io::Write, path::Path, time::SystemTime};

use glitch_store::{ArtifactStore, Registry};
use serde_json::{Map, Value, json};

use crate::{
    declaration,
    evidence::{
        TrialLedger,
        dashboard::{self, LinkTarget},
    },
    study::StudyDeclaration,
};

const REGISTRY: &str = "registry.sqlite3";

const USAGES: &[(&str, &str)] = &[
    ("init", "glitch-lab init [--home PATH] [--json]"),
    (
        "declare",
        "glitch-lab declare STUDY.toml [--home PATH] [--json]",
    ),
    ("plan", "glitch-lab plan STUDY_ID [--home PATH] [--json]"),
    (
        "ledger",
        "glitch-lab ledger STUDY_ID [--home PATH] [--export PATH] [--json]",
    ),
    (
        "link-strategy",
        "glitch-lab link-strategy RECORD_ID --kind run|ledger|inspection --strategy STRATEGY_ID [--home PATH] [--json]",
    ),
    ("replay-binary-book", crate::binary_replay::USAGE),
    ("verify", "glitch-lab verify [--home PATH] [--json]"),
];

pub fn usage_lines() -> impl Iterator<Item = &'static str> {
    USAGES.iter().map(|(_, usage)| *usage)
}

pub fn dispatch(command: &str, args: &[String]) -> Option<Result<String, Box<dyn Error>>> {
    let (_, usage) = USAGES.iter().find(|(name, _)| *name == command)?;
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        return Some(Ok(format!("Usage: {usage}\n")));
    }
    if command == "replay-binary-book" {
        return Some(crate::binary_replay::command(args));
    }
    Some(run(command, args, usage))
}

fn run(command: &str, args: &[String], usage: &str) -> Result<String, Box<dyn Error>> {
    let mut home = None;
    let mut export = None;
    let mut as_json = false;
    let mut target = None;
    let mut strategy = None;
    let mut kind = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg {
            "--home" if home.is_none() => home = Some(path_argument(args.next(), usage)?),
            "--export" if command == "ledger" && export.is_none() => {
                export = Some(path_argument(args.next(), usage)?);
            }
            "--strategy" if command == "link-strategy" && strategy.is_none() => {
                strategy = Some(args.next().ok_or(usage)?);
            }
            "--kind" if command == "link-strategy" && kind.is_none() => {
                kind = Some(match args.next() {
                    Some("run") => LinkTarget::Run,
                    Some("ledger") => LinkTarget::Ledger,
                    Some("inspection") => LinkTarget::Inspection,
                    _ => return Err(format!("Usage: {usage}").into()),
                });
            }
            "--json" if !as_json => as_json = true,
            value
                if !value.starts_with('-')
                    && target.is_none()
                    && matches!(command, "declare" | "plan" | "ledger" | "link-strategy") =>
            {
                target = Some(value);
            }
            _ => return Err(format!("Usage: {usage}").into()),
        }
    }

    let home = home.unwrap_or_else(|| Path::new("reports/lab"));
    let registry = home.join(REGISTRY);
    let artifact_dir = home.join("artifacts");
    let artifacts = ArtifactStore::new(&artifact_dir);
    let report = match (command, target) {
        ("init", None) => {
            fs::create_dir_all(home)?;
            Registry::open_rw(&registry)?;
            fs::create_dir_all(&artifact_dir)?;
            json!({"status": "initialized", "registry": registry})
        }
        ("declare", Some(path)) => {
            let study = StudyDeclaration::from_toml(&fs::read_to_string(path)?)?;
            Registry::open_ro(&registry)?;
            declaration::publish_now(&registry, &artifacts, &study)?;
            plan(&study)?
        }
        ("plan" | "ledger", Some(id)) => {
            let db = Registry::open_ro(&registry)?;
            let studies = declaration::load_published(&db, &artifacts, Some(id))?;
            let [study] = studies.as_slice() else {
                return Err("expected one published declaration".into());
            };
            if command == "ledger" {
                ledger(&registry, study, export)?
            } else {
                plan(study)?
            }
        }
        ("link-strategy", Some(record)) => {
            let strategy = strategy.ok_or(usage)?;
            let kind = kind.ok_or(usage)?;
            if !registry.is_file() {
                return Err("expected an initialized registry".into());
            }
            let mut db = Registry::open_rw(&registry)?;
            let now = i64::try_from(
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_millis(),
            )?;
            dashboard::link_strategy(&mut db, now, strategy, kind, record.parse()?)?;
            json!({"status": "linked", "strategy_id": strategy, "record_id": record, "kind": kind})
        }
        ("verify", None) => {
            let db = Registry::open_ro(&registry)?;
            db.verify()?;
            let studies = declaration::load_published(&db, &artifacts, None)?;
            json!({"status": "verified", "registry": registry, "declarations_checked": studies.len()})
        }
        _ => return Err(format!("Usage: {usage}").into()),
    };

    if !as_json && let Some(status) = report.get("status").and_then(Value::as_str) {
        return Ok(format!("{status}: {}\n", registry.display()));
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&report)?))
}

fn path_argument<'a>(arg: Option<&'a str>, usage: &str) -> Result<&'a Path, Box<dyn Error>> {
    match arg {
        Some(path) if !path.is_empty() && !path.starts_with('-') => Ok(Path::new(path)),
        _ => Err(format!("Usage: {usage}").into()),
    }
}

fn plan(study: &StudyDeclaration) -> Result<Value, serde_json::Error> {
    let mut report = metadata(study);
    report.insert("trial_arithmetic".into(), json!(study.trial_arithmetic()));
    report.insert("cells".into(), serde_json::to_value(study.cells())?);
    report.insert(
        "declaration".into(),
        serde_json::from_str(study.canonical_json())?,
    );
    Ok(Value::Object(report))
}

fn metadata(study: &StudyDeclaration) -> Map<String, Value> {
    let declared = study.declared_trial_count();
    Map::from_iter([
        ("study_id".into(), json!(study.id())),
        ("declaration_sha256".into(), json!(study.sha256())),
        ("n_declared".into(), json!(declared)),
        (
            "n_total".into(),
            json!(
                study
                    .inherited_trial_count()
                    .map(|inherited| u64::from(declared) + u64::from(inherited))
            ),
        ),
        ("live_eligible".into(), json!(false)),
    ])
}

fn ledger(
    registry: &Path,
    study: &StudyDeclaration,
    export: Option<&Path>,
) -> Result<Value, Box<dyn Error>> {
    let reader = TrialLedger::read_only(registry, study)?;
    let mut snapshot: Map<String, Value> = serde_json::from_str(&reader.audit_snapshot()?)?;
    snapshot.append(&mut metadata(study));
    let report = Value::Object(snapshot);

    if let Some(path) = export {
        let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let mut staged = tempfile::NamedTempFile::new_in(parent.unwrap_or_else(|| Path::new(".")))?;
        serde_json::to_writer_pretty(&mut staged, &report)?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        staged.persist_noclobber(path)?;
    }
    Ok(report)
}
