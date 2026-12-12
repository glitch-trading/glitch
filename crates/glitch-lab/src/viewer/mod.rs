mod api;
mod calibration;
mod coverage;
mod funnel;
mod http;
mod maker;
mod paper;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, fs, io, net::SocketAddr, path::Path};

use glitch_store::{Registry, Table};
use glitch_web::WebBundle;
use serde_json::json;

use self::api::{LedgerEntry, RunSummary};

use crate::{
    catalog::{ArchiveMetadata, Catalog},
    compare::{Comparison, ComparisonError},
    evidence::{archive_unverified, unverified},
    runner::{Outcome, read_declaration, read_outcomes, validate_evaluator_digest},
    series_quality::Report,
};

pub use funnel::funnel_html;
pub use http::parse_bind;
pub use maker::maker_competition_html;

pub const SERVE_USAGE: &str = "glitch-lab serve REGISTRY [--bind IP:PORT] [--code-sha256 HASH] [--comparison INPUT] [--series-archive INPUT] [--maker-competition INPUT] [--web-dir DIR] [--proxy-host DNS --proxy-token-file FILE]";

pub fn serve_command(
    args: &[String],
    keep_running: impl FnMut() -> bool,
) -> Result<(), ViewerError> {
    let Some((registry, options)) = args
        .split_first()
        .filter(|(path, _)| !path.starts_with('-'))
    else {
        return Err(ViewerError::Usage);
    };
    let mut bind = None;
    let mut code = None;
    let mut comparison = None;
    let mut archive = None;
    let mut competition = None;
    let mut web_dir = None;
    let mut proxy_host = None;
    let mut proxy_token_file = None;
    for option in options.chunks(2) {
        let [key, value] = option else {
            return Err(ViewerError::Usage);
        };
        if value.starts_with('-') {
            return Err(ViewerError::Usage);
        }
        let slot = match key.as_str() {
            "--bind" => &mut bind,
            "--code-sha256" => &mut code,
            "--comparison" => &mut comparison,
            "--series-archive" => &mut archive,
            "--maker-competition" => &mut competition,
            "--web-dir" => &mut web_dir,
            "--proxy-host" => &mut proxy_host,
            "--proxy-token-file" => &mut proxy_token_file,
            _ => return Err(ViewerError::Usage),
        };
        if slot.replace(value.as_str()).is_some() {
            return Err(ViewerError::Usage);
        }
    }
    let bind = bind.unwrap_or("127.0.0.1:8080");
    let (bind, proxy) = match (proxy_host, proxy_token_file) {
        (None, None) => (parse_bind(bind)?, None),
        (Some(host), Some(file)) if glitch_web::valid_proxy_host(host) => {
            let addr: SocketAddr = bind.parse().map_err(|_| ViewerError::Usage)?;
            if addr.ip() != std::net::Ipv4Addr::UNSPECIFIED {
                return Err(ViewerError::Usage);
            }
            let token = glitch_web::read_proxy_token(Path::new(file))?;
            (addr, Some(http::Proxy { host, token }))
        }
        _ => return Err(ViewerError::Usage),
    };
    let path = Path::new(registry);
    let mut viewer = Viewer::open_with_archive(
        path,
        code,
        comparison.map(Path::new),
        archive.map(Path::new),
        competition.map(Path::new),
    )?;
    if let Some(web_dir) = web_dir {
        viewer.enable_web(Path::new(web_dir))?;
    }
    Ok(http::serve(&viewer, bind, proxy.as_ref(), keep_running)?)
}

#[derive(Debug, thiserror::Error)]
pub enum ViewerError {
    #[error("Usage: {SERVE_USAGE}")]
    Usage,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Registry(#[from] glitch_store::Error),
    #[error(transparent)]
    Study(#[from] crate::StudyError),
    #[error(transparent)]
    Comparison(#[from] ComparisonError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Format(#[from] std::fmt::Error),
    #[error(transparent)]
    Maker(#[from] crate::maker_report::Error),
    #[error(transparent)]
    Evidence(#[from] crate::evidence::EvidenceError),
    #[error(transparent)]
    Catalog(#[from] crate::CatalogError),
    #[error(transparent)]
    DatasetRegistry(#[from] crate::catalog::Error),
}

pub struct Viewer {
    web: Option<WebBundle>,
    api: BTreeMap<String, String>,
    coverage_html: String,
    calibration_tables: BTreeMap<String, String>,
}

impl Viewer {
    pub fn open(
        path: &Path,
        current_code_hash: Option<&str>,
        comparison_path: Option<&Path>,
    ) -> Result<Self, ViewerError> {
        Self::open_with_archive(path, current_code_hash, comparison_path, None, None)
    }

    fn open_with_archive(
        path: &Path,
        current_code_hash: Option<&str>,
        comparison_path: Option<&Path>,
        archive_path: Option<&Path>,
        competition_path: Option<&Path>,
    ) -> Result<Self, ViewerError> {
        if let Some(hash) = current_code_hash {
            validate_evaluator_digest(hash)?;
        }
        let registry = Registry::open_ro(path)?;
        let events = registry.records(Table::RunEvents)?;
        let datasets = Catalog::new(&registry).entries()?;
        let mut api = BTreeMap::new();
        let mut calibration_tables = BTreeMap::new();
        let trial_records = registry.records(Table::LedgerEntries)?;
        let trial_entries = crate::evidence::trials::all_entries(&trial_records)?;
        let dashboard_outcomes = crate::evidence::dashboard::terminal_outcomes(&trial_entries);
        let mut summaries = Vec::new();
        for row in registry.records(Table::Runs)? {
            let Some(declaration) = read_declaration(&row)? else {
                let payload: serde_json::Value = serde_json::from_str(&row.payload_json)?;
                if payload.get("kind").and_then(serde_json::Value::as_str)
                    == Some(crate::evidence::dashboard::KIND)
                {
                    let id = row.id;
                    let outcome = payload
                        .get("identity")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|id| dashboard_outcomes.get(id));
                    let evidence = unverified(false);
                    let summary = RunSummary {
                        id: id.to_string(),
                        study: Some("Dashboard backtest".into()),
                        strategy_id: payload
                            .get("strategy_id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        evidence: evidence.label(),
                        recorded_trials: Some(1),
                        declared_cells: Some(1),
                        inherited_trials: "unknown",
                    };
                    api.insert(
                        format!("runs/{id}"),
                        serde_json::to_string(&json!({
                            "kind": "dashboard",
                            "summary": summary,
                            "live_eligible": false,
                            "strategy_id": payload.get("strategy_id"),
                            "trial_number": payload.get("trial_number"),
                            "inputs_json": serde_json::to_string_pretty(&payload.get("provenance"))?,
                            "outcome_json": outcome.map(serde_json::to_string_pretty).transpose()?,
                        }))?,
                    );
                    summaries.push(summary);
                }
                continue;
            };
            let outcomes = read_outcomes(&row, &declaration, &events)?;
            let tables = calibration::tables(&declaration.cells, &outcomes)?;
            if !tables.is_empty() {
                calibration_tables.insert(row.id.to_string(), tables);
            }
            let stale = declaration.is_stale(current_code_hash);
            let mut archives = declaration
                .cells
                .iter()
                .flat_map(|cell| cell.datasets())
                .filter_map(|dataset| {
                    datasets
                        .get(dataset.id())
                        .filter(|entry| entry.record() == dataset)
                        .and_then(crate::catalog::Entry::archive)
                })
                .peekable();
            let evidence = if archives.peek().is_some() {
                archive_unverified(stale, archives.any(ArchiveMetadata::pre_twap))
            } else {
                unverified(stale)
            };
            let id = row.id;
            let summary = RunSummary {
                id: id.to_string(),
                study: None,
                strategy_id: None,
                evidence: evidence.label(),
                recorded_trials: Some(outcomes.len()),
                declared_cells: Some(declaration.cells.len()),
                inherited_trials: "unknown",
            };
            let cells = declaration
                .cells
                .iter()
                .enumerate()
                .map(|(index, cell)| {
                    let outcome = outcomes.get(index);
                    let diagnostics = match outcome {
                        Some(Outcome::Completed { metrics }) => {
                            Some(paper::report(&serde_json::to_value(metrics)?))
                        }
                        _ => None,
                    };
                    let coverage_href = match cell.datasets() {
                        [dataset] => datasets
                            .get(dataset.id())
                            .filter(|entry| entry.record() == dataset)
                            .map(|entry| format!("/api/lab/coverage#{}", entry.record().id())),
                        _ => None,
                    };
                    Ok::<_, serde_json::Error>(json!({
                        "id": cell.id(),
                        "coverage_href": coverage_href,
                        "inputs_json": serde_json::to_string_pretty(cell)?,
                        "outcome_json": outcome.map(serde_json::to_string_pretty).transpose()?,
                        "diagnostics": diagnostics,
                    }))
                })
                .collect::<Result<Vec<_>, _>>()?;
            api.insert(
                format!("runs/{id}"),
                serde_json::to_string(&json!({
                    "kind": "native",
                    "summary": summary,
                    "live_eligible": false,
                    "evidence_reason": evidence.reason(),
                    "evidence": evidence,
                    "created_at_ms": row.created_at_ms.to_string(),
                    "declaration_sha256": row.payload_sha256,
                    "evaluator_sha256": declaration.evaluator_sha256,
                    "code_manifest_sha256": declaration.code_manifest_sha256,
                    "cells": cells,
                }))?,
            );
            summaries.push(summary);
        }
        let funnel = funnel::report(&trial_records)?;
        let inspections = registry.records(Table::Inspections)?;
        let comparison_data = comparison_path
            .map(|path| Ok::<_, ViewerError>(Comparison::from_json(&fs::read(path)?)?))
            .transpose()?;
        let quality = archive_path.map(Report::read).transpose()?;
        let maker_input = competition_path
            .map(crate::maker_report::Input::read)
            .transpose()?;
        let maker_report = maker_input
            .as_ref()
            .map(crate::maker_report::Input::report)
            .transpose()?;

        api.extend([
            ("funnel".into(), serde_json::to_string(&funnel)?),
            (
                "studies".into(),
                serde_json::to_string(&json!({
                    "runs": summaries,
                    "series_quality": quality.is_some(),
                    "maker_competition": maker_report.is_some(),
                }))?,
            ),
            (
                "runs".into(),
                serde_json::to_string(&json!({
                    "runs": summaries.iter().rev().collect::<Vec<_>>(),
                }))?,
            ),
            (
                "ledger".into(),
                serde_json::to_string(&json!({
                    "trials": trial_records.into_iter().map(LedgerEntry::from).collect::<Vec<_>>(),
                    "inspections": inspections.into_iter().map(LedgerEntry::from).collect::<Vec<_>>(),
                    "live_eligible": false,
                }))?,
            ),
        ]);
        if let Some(data) = comparison_data {
            api.insert("compare".into(), serde_json::to_string(&data)?);
        }
        if let Some(data) = quality {
            api.insert(
                "series-quality".into(),
                serde_json::to_string_pretty(&data)?,
            );
        }
        if let Some(data) = maker_report {
            api.insert("maker-competition".into(), serde_json::to_string(&data)?);
        }
        Ok(Self {
            web: None,
            calibration_tables,
            api,
            coverage_html: coverage::page(datasets.values())?,
        })
    }

    pub fn serve(&self, bind: SocketAddr, keep_running: impl FnMut() -> bool) -> io::Result<()> {
        http::serve(self, bind, None, keep_running)
    }

    fn enable_web(&mut self, path: &Path) -> io::Result<()> {
        self.web = Some(WebBundle::load(path)?);
        Ok(())
    }
}

fn standalone_report(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{title}</title>\
         </head><body><main><h1>{title}</h1>{body}</main></body></html>"
    )
}
