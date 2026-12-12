mod binary_replay;
use glitch_canon::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

pub mod adaptive_study;
pub mod bar_drift_study;
pub mod catalog;
pub mod code_manifest;
pub mod compare;
pub mod declaration;
pub mod evidence;
pub mod gate;
pub mod hour_drift_study;
pub mod lead_lag;
pub mod maker_report;
pub mod proxy_archive;
pub mod registry_command;
pub mod relative_drift_study;
mod runner;
mod worker;
pub use worker::{WorkerCell, WorkerSplitter};
pub mod series_quality;
pub mod splitter;
pub mod study;
#[cfg(test)]
mod test_fixture;
pub use glitch_stats::validation::Interval as LabelInterval;
pub mod tearsheet;
pub mod time_series_drift_study;
pub use runner::guards;
pub use runner::{
    Cell, CellInput, DatasetFiles, Outcome, StudyError, declare_study, declare_worker_study,
    run_new_study, run_study, run_worker_study,
};

#[cfg(test)]
mod catalog_test;
#[cfg(test)]
mod tests;

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("dataset id already registered or selected: {0}")]
    DuplicateId(String),
    #[error("dataset id not found: {0}")]
    UnknownId(String),
    #[error("a snapshot needs at least one dataset")]
    EmptySnapshot,
    #[error("local file does not exist: {0}")]
    MissingFile(PathBuf),
    #[error("path does not refer to a regular file: {0}")]
    NotRegularFile(PathBuf),
    #[error("could not read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("SHA-256 mismatch for {path}: expected {expected}, got {actual}")]
    HashMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "RecordFields")]
pub struct DatasetRecord(RecordFields);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecordFields {
    content_sha256: String,
    coverage_end_ms: u64,
    coverage_start_ms: u64,
    id: String,
    provenance_sha256: String,
}

impl TryFrom<RecordFields> for DatasetRecord {
    type Error = &'static str;

    fn try_from(fields: RecordFields) -> Result<Self, Self::Error> {
        if fields.id.is_empty()
            || !fields
                .id
                .bytes()
                .all(|value| value.is_ascii_alphanumeric() || matches!(value, b'-' | b'_' | b'.'))
        {
            return Err(
                "dataset id must contain only ASCII letters, digits, dot, dash or underscore",
            );
        }
        if fields.coverage_start_ms >= fields.coverage_end_ms {
            return Err("dataset coverage start must precede its end");
        }
        for digest in [&fields.content_sha256, &fields.provenance_sha256] {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|value| matches!(value, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err("SHA-256 must contain exactly 64 lowercase hexadecimal digits");
            }
        }
        Ok(Self(fields))
    }
}

impl DatasetRecord {
    pub fn id(&self) -> &str {
        &self.0.id
    }

    pub fn content_sha256(&self) -> &str {
        &self.0.content_sha256
    }

    pub fn provenance_sha256(&self) -> &str {
        &self.0.provenance_sha256
    }

    pub fn coverage_ms(&self) -> std::ops::Range<u64> {
        self.0.coverage_start_ms..self.0.coverage_end_ms
    }

    fn verify(&self, data: &Path, provenance: &Path) -> Result<(), CatalogError> {
        verify_file(data, self.content_sha256())?;
        verify_file(provenance, self.provenance_sha256())
    }
}

#[derive(Debug, Default)]
pub struct DatasetCatalog {
    records: BTreeMap<String, DatasetRecord>,
}

impl DatasetCatalog {
    pub fn register(
        &mut self,
        record: DatasetRecord,
        data: &Path,
        provenance: &Path,
    ) -> Result<(), CatalogError> {
        if self.records.contains_key(record.id()) {
            return Err(CatalogError::DuplicateId(record.id().to_owned()));
        }
        record.verify(data, provenance)?;
        self.records.insert(record.id().to_owned(), record);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&DatasetRecord> {
        self.records.get(id)
    }

    pub fn verify(&self, id: &str, data: &Path, provenance: &Path) -> Result<(), CatalogError> {
        self.require(id)?.verify(data, provenance)
    }

    pub fn snapshot<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<DatasetSnapshot, CatalogError> {
        let mut selected = BTreeSet::new();
        for id in ids {
            if !selected.insert(id) {
                return Err(CatalogError::DuplicateId(id.to_owned()));
            }
        }
        if selected.is_empty() {
            return Err(CatalogError::EmptySnapshot);
        }
        let records = selected
            .into_iter()
            .map(|id| self.require(id).cloned())
            .collect::<Result<_, _>>()?;
        Ok(DatasetSnapshot { records })
    }

    fn require(&self, id: &str) -> Result<&DatasetRecord, CatalogError> {
        self.get(id)
            .ok_or_else(|| CatalogError::UnknownId(id.to_owned()))
    }
}

#[derive(Clone, Debug)]
pub struct DatasetSnapshot {
    records: Vec<DatasetRecord>,
}

impl DatasetSnapshot {
    pub fn records(&self) -> &[DatasetRecord] {
        &self.records
    }

    #[allow(clippy::expect_used)]
    pub fn canonical_json(&self) -> Vec<u8> {
        #[derive(Serialize)]
        struct Manifest<'a> {
            datasets: &'a [DatasetRecord],
            version: u8,
        }

        serde_json::to_vec(&Manifest {
            datasets: &self.records,
            version: 1,
        })
        .expect("dataset manifest is serializable")
    }

    pub fn sha256(&self) -> String {
        sha256_hex(&self.canonical_json())
    }
}

fn verify_file(path: &Path, expected: &str) -> Result<(), CatalogError> {
    let (actual, _) = catalog::hash_file(path)?;
    if actual != expected {
        return Err(CatalogError::HashMismatch {
            path: path.to_owned(),
            expected: expected.to_owned(),
            actual,
        });
    }
    Ok(())
}

pub mod viewer;
