#![allow(clippy::disallowed_types)]

use std::{collections::BTreeMap, fmt::Display, path::Path};

use glitch_stats::{
    adaptive_replay::{Learner, Observation},
    adaptive_scoring::{self, ArchivedRow},
    adaptive_trials::{ArchivedDeclaration, Declaration, TrialError},
    scoring::LabelSource,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Cell, CellInput, DatasetFiles, DatasetRecord, Outcome, StudyError, run_new_study};

pub(crate) const SYNTHETIC_REPORT_KEY: &str = "synthetic_adaptive_v1";

pub(crate) const ARCHIVED_REPORT_KEY: &str = "archived_adaptive_v1";

pub struct StudyInput<'a> {
    pub registry_path: &'a Path,
    pub declared_at_ms: i64,
    pub evaluator_sha256: &'a str,
    pub dataset: &'a DatasetRecord,
    pub files: &'a DatasetFiles,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Trial(#[from] TrialError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Study(#[from] StudyError),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CellConfig<P> {
    scoring: adaptive_scoring::Config,
    parameters: P,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ArchivedCellConfig<P> {
    label_source: LabelSource,
    scoring: adaptive_scoring::Config,
    parameters: P,
}

pub fn run_synthetic<P, F, M, E>(
    input: StudyInput<'_>,
    declaration: Declaration<P>,
    mut build: impl FnMut(&P) -> Result<M, E>,
) -> Result<Vec<String>, Error>
where
    P: Serialize + DeserializeOwned,
    F: DeserializeOwned,
    M: Learner<F, bool, Prediction = f64>,
    M::Error: Display,
    E: Display,
{
    run(
        input,
        declaration,
        |scoring, parameters| CellConfig {
            scoring,
            parameters,
        },
        SYNTHETIC_REPORT_KEY,
        |cell| {
            let config: CellConfig<P> = serde_json::from_value(cell.cell.config.clone())
                .map_err(|error| error.to_string())?;
            let rows: Vec<Observation<F, bool>> =
                serde_json::from_slice(cell.data).map_err(|error| error.to_string())?;
            validate_coverage(
                cell,
                config.scoring.cutoff_ms,
                rows.iter().map(|row| (row, None)),
            )?;
            let learner = initialize(&config.parameters, &mut build)?;
            adaptive_scoring::evaluate(&config.scoring, learner, &rows)
                .map_err(|error| format!("scoring failed: {error}"))
        },
    )
}

pub fn run_archived<P, F, M, E>(
    input: StudyInput<'_>,
    declaration: ArchivedDeclaration<P>,
    mut build: impl FnMut(&P) -> Result<M, E>,
) -> Result<Vec<String>, Error>
where
    P: Serialize + DeserializeOwned,
    F: DeserializeOwned,
    M: Learner<F, bool, Prediction = f64>,
    M::Error: Display,
    E: Display,
{
    run(
        input,
        declaration.census,
        |scoring, parameters| ArchivedCellConfig {
            label_source: declaration.label_source,
            scoring,
            parameters,
        },
        ARCHIVED_REPORT_KEY,
        |cell| {
            let config: ArchivedCellConfig<P> = serde_json::from_value(cell.cell.config.clone())
                .map_err(|error| error.to_string())?;
            let rows: Vec<ArchivedRow<F>> =
                serde_json::from_slice(cell.data).map_err(|error| error.to_string())?;
            validate_coverage(
                cell,
                config.scoring.cutoff_ms,
                rows.iter()
                    .map(|row| (&row.observation, Some(row.settles_at_ms))),
            )?;
            let learner = initialize(&config.parameters, &mut build)?;
            adaptive_scoring::evaluate_archived(
                &config.scoring,
                config.label_source,
                learner,
                &rows,
            )
            .map_err(|error| format!("scoring failed: {error}"))
        },
    )
}

fn run<P, C: Serialize>(
    input: StudyInput<'_>,
    declaration: Declaration<P>,
    config: impl Fn(adaptive_scoring::Config, P) -> C,
    report_key: &str,
    mut evaluate: impl FnMut(CellInput<'_>) -> Result<adaptive_scoring::Report, String>,
) -> Result<Vec<String>, Error> {
    declaration.validate()?;
    let cells = declaration
        .trials
        .into_iter()
        .map(|trial| {
            Ok(Cell {
                id: trial.id,
                dataset: input.dataset.clone(),
                config: serde_json::to_value(config(
                    declaration.scoring.clone(),
                    trial.parameters,
                ))?,
            })
        })
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(run_new_study(
        input.registry_path,
        input.declared_at_ms,
        input.evaluator_sha256,
        &cells,
        &BTreeMap::from([(input.dataset.id().to_owned(), input.files.clone())]),
        |cell| match evaluate(cell)
            .and_then(|report| serde_json::to_value(report).map_err(|error| error.to_string()))
        {
            Ok(report) => Outcome::Completed {
                metrics: BTreeMap::from([(report_key.to_owned(), report)]),
            },
            Err(reason) => Outcome::Untestable { reason },
        },
    )?)
}

fn initialize<P, M, E: Display>(
    parameters: &P,
    build: impl FnOnce(&P) -> Result<M, E>,
) -> Result<M, String> {
    build(parameters).map_err(|error| format!("initialization failed: {error}"))
}

fn validate_coverage<'a, F: 'a>(
    input: CellInput<'_>,
    cutoff_ms: i64,
    rows: impl Iterator<Item = (&'a Observation<F, bool>, Option<i64>)>,
) -> Result<(), String> {
    let coverage = input.cell.dataset.coverage_ms();
    let covered = |time| u64::try_from(time).is_ok_and(|time| coverage.contains(&time));
    if !u64::try_from(cutoff_ms)
        .is_ok_and(|cutoff| coverage.start < cutoff && cutoff <= coverage.end)
    {
        return Err("scoring cutoff outside dataset coverage".into());
    }
    for (index, (row, settlement)) in rows.enumerate() {
        if settlement.is_some_and(|time| !covered(time)) {
            return Err(format!(
                "settlement outside dataset coverage at row {index}"
            ));
        }
        if !covered(row.decision_ms)
            || row
                .released
                .as_ref()
                .is_some_and(|label| !covered(label.at_ms))
        {
            return Err(format!(
                "decision or label release outside dataset coverage at row {index}"
            ));
        }
    }
    Ok(())
}
