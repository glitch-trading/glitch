use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use glitch_store::{ArtifactStore, Record, Registry, Table};
use serde::{Deserialize, Serialize};

use super::{
    EvidenceError, Idea,
    sharpe::{DailyReturns, report},
};
use crate::{
    StudyError,
    guards::GuardOutcome,
    study::{Cell, StudyDeclaration, canonical_json},
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcome {
    Passed,
    Scored,
    Rejected,
    Failed,
    Unavailable,
    Untestable,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Event {
    IdeaWritten {
        idea: Idea,
        inputs: serde_json::Value,
        n_trials_to_date: u32,
    },
    GateStarted {
        n_trials_to_date: u32,
        ladder_trials: Option<u32>,
    },
    Recorded {
        cell: Cell,
        outcome: TrialOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daily_returns: Option<DailyReturns>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_sha256: Option<String>,
    },
    Gated {
        verdict: serde_json::Value,
    },
    UnknownCell {
        cell: Cell,
    },
    DuplicateCell {
        cell: Cell,
    },
    MissingCells {
        cells: Vec<Cell>,
    },
    DashboardStarted {
        strategy_id: String,
        trial_number: u32,
    },
    DashboardClaimed {
        owner: String,
    },
    DashboardFinished {
        strategy_id: String,
        outcome: serde_json::Value,
    },
    GuardStudyDeclared {
        declaration_json: String,
    },
    GuardAttemptStarted {
        trial_id: String,
        attempt: u32,
    },
    GuardAttemptAborted {
        trial_id: String,
        attempt: u32,
    },
    GuardAttemptFinished {
        trial_id: String,
        attempt: u32,
        outcome: GuardOutcome,
    },
    BinaryReplayRecorded {
        report_sha256: String,
    },
    Complete,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub declaration_sha256: String,
    pub event: Event,
}

pub struct TrialLedger<'a> {
    study: &'a StudyDeclaration,
    registry: Registry,
}

#[derive(Default)]
pub(crate) struct GuardCheckpoint {
    pub attempt: u32,
    pub running: bool,
    pub outcome: Option<GuardOutcome>,
}

impl<'a> TrialLedger<'a> {
    pub(crate) fn guard_events(
        registry: &Registry,
        digest: &str,
        declaration: &str,
        ids: &BTreeSet<&String>,
    ) -> Result<Option<BTreeMap<String, GuardCheckpoint>>, StudyError> {
        let mut history: Option<BTreeMap<String, GuardCheckpoint>> = None;
        for row in registry.records(Table::LedgerEntries)? {
            let entry: Entry = serde_json::from_str(&row.payload_json)?;
            if entry.declaration_sha256 != digest {
                continue;
            }
            let invalid = || StudyError::InvalidCheckpoint(row.id);
            let (trial_id, attempt, running, outcome) = match entry.event {
                Event::GuardStudyDeclared { declaration_json }
                    if history.is_none() && declaration_json == declaration =>
                {
                    history = Some(BTreeMap::new());
                    continue;
                }
                Event::GuardAttemptStarted { trial_id, attempt } => (trial_id, attempt, true, None),
                Event::GuardAttemptAborted { trial_id, attempt } => {
                    (trial_id, attempt, false, None)
                }
                Event::GuardAttemptFinished {
                    trial_id,
                    attempt,
                    outcome,
                } => (trial_id, attempt, false, Some(outcome)),
                _ => return Err(invalid()),
            };
            if !ids.contains(&trial_id) {
                return Err(invalid());
            }
            let state = history
                .as_mut()
                .ok_or_else(invalid)?
                .entry(trial_id)
                .or_default();
            if state.outcome.is_some()
                || if running {
                    state.running || state.attempt.checked_add(1) != Some(attempt)
                } else {
                    !state.running || state.attempt != attempt
                }
            {
                return Err(invalid());
            }
            *state = GuardCheckpoint {
                attempt,
                running,
                outcome,
            };
        }
        Ok(history)
    }

    pub(crate) fn append_guard_event(
        registry: &Registry,
        digest: &str,
        at_ms: i64,
        event: Event,
    ) -> Result<(), StudyError> {
        registry.append(
            Table::LedgerEntries,
            at_ms,
            &serde_json::to_value(Entry {
                declaration_sha256: digest.to_owned(),
                event,
            })?,
        )?;
        Ok(())
    }

    pub fn open(
        path: &Path,
        artifacts: &ArtifactStore,
        study: &'a StudyDeclaration,
    ) -> Result<Self, EvidenceError> {
        let registry = Registry::open_rw(path)?;
        artifacts.put(study.canonical_json().as_bytes())?;
        Ok(Self { study, registry })
    }

    pub fn record(
        &mut self,
        cell: &Cell,
        outcome: TrialOutcome,
        at_ms: i64,
    ) -> Result<(), EvidenceError> {
        self.record_result(cell, outcome, None, None, at_ms)
    }

    pub fn record_daily_returns(
        &mut self,
        cell: &Cell,
        outcome: TrialOutcome,
        first_utc_day: u32,
        net_returns: &[&str],
        at_ms: i64,
    ) -> Result<(), EvidenceError> {
        let series = DailyReturns::new(first_utc_day, net_returns)?;
        self.record_result(cell, outcome, Some(series), None, at_ms)
    }

    pub fn record_artifact(
        &mut self,
        cell: &Cell,
        outcome: TrialOutcome,
        artifact_sha256: String,
        at_ms: i64,
    ) -> Result<(), EvidenceError> {
        self.record_result(cell, outcome, None, Some(artifact_sha256), at_ms)
    }

    fn record_result(
        &mut self,
        cell: &Cell,
        outcome: TrialOutcome,
        daily_returns: Option<DailyReturns>,
        artifact_sha256: Option<String>,
        at_ms: i64,
    ) -> Result<(), EvidenceError> {
        let event = self.append(at_ms, |entries| {
            if self.study.cells().binary_search(cell).is_err() {
                Event::UnknownCell { cell: cell.clone() }
            } else if entries.iter().any(|entry| {
                matches!(
                    &entry.event, Event::Recorded { cell: existing, .. } if existing == cell
                )
            }) {
                Event::DuplicateCell { cell: cell.clone() }
            } else {
                Event::Recorded {
                    cell: cell.clone(),
                    outcome,
                    daily_returns,
                    artifact_sha256,
                }
            }
        })?;
        match event {
            Event::UnknownCell { .. } => Err(EvidenceError::UnknownCell),
            Event::DuplicateCell { .. } => Err(EvidenceError::DuplicateCell),
            _ => Ok(()),
        }
    }

    pub fn export_snapshot(&mut self, at_ms: i64) -> Result<String, EvidenceError> {
        let event = self.append(at_ms, |entries| {
            let outcomes = outcomes(entries);
            let missing: Vec<_> = self
                .study
                .cells()
                .iter()
                .filter(|cell| !outcomes.contains_key(*cell))
                .cloned()
                .collect();
            if missing.is_empty() {
                Event::Complete
            } else {
                Event::MissingCells { cells: missing }
            }
        })?;
        if let Event::MissingCells { cells } = event {
            return Err(EvidenceError::MissingCells(cells.len()));
        }
        self.audit_snapshot()
    }

    pub fn audit_snapshot(&self) -> Result<String, EvidenceError> {
        #[derive(Serialize)]
        struct Row<'a> {
            cell: &'a Cell,
            outcome: Option<TrialOutcome>,
            #[serde(skip_serializing_if = "Option::is_none")]
            artifact_sha256: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct Snapshot<'a> {
            version: u8,
            declaration_sha256: &'a str,
            raw_n: u32,
            inherited_trials: Option<u32>,
            complete: bool,
            rows: Vec<Row<'a>>,
            rejections: Vec<&'a Event>,
        }
        let entries = entries(
            self.registry.records(Table::LedgerEntries)?,
            self.study.sha256(),
        )
        .map_err(glitch_store::Error::from)?;
        let outcomes = outcomes(&entries);
        let artifacts: BTreeMap<_, _> = entries
            .iter()
            .filter_map(|entry| match &entry.event {
                Event::Recorded {
                    cell,
                    artifact_sha256: Some(digest),
                    ..
                } => Some((cell, digest.as_str())),
                _ => None,
            })
            .collect();
        Ok(canonical_json(&Snapshot {
            version: 1,
            declaration_sha256: self.study.sha256(),
            raw_n: self.study.declared_trial_count(),
            inherited_trials: self.study.inherited_trial_count(),
            complete: outcomes.len() == self.study.cells().len(),
            rows: self
                .study
                .cells()
                .iter()
                .map(|cell| Row {
                    cell,
                    outcome: outcomes.get(cell).copied(),
                    artifact_sha256: artifacts.get(cell).copied(),
                })
                .collect(),
            rejections: entries
                .iter()
                .map(|entry| &entry.event)
                .filter(|event| {
                    !matches!(
                        event,
                        Event::Recorded { .. }
                            | Event::Gated { .. }
                            | Event::GateStarted { .. }
                            | Event::IdeaWritten { .. }
                            | Event::Complete
                    )
                })
                .collect(),
        })?)
    }

    pub fn sharpe_report(&self) -> Result<String, EvidenceError> {
        let entries = entries(
            self.registry.records(Table::LedgerEntries)?,
            self.study.sha256(),
        )
        .map_err(glitch_store::Error::from)?;
        let results: BTreeMap<_, _> = entries
            .iter()
            .filter_map(|entry| match &entry.event {
                Event::Recorded {
                    cell,
                    outcome,
                    daily_returns,
                    ..
                } => Some((cell, (*outcome, daily_returns.as_ref()))),
                _ => None,
            })
            .collect();
        report(self.study, results)
    }

    pub fn read_only(path: &Path, study: &'a StudyDeclaration) -> Result<Self, EvidenceError> {
        Ok(Self {
            study,
            registry: Registry::open_ro(path)?,
        })
    }

    pub fn recorded_outcomes(&self) -> Result<BTreeMap<Cell, TrialOutcome>, EvidenceError> {
        let entries = entries(
            self.registry.records(Table::LedgerEntries)?,
            self.study.sha256(),
        )
        .map_err(glitch_store::Error::from)?;
        Ok(outcomes(&entries)
            .into_iter()
            .map(|(cell, outcome)| (cell.clone(), outcome))
            .collect())
    }

    fn append(
        &mut self,
        at_ms: i64,
        decide: impl FnOnce(&[Entry]) -> Event,
    ) -> Result<Event, EvidenceError> {
        let digest = self.study.sha256();
        let payload = self
            .registry
            .append_checked(Table::LedgerEntries, at_ms, |records| {
                let entries = entries(records, digest)?;
                Ok(serde_json::to_value(Entry {
                    declaration_sha256: digest.to_owned(),
                    event: decide(&entries),
                })?)
            })?;
        let entry: Entry = serde_json::from_value(payload).map_err(glitch_store::Error::from)?;
        Ok(entry.event)
    }
}

fn entries(records: Vec<Record>, digest: &str) -> serde_json::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for record in records {
        let entry: Entry = serde_json::from_str(&record.payload_json)?;
        if entry.declaration_sha256 == digest {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn outcomes(entries: &[Entry]) -> BTreeMap<&Cell, TrialOutcome> {
    entries
        .iter()
        .filter_map(|entry| match &entry.event {
            Event::Recorded { cell, outcome, .. } => Some((cell, *outcome)),
            _ => None,
        })
        .collect()
}

pub(crate) fn all_entries(records: &[Record]) -> serde_json::Result<Vec<Entry>> {
    records
        .iter()
        .map(|record| serde_json::from_str(&record.payload_json))
        .collect()
}

pub(super) fn trial_count(entries: &[Entry]) -> Result<u32, glitch_store::Error> {
    let mut started = BTreeSet::new();
    let mut count = 0_u32;
    for entry in entries {
        let trials = match entry.event {
            Event::GateStarted { ladder_trials, .. }
                if started.insert(&entry.declaration_sha256) =>
            {
                ladder_trials
                    .unwrap_or_default()
                    .checked_add(1)
                    .ok_or(glitch_store::Error::InvalidIdentity)?
            }
            Event::Gated { .. } if !started.contains(&entry.declaration_sha256) => 1,
            Event::Recorded { .. }
            | Event::DashboardStarted { .. }
            | Event::GuardAttemptStarted { .. }
            | Event::BinaryReplayRecorded { .. } => 1,
            _ => 0,
        };
        count = count
            .checked_add(trials)
            .ok_or(glitch_store::Error::InvalidIdentity)?;
    }
    Ok(count)
}

pub(super) fn tested(event: &Event) -> bool {
    matches!(
        event,
        Event::GateStarted { .. } | Event::Gated { .. } | Event::Recorded { .. }
    )
}

pub(crate) fn reserve_gate(
    registry: &mut Registry,
    declaration_sha256: &str,
    at_ms: i64,
    ladder_trials: u32,
) -> Result<u32, EvidenceError> {
    let payload = registry
        .append_checked(Table::LedgerEntries, at_ms, |records| {
            let entries = all_entries(&records)?;
            if entries
                .iter()
                .any(|entry| entry.declaration_sha256 == declaration_sha256 && tested(&entry.event))
            {
                return Err(glitch_store::Error::DuplicateIdentity);
            }
            let count = trial_count(&entries)?
                .checked_add(1)
                .and_then(|count| count.checked_add(ladder_trials))
                .ok_or(glitch_store::Error::InvalidIdentity)?;
            Ok(serde_json::to_value(Entry {
                declaration_sha256: declaration_sha256.to_owned(),
                event: Event::GateStarted {
                    n_trials_to_date: count,
                    ladder_trials: Some(ladder_trials),
                },
            })?)
        })
        .map_err(|error| match error {
            glitch_store::Error::DuplicateIdentity => EvidenceError::AlreadyTested,
            error => error.into(),
        })?;
    match serde_json::from_value::<Entry>(payload)
        .map_err(glitch_store::Error::from)?
        .event
    {
        Event::GateStarted {
            n_trials_to_date, ..
        } => Ok(n_trials_to_date),
        _ => Err(glitch_store::Error::InvalidIdentity.into()),
    }
}

pub(crate) fn append_gate(
    registry: &Registry,
    declaration_sha256: &str,
    at_ms: i64,
    verdict: serde_json::Value,
) -> Result<(), glitch_store::Error> {
    registry.append(
        Table::LedgerEntries,
        at_ms,
        &serde_json::to_value(Entry {
            declaration_sha256: declaration_sha256.to_owned(),
            event: Event::Gated { verdict },
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::{sync::Barrier, thread};

    use serde_json::json;

    use super::{EvidenceError, Registry, append_gate, reserve_gate};

    #[test]
    fn dashboard_attempt_advances_the_next_gate_even_before_completion() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = Registry::open_rw(&directory.path().join("registry.sqlite3")).unwrap();
        assert_eq!(reserve_gate(&mut registry, "first", 1, 2).unwrap(), 3);
        for at_ms in [2, 3] {
            assert_eq!(
                super::super::dashboard::import(
                    &mut registry,
                    at_ms,
                    vec![super::super::dashboard::Attempt {
                        identity: "dashboard".into(),
                        strategy_id: "strategy".into(),
                        provenance: json!({}),
                        outcome: None,
                        start: false,
                        claim_owner: None,
                    }]
                )
                .unwrap()
                .0,
                vec![super::super::dashboard::ImportResult::Recorded(4)],
            );
        }
        assert_eq!(reserve_gate(&mut registry, "next", 4, 0).unwrap(), 5);
    }

    #[test]
    fn concurrent_reservations_count_once_even_without_a_verdict() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.sqlite3");
        let mut registry = Registry::open_rw(&path).unwrap();
        append_gate(&registry, "legacy", 0, json!({"status": "FAIL"})).unwrap();
        let ready = Barrier::new(2);
        let results = thread::scope(|scope| {
            let reserve = || {
                let mut writer = Registry::open_rw(&path).unwrap();
                ready.wait();
                reserve_gate(&mut writer, "interrupted", 1, 7)
            };
            let first = scope.spawn(reserve);
            let second = scope.spawn(reserve);
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Ok(9)))
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(EvidenceError::AlreadyTested)))
                .count(),
            1
        );
        assert!(matches!(
            reserve_gate(&mut registry, "legacy", 2, 0),
            Err(EvidenceError::AlreadyTested)
        ));
        assert_eq!(reserve_gate(&mut registry, "next", 2, 7).unwrap(), 17);
    }
}
