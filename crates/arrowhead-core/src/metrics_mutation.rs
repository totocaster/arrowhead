//! Safe metrics file mutation helpers.
//!
//! Every mutation holds the vault's metrics write lock (`.arrowhead/metrics.lock`) from row
//! lookup and id checks through the file write and index refresh, so concurrent Arrowhead
//! writers in one process or across processes never lose each other's changes. Editors and
//! scripts that write metrics files without Arrowhead do not take this lock.
//!
//! Every metrics file read, write, rename, delete, and empty-folder cleanup goes through
//! [`contained_fs`], so none of them follows a symbolic link. Changes also require the exact
//! spelling of existing entries. See `docs/vault_write_containment.md`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use tokio::task;

use crate::{
    MetricIssueSeverity, MetricRecord, MetricRecordEntry, MetricValidationIssue, ParsedMetricRow,
    Vault,
    metrics_service::MetricReference,
    parse_metrics_line, parse_metrics_reader,
    sqlite::IndexDatabase,
    vault::contained_fs::{self, Refusal},
};

/// Patch semantics for update operations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PatchValue<T> {
    /// Leave the existing value unchanged.
    #[default]
    Unchanged,
    /// Replace the value with the supplied content.
    Set(T),
    /// Clear the value entirely.
    Clear,
}

/// Input payload for metrics record creation.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricCreateRequest {
    /// Explicit target file. Falls back to the vault default write file.
    pub file: Option<PathBuf>,
    /// Optional stable id. When omitted Arrowhead generates one.
    pub id: Option<String>,
    /// Timestamp recorded for the metric event.
    pub ts: DateTime<FixedOffset>,
    /// Metric key.
    pub key: String,
    /// Numeric metric value.
    pub value: f64,
    /// Source that produced the metric.
    pub source: String,
    /// Optional day bucket.
    pub date: Option<NaiveDate>,
    /// Optional unit string.
    pub unit: Option<String>,
    /// Optional provenance id.
    pub origin_id: Option<String>,
    /// Optional note text.
    pub note: Option<String>,
    /// Optional structured context object.
    pub context: Option<Map<String, Value>>,
    /// Optional tags attached to the metric.
    pub tags: Vec<String>,
    /// Additional top-level fields to preserve in the NDJSON row.
    pub extra_fields: BTreeMap<String, Value>,
}

/// Input payload for metrics record updates.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MetricUpdateRequest {
    /// Stable id or `metric:<id>` reference of the record to mutate.
    pub metric_id: String,
    /// Optional replacement timestamp.
    pub ts: Option<DateTime<FixedOffset>>,
    /// Optional replacement metric key.
    pub key: Option<String>,
    /// Optional replacement numeric value.
    pub value: Option<f64>,
    /// Optional replacement source.
    pub source: Option<String>,
    /// Optional date patch.
    pub date: PatchValue<NaiveDate>,
    /// Optional unit patch.
    pub unit: PatchValue<String>,
    /// Optional origin id patch.
    pub origin_id: PatchValue<String>,
    /// Optional note patch.
    pub note: PatchValue<String>,
    /// Optional context patch.
    pub context: PatchValue<Map<String, Value>>,
    /// Optional full-tag replacement.
    pub tags: PatchValue<Vec<String>>,
}

impl MetricUpdateRequest {
    /// Returns `true` when at least one field would be modified.
    pub fn has_changes(&self) -> bool {
        self.ts.is_some()
            || self.key.is_some()
            || self.value.is_some()
            || self.source.is_some()
            || !matches!(self.date, PatchValue::Unchanged)
            || !matches!(self.unit, PatchValue::Unchanged)
            || !matches!(self.origin_id, PatchValue::Unchanged)
            || !matches!(self.note, PatchValue::Unchanged)
            || !matches!(self.context, PatchValue::Unchanged)
            || !matches!(self.tags, PatchValue::Unchanged)
    }
}

/// Structured result for a deleted metrics record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedMetricRecord {
    /// Stable id of the removed record.
    pub metric_id: String,
    /// Source file that contained the removed row.
    pub source_file: PathBuf,
    /// 1-based source line number before deletion.
    pub source_line: usize,
}

/// Structured result for a created metrics file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedMetricFile {
    /// Relative path of the created file.
    pub relative_path: PathBuf,
}

/// Structured result for a renamed metrics file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenamedMetricFile {
    /// Previous relative file path.
    pub source_path: PathBuf,
    /// New relative file path.
    pub destination_path: PathBuf,
}

/// Structured result for a deleted metrics file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletedMetricFile {
    /// Relative path of the deleted file.
    pub relative_path: PathBuf,
    /// Number of non-empty rows that were present before deletion.
    pub row_count: usize,
}

/// Per-file summary for `assign-missing-ids`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignedMetricIdsFile {
    /// Relative path of the rewritten file.
    pub relative_path: PathBuf,
    /// Number of ids assigned in this file.
    pub assigned_count: usize,
}

/// Aggregate result for `assign-missing-ids`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignedMetricIdsSummary {
    /// File-level assignment results.
    pub files: Vec<AssignedMetricIdsFile>,
    /// Total ids assigned across every processed file.
    pub total_assigned: usize,
}

/// Metrics mutation service backed by a vault and index database.
#[derive(Debug, Clone)]
pub struct MetricsMutationService {
    vault: Arc<Vault>,
    database: Arc<IndexDatabase>,
}

impl MetricsMutationService {
    /// Construct a mutation service using the supplied vault and database.
    pub fn new(vault: Arc<Vault>, database: Arc<IndexDatabase>) -> Self {
        Self { vault, database }
    }

    /// Create a new metrics record in the target NDJSON file and refresh the index.
    pub async fn create(&self, input: MetricCreateRequest) -> Result<MetricRecordEntry> {
        self.run_exclusive("create", move |vault, database| {
            create_record(vault, database, input)
        })
        .await
    }

    /// Update an existing metrics record by stable id and refresh the index.
    pub async fn update(&self, input: MetricUpdateRequest) -> Result<MetricRecordEntry> {
        self.run_exclusive("update", move |vault, database| {
            update_record(vault, database, input)
        })
        .await
    }

    /// Delete a metrics record by stable id and refresh the index.
    pub async fn delete(&self, metric_ref: &str) -> Result<DeletedMetricRecord> {
        let metric_ref = metric_ref.to_string();
        self.run_exclusive("delete", move |vault, database| {
            delete_record(vault, database, &metric_ref)
        })
        .await
    }

    /// Create an empty metrics file and refresh the index entry.
    pub async fn create_file(&self, path: &Path) -> Result<CreatedMetricFile> {
        let path = path.to_path_buf();
        self.run_exclusive("file create", move |vault, database| {
            create_metrics_file(vault, database, &path)
        })
        .await
    }

    /// Rename a metrics file and refresh its indexed location.
    pub async fn rename_file(
        &self,
        source: &Path,
        destination: &Path,
    ) -> Result<RenamedMetricFile> {
        let source = source.to_path_buf();
        let destination = destination.to_path_buf();
        self.run_exclusive("file rename", move |vault, database| {
            rename_metrics_file(vault, database, &source, &destination)
        })
        .await
    }

    /// Delete a metrics file and remove its indexed rows.
    pub async fn delete_file(&self, path: &Path) -> Result<DeletedMetricFile> {
        let path = path.to_path_buf();
        self.run_exclusive("file delete", move |vault, database| {
            delete_metrics_file(vault, database, &path)
        })
        .await
    }

    /// Assign generated ids to legacy rows that are missing them.
    pub async fn assign_missing_ids(
        &self,
        path: Option<&Path>,
    ) -> Result<AssignedMetricIdsSummary> {
        let path = path.map(Path::to_path_buf);
        self.run_exclusive("assign-missing-ids", move |vault, database| {
            assign_missing_metric_ids(vault, database, path.as_deref())
        })
        .await
    }

    async fn run_exclusive<T, F>(&self, operation: &'static str, mutate: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Vault, &IndexDatabase) -> Result<T> + Send + 'static,
    {
        let vault = Arc::clone(&self.vault);
        let database = Arc::clone(&self.database);
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                let _lock = lock_metrics_writes(&vault)?;
                mutate(&vault, &database)
            })
        })
        .await
        .with_context(|| format!("metrics {operation} task aborted"))?
    }
}

#[derive(Debug, Clone)]
struct LocatedMetricRow {
    relative_path: PathBuf,
    rows: Vec<ParsedMetricRow>,
    row_index: usize,
}

fn create_record(
    vault: &Vault,
    database: &IndexDatabase,
    input: MetricCreateRequest,
) -> Result<MetricRecordEntry> {
    let relative_path = resolve_write_target(vault, input.file.as_deref())?;
    let metric_id = input.id.unwrap_or_else(generate_metric_id);
    ensure_metric_id_available(vault, &metric_id)?;

    let record = MetricRecord {
        id: metric_id.clone(),
        ts: input.ts,
        key: input.key,
        value: input.value,
        source: input.source,
        date: input.date,
        unit: trim_optional_string(input.unit),
        origin_id: trim_optional_string(input.origin_id),
        note: trim_optional_string(input.note),
        context: input.context,
        tags: normalise_tags(input.tags),
        extra_fields: input.extra_fields,
    };
    let raw_line = render_validated_metric_line(&record, &vault.note_path(&relative_path))?;
    append_metric_line(vault, &relative_path, &raw_line)?;
    refresh_index_for_file(vault, database, &relative_path)?;

    database.metric_record_by_id(&metric_id)?.ok_or_else(|| {
        anyhow!("created metric `{metric_id}` did not appear in the refreshed index")
    })
}

fn update_record(
    vault: &Vault,
    database: &IndexDatabase,
    input: MetricUpdateRequest,
) -> Result<MetricRecordEntry> {
    if !input.has_changes() {
        bail!("metrics update requires at least one field change");
    }

    let reference = MetricReference::parse(&input.metric_id)?;
    let metric_id = reference.id;
    let mut located = locate_unique_metric_row(vault, &reference)?;
    let source = &located.rows[located.row_index];
    if source.has_errors() {
        bail!(
            "metric `{metric_id}` has invalid fields at {}:{}; repair the row before updating it",
            located.relative_path.display(),
            source.line_number
        );
    }
    let row = source.record.as_ref().ok_or_else(|| {
        anyhow!("metric `{metric_id}` cannot be updated because its row is not structurally valid")
    })?;

    let mut updated = row.clone();
    if let Some(ts) = input.ts {
        updated.ts = ts;
    }
    if let Some(key) = input.key {
        updated.key = key;
    }
    if let Some(value) = input.value {
        updated.value = value;
    }
    if let Some(source) = input.source {
        updated.source = source;
    }
    updated.date = match input.date {
        PatchValue::Unchanged => updated.date,
        PatchValue::Set(value) => Some(value),
        PatchValue::Clear => None,
    };
    updated.unit = apply_optional_patch(updated.unit, input.unit);
    updated.origin_id = apply_optional_patch(updated.origin_id, input.origin_id);
    updated.note = apply_optional_patch(updated.note, input.note);
    updated.context = match input.context {
        PatchValue::Unchanged => updated.context,
        PatchValue::Set(value) => Some(value),
        PatchValue::Clear => None,
    };
    updated.tags = match input.tags {
        PatchValue::Unchanged => updated.tags,
        PatchValue::Set(value) => normalise_tags(value),
        PatchValue::Clear => Vec::new(),
    };

    let raw_line =
        render_validated_metric_line(&updated, &vault.note_path(&located.relative_path))?;
    located.rows[located.row_index].raw_line = raw_line;
    write_rows_preserving_raw_lines(vault, &located.relative_path, &located.rows)?;
    refresh_index_for_file(vault, database, &located.relative_path)?;

    database.metric_record_by_id(metric_id)?.ok_or_else(|| {
        anyhow!("updated metric `{metric_id}` did not appear in the refreshed index")
    })
}

fn delete_record(
    vault: &Vault,
    database: &IndexDatabase,
    metric_ref: &str,
) -> Result<DeletedMetricRecord> {
    let reference = MetricReference::parse(metric_ref)?;
    let mut located = locate_unique_metric_row(vault, &reference)?;
    let source_line = located.rows[located.row_index].line_number;
    let source_file = located.relative_path.clone();
    located.rows.remove(located.row_index);
    if located.rows.is_empty() {
        remove_metrics_file(vault, &located.relative_path)?;
        database.remove_metrics_file(&located.relative_path.to_string_lossy())?;
    } else {
        write_rows_preserving_raw_lines(vault, &located.relative_path, &located.rows)?;
        refresh_index_for_file(vault, database, &located.relative_path)?;
    }

    Ok(DeletedMetricRecord {
        metric_id: reference.id.to_owned(),
        source_file,
        source_line,
    })
}

fn create_metrics_file(
    vault: &Vault,
    database: &IndexDatabase,
    requested_path: &Path,
) -> Result<CreatedMetricFile> {
    let relative_path = resolve_metrics_path(vault, requested_path)?;
    contained_fs::create(&vault.paths().root, &relative_path, b"")
        .map_err(|refusal| refused(vault, refusal, "create", &relative_path))?;
    refresh_index_for_file(vault, database, &relative_path)?;
    Ok(CreatedMetricFile { relative_path })
}

fn rename_metrics_file(
    vault: &Vault,
    database: &IndexDatabase,
    source_path: &Path,
    destination_path: &Path,
) -> Result<RenamedMetricFile> {
    let source_relative = resolve_metrics_path(vault, source_path)?;
    let destination_relative = resolve_metrics_path(vault, destination_path)?;

    if source_relative == destination_relative {
        bail!("source and destination metrics files must be different");
    }

    contained_fs::rename(
        &vault.paths().root,
        &source_relative,
        &destination_relative,
        metrics_root_depth(vault),
    )
    .map_err(|refusal| match refusal {
        Refusal::Exists => anyhow!(
            "metrics file `{}` already exists",
            destination_relative.display()
        ),
        refusal => refused(vault, refusal, "rename", &source_relative),
    })?;
    database.remove_metrics_file(&source_relative.to_string_lossy())?;
    refresh_index_for_file(vault, database, &destination_relative)?;

    Ok(RenamedMetricFile {
        source_path: source_relative,
        destination_path: destination_relative,
    })
}

fn delete_metrics_file(
    vault: &Vault,
    database: &IndexDatabase,
    requested_path: &Path,
) -> Result<DeletedMetricFile> {
    let relative_path = resolve_metrics_path(vault, requested_path)?;
    let row_count = read_metrics_rows(vault, &relative_path)?.len();
    remove_metrics_file(vault, &relative_path)?;
    database.remove_metrics_file(&relative_path.to_string_lossy())?;

    Ok(DeletedMetricFile {
        relative_path,
        row_count,
    })
}

fn assign_missing_metric_ids(
    vault: &Vault,
    database: &IndexDatabase,
    requested_path: Option<&Path>,
) -> Result<AssignedMetricIdsSummary> {
    let targets = resolve_assign_id_targets(vault, requested_path)?;
    let mut used_ids = collect_present_metric_ids(vault)?;
    let mut files = Vec::new();
    let mut total_assigned = 0;

    for relative_path in targets {
        let mut rows = read_metrics_rows(vault, &relative_path)?;
        let mut assigned_count = 0;

        for row in &mut rows {
            if let Some(updated_line) = assign_missing_id_to_raw_line(&row.raw_line, &mut used_ids)?
            {
                row.raw_line = updated_line;
                assigned_count += 1;
            }
        }

        if assigned_count > 0 {
            write_rows_preserving_raw_lines(vault, &relative_path, &rows)?;
            refresh_index_for_file(vault, database, &relative_path)?;
        }

        total_assigned += assigned_count;
        files.push(AssignedMetricIdsFile {
            relative_path,
            assigned_count,
        });
    }

    Ok(AssignedMetricIdsSummary {
        files,
        total_assigned,
    })
}

/// The file a record create appends to. The configured default passes the same path rules as a
/// requested file, so a vault setting cannot point writes at Arrowhead or Obsidian internals.
fn resolve_write_target(vault: &Vault, requested: Option<&Path>) -> Result<PathBuf> {
    match requested {
        Some(path) => resolve_metrics_path(vault, path),
        None => resolve_metrics_path(vault, &vault.metrics_conventions().default_write_file)
            .context("the configured default metrics file is not a valid metrics file path"),
    }
}

fn resolve_metrics_path(vault: &Vault, requested: &Path) -> Result<PathBuf> {
    vault
        .resolve_relative_metrics_path(requested)
        .ok_or_else(|| {
            anyhow!(
                "metrics file `{}` must live under `{}` and use a supported metrics extension",
                requested.display(),
                vault.metrics_conventions().root.display()
            )
        })
}

fn locate_unique_metric_row(
    vault: &Vault,
    reference: &MetricReference<'_>,
) -> Result<LocatedMetricRow> {
    let metric_id = reference.id;
    let matches = locate_metric_rows(vault, reference)?;
    match matches.len() {
        0 => bail!("metric `{metric_id}` was not found in any discovered metrics file"),
        1 => Ok(matches.into_iter().next().expect("single match")),
        _ => bail!(
            "metric `{metric_id}` is ambiguous because it appears multiple times: {}",
            describe_metric_locations(&matches)
        ),
    }
}

fn ensure_metric_id_available(vault: &Vault, metric_id: &str) -> Result<()> {
    MetricReference::validate_new_id(metric_id)?;
    let prefixed = format!("{}{metric_id}", crate::DEFAULT_METRIC_REFERENCE_PREFIX);
    let matches = locate_metric_rows(vault, &MetricReference::parse(&prefixed)?)?;
    if matches.is_empty() {
        return Ok(());
    }

    bail!(
        "metric `{metric_id}` already exists at {}; choose a different id",
        describe_metric_locations(&matches)
    )
}

fn locate_metric_rows(
    vault: &Vault,
    reference: &MetricReference<'_>,
) -> Result<Vec<LocatedMetricRow>> {
    let mut matches = Vec::new();
    for file in vault.metrics_files()? {
        let rows = read_metrics_rows(vault, &file.relative_path)?;
        for (row_index, row) in rows.iter().enumerate() {
            let Some(record) = &row.record else {
                if let Some(id) = extract_present_metric_id(&row.raw_line) {
                    if id == reference.id || Some(id.as_str()) == reference.literal {
                        bail!(
                            "metric id `{id}` belongs to an invalid row at {}:{}. Repair it before editing",
                            file.relative_path.display(),
                            row.line_number
                        );
                    }
                }
                continue;
            };
            if reference.literal == Some(record.id.as_str()) {
                bail!(
                    "ambiguous metric reference `{}` also exists as a literal id",
                    record.id
                );
            }
            if record.id == reference.id {
                matches.push(LocatedMetricRow {
                    relative_path: file.relative_path.clone(),
                    rows: rows.clone(),
                    row_index,
                });
            }
        }
    }
    Ok(matches)
}

fn describe_metric_locations(matches: &[LocatedMetricRow]) -> String {
    matches
        .iter()
        .map(|entry| {
            let line = entry.rows[entry.row_index].line_number;
            format!("{}:{}", entry.relative_path.display(), line)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn append_metric_line(vault: &Vault, relative_path: &Path, raw_line: &str) -> Result<()> {
    let mut content = match contained_fs::open_file(&vault.paths().root, relative_path) {
        Ok(file) => io::read_to_string(file).with_context(|| {
            format!(
                "failed to read metrics file {}",
                vault.note_path(relative_path).display()
            )
        })?,
        Err(Refusal::Missing) => String::new(),
        Err(refusal) => return Err(refused(vault, refusal, "write", relative_path)),
    };
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(raw_line);
    content.push('\n');
    replace_metrics_file(vault, relative_path, &content)
}

fn resolve_assign_id_targets(vault: &Vault, requested_path: Option<&Path>) -> Result<Vec<PathBuf>> {
    if let Some(path) = requested_path {
        return Ok(vec![resolve_metrics_path(vault, path)?]);
    }

    let targets = vault
        .metrics_files()?
        .into_iter()
        .map(|file| file.relative_path)
        .collect::<Vec<_>>();
    if targets.is_empty() {
        bail!("no metrics files were discovered in this vault");
    }
    Ok(targets)
}

fn collect_present_metric_ids(vault: &Vault) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for file in vault.metrics_files()? {
        for row in read_metrics_rows(vault, &file.relative_path)? {
            if let Some(id) = extract_present_metric_id(&row.raw_line) {
                ids.insert(id);
            }
        }
    }
    Ok(ids)
}

fn extract_present_metric_id(raw_line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(raw_line).ok()?;
    let object = value.as_object()?;
    let id = object.get("id")?.as_str()?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn assign_missing_id_to_raw_line(
    raw_line: &str,
    used_ids: &mut BTreeSet<String>,
) -> Result<Option<String>> {
    let parsed = match serde_json::from_str::<Value>(raw_line) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    let Value::Object(mut object) = parsed else {
        return Ok(None);
    };

    let needs_id = match object.get("id") {
        None | Some(Value::Null) => true,
        Some(Value::String(value)) => value.trim().is_empty(),
        Some(_) => false,
    };
    if !needs_id {
        return Ok(None);
    }

    let id = generate_unique_metric_id(used_ids);
    object.insert("id".to_string(), Value::String(id));
    serde_json::to_string(&Value::Object(object))
        .map(Some)
        .context("failed to serialise metrics row with assigned id")
}

fn write_rows_preserving_raw_lines(
    vault: &Vault,
    relative_path: &Path,
    rows: &[ParsedMetricRow],
) -> Result<()> {
    let mut content = rows
        .iter()
        .map(|row| row.raw_line.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    replace_metrics_file(vault, relative_path, &content)
}

/// Read and parse a metrics file. Every row that a mutation rewrites comes from this read, so
/// a symlinked file or folder cannot pull rows from outside the vault into a vault file.
fn read_metrics_rows(vault: &Vault, relative_path: &Path) -> Result<Vec<ParsedMetricRow>> {
    let file = contained_fs::open_file(&vault.paths().root, relative_path)
        .map_err(|refusal| refused(vault, refusal, "read", relative_path))?;
    parse_metrics_reader(BufReader::new(file), &vault.note_path(relative_path))
}

/// Replace a metrics file through a temporary file in its folder, creating missing folders.
fn replace_metrics_file(vault: &Vault, relative_path: &Path, content: &str) -> Result<()> {
    contained_fs::replace(&vault.paths().root, relative_path, content.as_bytes())
        .map_err(|refusal| refused(vault, refusal, "write", relative_path))
}

/// Delete a metrics file, then the folders it leaves empty below the metrics root.
fn remove_metrics_file(vault: &Vault, relative_path: &Path) -> Result<()> {
    contained_fs::remove(
        &vault.paths().root,
        relative_path,
        metrics_root_depth(vault),
    )
    .map(drop)
    .map_err(|refusal| refused(vault, refusal, "delete", relative_path))
}

/// Folders on a metrics path that empty-folder cleanup keeps: the metrics root and its parents.
fn metrics_root_depth(vault: &Vault) -> usize {
    vault.metrics_conventions().root.components().count()
}

/// Describe why a metrics file operation stopped, naming the file the caller asked for.
fn refused(vault: &Vault, refusal: Refusal, action: &str, relative_path: &Path) -> anyhow::Error {
    let file = relative_path.display();
    match refusal {
        Refusal::Symlink(path) => anyhow!(
            "refusing to {action} metrics file `{file}`: `{}` is a symbolic link, and metrics changes never follow symlinks",
            path.display()
        ),
        Refusal::Misspelled { path, listed } => anyhow!(
            "refusing to {action} metrics file `{file}`: {}, and metrics changes need the exact spelling",
            contained_fs::describe_misspelling(&path, listed.as_deref())
        ),
        Refusal::Exists => anyhow!("metrics file `{file}` already exists"),
        Refusal::Missing => anyhow!("metrics file `{file}` does not exist"),
        Refusal::Io(path, error) => anyhow::Error::new(error).context(format!(
            "failed to {action} metrics file {}",
            vault.note_path(path).display()
        )),
    }
}

/// Blocks until the caller holds the vault's exclusive metrics write lock. Dropping the
/// returned file releases it.
///
/// `flock` locks belong to an open file description, so two service instances in one process
/// exclude each other just as two processes do, and the OS releases the lock when its holder
/// exits or crashes. The file stays on disk between writes. Deleting it would let one writer
/// lock the old inode while another locks a newly created file.
///
/// The Arrowhead folder may be a symlink, as it may for the index database, but the lock file
/// itself may not: opening a symlinked lock file would create or lock a file outside that folder.
fn lock_metrics_writes(vault: &Vault) -> Result<fs::File> {
    let arrowhead_dir = &vault.paths().arrowhead_dir;
    fs::create_dir_all(arrowhead_dir).with_context(|| {
        format!(
            "failed to create arrowhead directory {}",
            arrowhead_dir.display()
        )
    })?;
    let path = arrowhead_dir.join("metrics.lock");
    let file = open_lock_file(&path)
        .with_context(|| format!("failed to open metrics write lock {}", path.display()))?;
    lock_exclusive(&file, &path)
        .with_context(|| format!("failed to acquire metrics write lock {}", path.display()))?;
    Ok(file)
}

#[cfg(unix)]
fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags, open};

    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = fs::File::from(open(path, flags, Mode::from_raw_mode(0o666))?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the metrics write lock is not a regular file",
        ))
    }
}

#[cfg(not(unix))]
fn open_lock_file(_path: &Path) -> io::Result<fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "metrics writes need advisory file locking, which Arrowhead implements only on Unix",
    ))
}

#[cfg(unix)]
fn lock_exclusive(file: &fs::File, path: &Path) -> io::Result<()> {
    use rustix::{
        fs::{FlockOperation, flock},
        io::Errno,
    };

    let mut operation = FlockOperation::NonBlockingLockExclusive;
    loop {
        match flock(file, operation) {
            Err(Errno::WOULDBLOCK) => {
                tracing::info!(
                    lock = %path.display(),
                    "waiting for another Arrowhead writer to finish a metrics change"
                );
                operation = FlockOperation::LockExclusive;
            }
            Err(Errno::INTR) => {}
            result => return result.map_err(io::Error::from),
        }
    }
}

#[cfg(not(unix))]
fn lock_exclusive(_file: &fs::File, _path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "metrics writes need advisory file locking, which Arrowhead implements only on Unix",
    ))
}

/// Re-index one metrics file from a single open handle. The modification time is read before
/// the rows, so a concurrent outside edit makes the recorded time older than the content and
/// the next index pass reads the file again.
fn refresh_index_for_file(
    vault: &Vault,
    database: &IndexDatabase,
    relative_path: &Path,
) -> Result<()> {
    let file = contained_fs::open_file(&vault.paths().root, relative_path)
        .map_err(|refusal| refused(vault, refusal, "index", relative_path))?;
    let absolute_path = vault.note_path(relative_path);
    let file_modified_at: DateTime<Utc> = file
        .metadata()
        .with_context(|| format!("failed to inspect metrics file {}", absolute_path.display()))?
        .modified()
        .with_context(|| format!("failed to read metrics mtime {}", absolute_path.display()))?
        .into();
    let rows = parse_metrics_reader(BufReader::new(file), &absolute_path)?;
    database.upsert_metrics_file(
        &relative_path.to_string_lossy(),
        file_modified_at,
        &rows,
        Utc::now(),
    )
}

fn render_validated_metric_line(record: &MetricRecord, source_file: &Path) -> Result<String> {
    let raw_line = render_metric_record_line(record)?;
    let parsed = parse_metrics_line(&raw_line, source_file, 1);
    let errors = parsed
        .issues
        .iter()
        .filter(|issue| issue.severity == MetricIssueSeverity::Error)
        .collect::<Vec<_>>();
    if errors.is_empty() {
        return Ok(raw_line);
    }

    bail!(
        "metric row is invalid: {}",
        describe_validation_issues(&errors)
    )
}

fn render_metric_record_line(record: &MetricRecord) -> Result<String> {
    let mut object = Map::new();
    object.insert("id".to_string(), Value::String(record.id.clone()));
    object.insert("ts".to_string(), Value::String(record.ts.to_rfc3339()));
    if let Some(date) = record.date {
        object.insert("date".to_string(), Value::String(date.to_string()));
    }
    object.insert("key".to_string(), Value::String(record.key.clone()));
    object.insert(
        "value".to_string(),
        Value::Number(
            Number::from_f64(record.value)
                .ok_or_else(|| anyhow!("metric value must be a finite number"))?,
        ),
    );
    if let Some(unit) = record.unit.as_ref() {
        object.insert("unit".to_string(), Value::String(unit.clone()));
    }
    object.insert("source".to_string(), Value::String(record.source.clone()));
    if let Some(origin_id) = record.origin_id.as_ref() {
        object.insert("origin_id".to_string(), Value::String(origin_id.clone()));
    }
    if let Some(note) = record.note.as_ref() {
        object.insert("note".to_string(), Value::String(note.clone()));
    }
    if let Some(context) = record.context.as_ref() {
        object.insert("context".to_string(), Value::Object(context.clone()));
    }
    if !record.tags.is_empty() {
        object.insert(
            "tags".to_string(),
            Value::Array(
                record
                    .tags
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect::<Vec<_>>(),
            ),
        );
    }
    for (field, value) in &record.extra_fields {
        if object.contains_key(field) {
            bail!("extra field `{field}` would overwrite a metric field");
        }
        object.insert(field.clone(), value.clone());
    }

    serde_json::to_string(&Value::Object(object)).context("failed to serialise metric row")
}

fn apply_optional_patch<T>(current: Option<T>, patch: PatchValue<T>) -> Option<T> {
    match patch {
        PatchValue::Unchanged => current,
        PatchValue::Set(value) => Some(value),
        PatchValue::Clear => None,
    }
}

fn normalise_tags(tags: Vec<String>) -> Vec<String> {
    let mut tags = tags
        .into_iter()
        .filter_map(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        })
        .collect::<Vec<_>>();
    tags.sort();
    tags.dedup();
    tags
}

fn trim_optional_string(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn describe_validation_issues(issues: &[&MetricValidationIssue]) -> String {
    issues
        .iter()
        .map(|issue| {
            if let Some(field) = issue.field.as_deref() {
                format!("{} ({field})", issue.message)
            } else {
                issue.message.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn generate_metric_id() -> String {
    const CROCKFORD_BASE32: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    let timestamp_ms = Utc::now().timestamp_millis() as u64;
    let mut bytes = [0_u8; 16];
    bytes[0] = ((timestamp_ms >> 40) & 0xff) as u8;
    bytes[1] = ((timestamp_ms >> 32) & 0xff) as u8;
    bytes[2] = ((timestamp_ms >> 24) & 0xff) as u8;
    bytes[3] = ((timestamp_ms >> 16) & 0xff) as u8;
    bytes[4] = ((timestamp_ms >> 8) & 0xff) as u8;
    bytes[5] = (timestamp_ms & 0xff) as u8;
    rand::thread_rng().fill_bytes(&mut bytes[6..]);

    let mut value = u128::from_be_bytes(bytes);
    let mut output = ['0'; 26];
    for index in (0..26).rev() {
        output[index] = CROCKFORD_BASE32[(value & 0x1f) as usize] as char;
        value >>= 5;
    }
    output.iter().collect()
}

fn generate_unique_metric_id(used_ids: &mut BTreeSet<String>) -> String {
    loop {
        let candidate = generate_metric_id();
        if used_ids.insert(candidate.clone()) {
            return candidate;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MetricsService, VaultConfig, sqlite::IndexDatabase};
    use tempfile::TempDir;

    fn build_service() -> (TempDir, MetricsMutationService, MetricsService) {
        let dir = TempDir::new().expect("tempdir");
        let vault_root = dir.path().join("vault");
        fs::create_dir_all(&vault_root).expect("create vault");
        let (mutation, read) = open_service(&vault_root);
        (dir, mutation, read)
    }

    /// Opens an independent vault handle and index connection pool, as a separate
    /// MCP runtime or CLI invocation would.
    fn open_service(vault_root: &Path) -> (MetricsMutationService, MetricsService) {
        let vault =
            Arc::new(Vault::new(VaultConfig::new(vault_root.to_path_buf())).expect("vault"));
        vault.ensure_arrowhead_dirs().expect("arrowhead dirs");
        let database = Arc::new(
            IndexDatabase::open(vault.paths().arrowhead_dir.join("index.db")).expect("database"),
        );
        let mutation = MetricsMutationService::new(vault, Arc::clone(&database));
        (mutation, MetricsService::new(database))
    }

    fn create_request(file: &str, id: &str, value: f64) -> MetricCreateRequest {
        MetricCreateRequest {
            file: Some(PathBuf::from(file)),
            id: Some(id.to_string()),
            ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
            key: "body.weight".to_string(),
            value,
            source: "withings".to_string(),
            date: None,
            unit: Some("kg".to_string()),
            origin_id: None,
            note: None,
            context: None,
            tags: Vec::new(),
            extra_fields: BTreeMap::new(),
        }
    }

    fn metric_values_on_disk(vault_root: &Path) -> BTreeMap<String, Vec<f64>> {
        let vault = Vault::new(VaultConfig::new(vault_root.to_path_buf())).expect("vault");
        let mut values = BTreeMap::<String, Vec<f64>>::new();
        for file in vault.metrics_files().expect("metrics files") {
            for row in crate::parse_metrics_file(&file.absolute_path).expect("parse metrics file") {
                let record = row.record.expect("structurally valid row");
                values.entry(record.id).or_default().push(record.value);
            }
        }
        values
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_writers_from_separate_services_keep_every_accepted_change() {
        const FILE: &str = "Metrics/Shared.metrics.ndjson";
        const PAIRS: usize = 8;
        let (dir, seed_service, read) = build_service();
        let vault_root = dir.path().join("vault");
        for index in 0..PAIRS {
            seed_service
                .create(create_request(
                    FILE,
                    &format!("01SEED{index}"),
                    index as f64,
                ))
                .await
                .expect("seed record");
        }

        let services = (0..4)
            .map(|_| open_service(&vault_root).0)
            .collect::<Vec<_>>();
        let barrier = Arc::new(tokio::sync::Barrier::new(PAIRS * 2));
        let mut tasks = Vec::new();
        for index in 0..PAIRS {
            let creator = services[index % services.len()].clone();
            let updater = services[(index + 1) % services.len()].clone();
            let create_barrier = Arc::clone(&barrier);
            let update_barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                create_barrier.wait().await;
                let id = format!("01NEW{index}");
                let request = create_request(FILE, &id, 200.0 + index as f64);
                creator
                    .create(request)
                    .await
                    .map(|_| ())
                    .map_err(|err| format!("create {id}: {err:#}"))
            }));
            tasks.push(tokio::spawn(async move {
                update_barrier.wait().await;
                let id = format!("01SEED{index}");
                let request = MetricUpdateRequest {
                    metric_id: id.clone(),
                    value: Some(100.0 + index as f64),
                    ..MetricUpdateRequest::default()
                };
                updater
                    .update(request)
                    .await
                    .map(|_| ())
                    .map_err(|err| format!("update {id}: {err:#}"))
            }));
        }
        let mut failures = Vec::new();
        for task in tasks {
            if let Err(message) = task.await.expect("join writer") {
                failures.push(message);
            }
        }
        assert!(
            failures.is_empty(),
            "rejected concurrent writes: {failures:#?}"
        );

        let expected = (0..PAIRS)
            .flat_map(|index| {
                [
                    (format!("01SEED{index}"), vec![100.0 + index as f64]),
                    (format!("01NEW{index}"), vec![200.0 + index as f64]),
                ]
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(metric_values_on_disk(&vault_root), expected);

        let files = read.list_files().await.expect("list files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].record_count, expected.len() as u64);
        for (id, values) in &expected {
            let indexed = read
                .read_record(id)
                .await
                .expect("read indexed record")
                .unwrap_or_else(|| panic!("index is missing {id}"));
            assert_eq!(indexed.record.value, values[0], "index value for {id}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn racing_creates_with_the_same_id_accept_exactly_one() {
        const RACERS: usize = 8;
        const CONTESTED: &str = "01CONTESTED000000000000000";
        let (dir, _service, _read) = build_service();
        let vault_root = dir.path().join("vault");
        let services = (0..4)
            .map(|_| open_service(&vault_root).0)
            .collect::<Vec<_>>();
        let barrier = Arc::new(tokio::sync::Barrier::new(RACERS));
        let tasks = (0..RACERS)
            .map(|index| {
                let service = services[index % services.len()].clone();
                let barrier = Arc::clone(&barrier);
                tokio::spawn(async move {
                    barrier.wait().await;
                    let file = format!("Metrics/Racer{index}.metrics.ndjson");
                    service
                        .create(create_request(&file, CONTESTED, index as f64))
                        .await
                })
            })
            .collect::<Vec<_>>();

        let mut accepted = 0;
        let mut unexpected_errors = Vec::new();
        for task in tasks {
            match task.await.expect("join racer") {
                Ok(_) => accepted += 1,
                Err(err) if err.to_string().contains("already exists") => {}
                Err(err) => unexpected_errors.push(format!("{err:#}")),
            }
        }
        let stored_rows = metric_values_on_disk(&vault_root)
            .get(CONTESTED)
            .map_or(0, Vec::len);
        assert_eq!(
            (accepted, stored_rows, unexpected_errors),
            (1, 1, Vec::<String>::new()),
            "(accepted creates, stored rows, non-duplicate errors) for the contested id"
        );
    }

    #[tokio::test]
    async fn create_writes_to_default_file_and_indexes_record() {
        let (_dir, mutation, read) = build_service();
        let created = mutation
            .create(MetricCreateRequest {
                file: None,
                id: Some("01TESTCREATE00000000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: Some(NaiveDate::from_ymd_opt(2026, 4, 14).expect("date")),
                unit: Some("kg".to_string()),
                origin_id: None,
                note: Some("Morning weigh-in".to_string()),
                context: None,
                tags: vec!["health".to_string(), "weight".to_string()],
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("create record");

        assert_eq!(
            created.source_file,
            PathBuf::from("Metrics/All.metrics.ndjson")
        );
        let fetched = read
            .read_record("metric:01TESTCREATE00000000000000")
            .await
            .expect("read record")
            .expect("record present");
        assert_eq!(fetched.record.value, 105.6);
        assert_eq!(
            fetched.record.tags,
            vec!["health".to_string(), "weight".to_string()]
        );
    }

    #[tokio::test]
    async fn create_rejects_noncanonical_ids_before_writing() -> Result<()> {
        let (dir, mutation, read) = build_service();
        let file = "Metrics/Test.metrics.ndjson";
        let path = dir.path().join("vault").join(file);
        let original = mutation.create(create_request(file, "A", 1.0)).await?;
        let bytes = fs::read(&path)?;
        for id in [" A ", "metric:A", "metric:", " B ", "metric:B"] {
            assert!(
                mutation
                    .create(create_request(file, id, 2.0))
                    .await
                    .is_err()
            );
            assert_eq!(fs::read(&path)?, bytes);
            assert_eq!(
                read.read_record("metric:A").await?.as_ref(),
                Some(&original)
            );
        }
        let mut request = create_request(file, "B", 2.0);
        request.extra_fields.insert("id".into(), Value::from("A"));
        assert!(mutation.create(request).await.is_err());
        assert_eq!(fs::read(&path)?, bytes);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_rows_still_reserve_their_ids() -> Result<()> {
        let (dir, mutation, _) = build_service();
        let file = "Metrics/Test.metrics.ndjson";
        let path = dir.path().join("vault").join(file);
        fs::create_dir_all(path.parent().unwrap())?;
        let original = r#"{"id":" A ","value":"broken"}"#;
        fs::write(&path, original)?;
        assert!(
            mutation
                .create(create_request(file, "A", 1.0))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(path)?, original);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_prefixed_id_blocks_creating_its_unprefixed_sibling() -> Result<()> {
        let (dir, mutation, _) = build_service();
        let file = "Metrics/Test.metrics.ndjson";
        let path = dir.path().join("vault").join(file);
        let first = mutation.create(create_request(file, "A", 1.0)).await?;
        let legacy = first.raw_line.replace(r#""A""#, r#""metric:A""#);
        fs::write(&path, &legacy)?;
        assert!(
            mutation
                .create(create_request(file, "A", 1.0))
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(path)?, legacy);
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_legacy_references_never_pick_a_sibling() -> Result<()> {
        let (dir, mutation, read) = build_service();
        let file = "Metrics/Test.metrics.ndjson";
        let path = dir.path().join("vault").join(file);
        let first = mutation.create(create_request(file, "A", 1.0)).await?;
        let second = first.raw_line.replace(r#""A""#, r#""metric:A""#);
        let bytes = format!("{}\n{second}\n", first.raw_line);
        fs::write(&path, &bytes)?;
        refresh_index_for_file(&mutation.vault, &mutation.database, Path::new(file))?;
        assert!(read.read_record("metric:A").await.is_err());
        assert!(
            mutation
                .update(MetricUpdateRequest {
                    metric_id: "metric:A".into(),
                    value: Some(5.0),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert!(mutation.delete("metric:A").await.is_err());
        assert_eq!(fs::read_to_string(path)?, bytes);
        assert_eq!(read.read_record("A").await?, Some(first));
        Ok(())
    }

    #[tokio::test]
    async fn updates_preserve_invalid_source_rows_and_allow_warnings() -> Result<()> {
        let (dir, mutation, read) = build_service();
        let file = "Metrics/Test.metrics.ndjson";
        let path = dir.path().join("vault").join(file);
        let first = mutation.create(create_request(file, "A", 1.0)).await?;
        let update = MetricUpdateRequest {
            metric_id: "A".into(),
            value: Some(2.0),
            ..Default::default()
        };
        for field in [
            r#""context":["legacy"]"#,
            r#""date":"invalid""#,
            r#""tags":["ok",1]"#,
        ] {
            let bytes = format!("{{{field},{}\n", &first.raw_line[1..]);
            fs::write(&path, &bytes)?;
            assert!(mutation.update(update.clone()).await.is_err(), "{field}");
            assert_eq!(fs::read_to_string(&path)?, bytes);
            assert_eq!(read.read_record("A").await?.as_ref(), Some(&first));
        }
        let custom = format!(r#"{{"custom":true,{}"#, &first.raw_line[1..]);
        fs::write(&path, custom)?;
        let updated = mutation.update(update).await?;
        assert_eq!(updated.record.extra_fields["custom"], true);
        assert_eq!(updated.record.value, 2.0);
        Ok(())
    }

    #[tokio::test]
    async fn update_rewrites_existing_metric_record() {
        let (_dir, mutation, read) = build_service();
        let created = mutation
            .create(MetricCreateRequest {
                file: Some(PathBuf::from("Metrics/Body.metrics.ndjson")),
                id: Some("01TESTUPDATE00000000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: None,
                unit: Some("kg".to_string()),
                origin_id: None,
                note: None,
                context: None,
                tags: Vec::new(),
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("create");

        let updated = mutation
            .update(MetricUpdateRequest {
                metric_id: created.record.id.clone(),
                value: Some(104.9),
                note: PatchValue::Set("Corrected measurement".to_string()),
                ..MetricUpdateRequest::default()
            })
            .await
            .expect("update");

        assert_eq!(updated.record.value, 104.9);
        assert_eq!(
            updated.record.note.as_deref(),
            Some("Corrected measurement")
        );
        let fetched = read
            .read_record(&created.record.id)
            .await
            .expect("read updated")
            .expect("updated record present");
        assert_eq!(fetched.record.value, 104.9);
    }

    #[tokio::test]
    async fn delete_removes_metric_record_and_refreshes_index() {
        let (_dir, mutation, read) = build_service();
        let created = mutation
            .create(MetricCreateRequest {
                file: Some(PathBuf::from("Metrics/Body.metrics.ndjson")),
                id: Some("01TESTDELETE00000000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: None,
                unit: Some("kg".to_string()),
                origin_id: None,
                note: None,
                context: None,
                tags: Vec::new(),
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("create");

        let deleted = mutation
            .delete(&created.record.id)
            .await
            .expect("delete record");
        assert_eq!(deleted.metric_id, created.record.id);
        assert!(
            read.read_record(&deleted.metric_id)
                .await
                .expect("read after delete")
                .is_none()
        );
    }

    #[tokio::test]
    async fn delete_last_record_removes_empty_metrics_file() {
        let (_dir, mutation, read) = build_service();
        let created = mutation
            .create(MetricCreateRequest {
                file: Some(PathBuf::from("Metrics/Body.metrics.ndjson")),
                id: Some("01TESTDELETEFILE0000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: None,
                unit: Some("kg".to_string()),
                origin_id: None,
                note: None,
                context: None,
                tags: Vec::new(),
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("create");

        mutation
            .delete(&created.record.id)
            .await
            .expect("delete record");

        let metrics_file = mutation
            .vault
            .note_path(Path::new("Metrics/Body.metrics.ndjson"));
        assert!(
            !metrics_file.exists(),
            "deleting the last record should remove the empty file"
        );
        assert!(
            read.list_files().await.expect("list files").is_empty(),
            "deleting the last record should remove the file from the index"
        );
    }

    #[tokio::test]
    async fn duplicate_ids_make_delete_ambiguous() {
        let (_dir, mutation, _read) = build_service();
        let vault = mutation.vault.as_ref();
        let file_a = vault.note_path("Metrics/A.metrics.ndjson");
        let file_b = vault.note_path("Metrics/B.metrics.ndjson");
        fs::create_dir_all(file_a.parent().expect("metrics dir")).expect("create metrics dir");
        fs::write(
            &file_a,
            "{\"id\":\"01DUPLICATE00000000000000\",\"ts\":\"2026-04-14T08:30:00+04:00\",\"key\":\"body.weight\",\"value\":105.6,\"unit\":\"kg\",\"source\":\"withings\"}\n",
        )
        .expect("write file a");
        fs::write(
            &file_b,
            "{\"id\":\"01DUPLICATE00000000000000\",\"ts\":\"2026-04-15T08:30:00+04:00\",\"key\":\"body.weight\",\"value\":104.9,\"unit\":\"kg\",\"source\":\"withings\"}\n",
        )
        .expect("write file b");

        let err = mutation
            .delete("01DUPLICATE00000000000000")
            .await
            .expect_err("duplicate ids should block delete");
        assert!(
            err.to_string().contains("ambiguous"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn create_file_creates_empty_metrics_file_and_indexes_it() {
        let (_dir, mutation, read) = build_service();

        let created = mutation
            .create_file(Path::new("Metrics/Health.metrics.ndjson"))
            .await
            .expect("create file");

        assert_eq!(
            created.relative_path,
            PathBuf::from("Metrics/Health.metrics.ndjson")
        );
        assert!(
            mutation.vault.note_path(&created.relative_path).exists(),
            "created file should exist on disk"
        );

        let files = read.list_files().await.expect("list files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, created.relative_path);
        assert_eq!(files[0].row_count, 0);
    }

    #[tokio::test]
    async fn rename_file_moves_metrics_file_and_updates_index() {
        let (_dir, mutation, read) = build_service();

        mutation
            .create(MetricCreateRequest {
                file: Some(PathBuf::from("Metrics/Legacy.metrics.ndjson")),
                id: Some("01TESTRENAME00000000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: None,
                unit: Some("kg".to_string()),
                origin_id: None,
                note: None,
                context: None,
                tags: Vec::new(),
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("seed file");

        let renamed = mutation
            .rename_file(
                Path::new("Metrics/Legacy.metrics.ndjson"),
                Path::new("Metrics/Body.metrics.ndjson"),
            )
            .await
            .expect("rename file");

        assert_eq!(
            renamed.source_path,
            PathBuf::from("Metrics/Legacy.metrics.ndjson")
        );
        assert_eq!(
            renamed.destination_path,
            PathBuf::from("Metrics/Body.metrics.ndjson")
        );
        assert!(
            !mutation
                .vault
                .note_path("Metrics/Legacy.metrics.ndjson")
                .exists(),
            "source file should be removed"
        );
        assert!(
            mutation
                .vault
                .note_path("Metrics/Body.metrics.ndjson")
                .exists(),
            "destination file should exist"
        );

        let files = read.list_files().await.expect("list files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, renamed.destination_path);
        assert_eq!(
            read.read_record("01TESTRENAME00000000000000")
                .await
                .expect("read renamed record")
                .expect("record present")
                .source_file,
            PathBuf::from("Metrics/Body.metrics.ndjson")
        );
    }

    #[tokio::test]
    async fn delete_file_removes_metrics_file_and_index_rows() {
        let (_dir, mutation, read) = build_service();

        mutation
            .create(MetricCreateRequest {
                file: Some(PathBuf::from("Metrics/Legacy.metrics.ndjson")),
                id: Some("01TESTFILEDELETE0000000000".to_string()),
                ts: DateTime::parse_from_rfc3339("2026-04-14T08:30:00+04:00").expect("ts"),
                key: "body.weight".to_string(),
                value: 105.6,
                source: "withings".to_string(),
                date: None,
                unit: Some("kg".to_string()),
                origin_id: None,
                note: None,
                context: None,
                tags: Vec::new(),
                extra_fields: BTreeMap::new(),
            })
            .await
            .expect("seed file");

        let deleted = mutation
            .delete_file(Path::new("Metrics/Legacy.metrics.ndjson"))
            .await
            .expect("delete file");

        assert_eq!(
            deleted.relative_path,
            PathBuf::from("Metrics/Legacy.metrics.ndjson")
        );
        assert_eq!(deleted.row_count, 1);
        assert!(
            !mutation
                .vault
                .note_path("Metrics/Legacy.metrics.ndjson")
                .exists(),
            "deleted file should be removed from disk"
        );
        assert!(
            read.list_files().await.expect("list files").is_empty(),
            "deleted file should be removed from index"
        );
    }

    #[tokio::test]
    async fn assign_missing_ids_rewrites_missing_id_rows_and_refreshes_index() {
        let (_dir, mutation, read) = build_service();
        let path = mutation.vault.note_path("Metrics/Legacy.metrics.ndjson");
        fs::create_dir_all(path.parent().expect("metrics dir")).expect("create metrics dir");
        fs::write(
            &path,
            concat!(
                r#"{"ts":"2026-04-14T08:30:00+04:00","key":"body.weight","value":105.6,"unit":"kg","source":"withings"}"#,
                "\n",
                r#"{"id":"01HASID000000000000000000","ts":"2026-04-15T08:30:00+04:00","key":"body.weight","value":104.9,"unit":"kg","source":"withings"}"#,
                "\n"
            ),
        )
        .expect("write legacy file");

        let summary = mutation
            .assign_missing_ids(Some(Path::new("Metrics/Legacy.metrics.ndjson")))
            .await
            .expect("assign missing ids");

        assert_eq!(summary.total_assigned, 1);
        assert_eq!(summary.files.len(), 1);
        assert_eq!(summary.files[0].assigned_count, 1);

        let content = fs::read_to_string(&path).expect("read rewritten file");
        assert!(content.contains("\"id\":\"01HASID000000000000000000\""));
        assert!(
            content
                .lines()
                .next()
                .is_some_and(|line| line.contains("\"id\":\"")),
            "first legacy row should receive a generated id"
        );

        let files = read.list_files().await.expect("list files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].record_count, 2);
    }

    /// Every entry below `root` without following symlinks: file contents, link targets, and
    /// folders. Skips Arrowhead's own folder, which holds the index and the write lock.
    #[cfg(unix)]
    fn tree(root: &Path) -> BTreeMap<PathBuf, String> {
        let mut entries = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                let relative = path.strip_prefix(root).expect("relative").to_path_buf();
                if relative == Path::new(".arrowhead") {
                    continue;
                }
                let file_type = fs::symlink_metadata(&path).expect("metadata").file_type();
                let entry = if file_type.is_symlink() {
                    format!("-> {}", fs::read_link(&path).expect("read link").display())
                } else if file_type.is_dir() {
                    stack.push(path.clone());
                    "folder".to_string()
                } else {
                    fs::read_to_string(&path).expect("read file")
                };
                entries.insert(relative, entry);
            }
        }
        entries
    }

    #[cfg(unix)]
    fn metric_line(id: &str, source: &str) -> String {
        format!(
            r#"{{"id":"{id}","ts":"2026-04-14T08:30:00+04:00","key":"body.weight","value":1.0,"source":"{source}"}}"#
        ) + "\n"
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metrics_changes_never_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let (dir, inner, _read) = build_service();
        let (linked_dir, root_linked, _linked_read) = build_service();
        let vault = dir.path().join("vault");
        let linked_vault = linked_dir.path().join("vault");
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("linked/sub")).expect("outside folders");
        fs::write(
            outside.join("linked/Out.metrics.ndjson"),
            metric_line("01OUT", "outside"),
        )
        .expect("outside file");
        fs::write(
            outside.join("linked/sub/Doomed.metrics.ndjson"),
            metric_line("01DOOM", "outside"),
        )
        .expect("outside file");
        fs::write(
            outside.join("secret.metrics.ndjson"),
            metric_line("01SECRET", "outside"),
        )
        .expect("outside file");
        fs::write(
            outside.join("linked/Data.metrics.ndjson"),
            metric_line("01ROW1", "outside")
                + &metric_line("01ROW2", "outside")
                + r#"{"ts":"2026-04-14T08:30:00+04:00","key":"body.weight","value":3.0,"source":"outside"}"#
                + "\n",
        )
        .expect("outside rows");
        fs::write(
            outside.join("linked/Only.metrics.ndjson"),
            metric_line("01ONLY", "outside"),
        )
        .expect("outside rows");
        fs::create_dir_all(vault.join("Metrics")).expect("metrics folder");
        fs::write(
            vault.join("Metrics/Local.metrics.ndjson"),
            metric_line("01LOCAL", "vault"),
        )
        .expect("vault file");
        symlink(outside.join("linked"), vault.join("Metrics/Linked")).expect("folder link");
        symlink(
            outside.join("secret.metrics.ndjson"),
            vault.join("Metrics/Alias.metrics.ndjson"),
        )
        .expect("file link");
        symlink(
            outside.join("planted.metrics.ndjson"),
            vault.join("Metrics/Dangling.metrics.ndjson"),
        )
        .expect("dangling link");
        symlink(outside.join("linked"), linked_vault.join("Metrics")).expect("root link");
        let trees = || (tree(&outside), tree(&vault), tree(&linked_vault));
        let before = trees();

        let path = Path::new;
        let request = |file: Option<&str>, id: &str| MetricCreateRequest {
            file: file.map(PathBuf::from),
            ..create_request("Metrics/Unused.metrics.ndjson", id, 9.0)
        };
        let update = MetricUpdateRequest {
            metric_id: "01ROW1".to_string(),
            value: Some(99.0),
            ..MetricUpdateRequest::default()
        };
        let attempts: Vec<(&str, Result<()>)> = vec![
            (
                "create through a folder link",
                inner
                    .create(request(Some("Metrics/Linked/New.metrics.ndjson"), "01NEW1"))
                    .await
                    .map(drop),
            ),
            (
                "create into a file link",
                inner
                    .create(request(Some("Metrics/Alias.metrics.ndjson"), "01NEW2"))
                    .await
                    .map(drop),
            ),
            (
                "create into a dangling link",
                inner
                    .create(request(Some("Metrics/Dangling.metrics.ndjson"), "01NEW3"))
                    .await
                    .map(drop),
            ),
            (
                "create file through a folder link",
                inner
                    .create_file(path("Metrics/Linked/New.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
            (
                "create file at a dangling link",
                inner
                    .create_file(path("Metrics/Dangling.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
            (
                "rename from a folder link",
                inner
                    .rename_file(
                        path("Metrics/Linked/Out.metrics.ndjson"),
                        path("Metrics/In.metrics.ndjson"),
                    )
                    .await
                    .map(drop),
            ),
            (
                "rename a file link",
                inner
                    .rename_file(
                        path("Metrics/Alias.metrics.ndjson"),
                        path("Metrics/In.metrics.ndjson"),
                    )
                    .await
                    .map(drop),
            ),
            (
                "rename into a folder link",
                inner
                    .rename_file(
                        path("Metrics/Local.metrics.ndjson"),
                        path("Metrics/Linked/Moved.metrics.ndjson"),
                    )
                    .await
                    .map(drop),
            ),
            (
                "rename onto a dangling link",
                inner
                    .rename_file(
                        path("Metrics/Local.metrics.ndjson"),
                        path("Metrics/Dangling.metrics.ndjson"),
                    )
                    .await
                    .map(drop),
            ),
            (
                "delete file through a folder link",
                inner
                    .delete_file(path("Metrics/Linked/sub/Doomed.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
            (
                "delete a file link",
                inner
                    .delete_file(path("Metrics/Alias.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
            (
                "assign ids through a folder link",
                inner
                    .assign_missing_ids(Some(path("Metrics/Linked/Out.metrics.ndjson")))
                    .await
                    .map(drop),
            ),
            (
                "update under a linked root",
                root_linked.update(update).await.map(drop),
            ),
            (
                "delete a row under a linked root",
                root_linked.delete("01ROW2").await.map(drop),
            ),
            (
                "delete the last row under a linked root",
                root_linked.delete("01ONLY").await.map(drop),
            ),
            (
                "assign ids under a linked root",
                root_linked.assign_missing_ids(None).await.map(drop),
            ),
            (
                "create in the default file under a linked root",
                root_linked.create(request(None, "01NEW4")).await.map(drop),
            ),
            (
                "create file under a linked root",
                root_linked
                    .create_file(path("Metrics/New.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
            (
                "rename under a linked root",
                root_linked
                    .rename_file(
                        path("Metrics/Data.metrics.ndjson"),
                        path("Metrics/Renamed.metrics.ndjson"),
                    )
                    .await
                    .map(drop),
            ),
            (
                "delete file under a linked root",
                root_linked
                    .delete_file(path("Metrics/Data.metrics.ndjson"))
                    .await
                    .map(drop),
            ),
        ];

        let followed = attempts
            .into_iter()
            .filter_map(|(attempt, result)| match result {
                Err(err) if err.to_string().contains("is a symbolic link") => None,
                other => Some(format!("{attempt}: {other:?}")),
            })
            .collect::<Vec<_>>();
        assert!(
            followed.is_empty(),
            "every change must refuse the symlink: {followed:#?}"
        );
        assert_eq!(
            trees(),
            before,
            "files outside the vault and both vaults stay untouched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_write_lock_is_refused() {
        let (dir, mutation, _read) = build_service();
        let planted = dir.path().join("planted.lock");
        std::os::unix::fs::symlink(&planted, dir.path().join("vault/.arrowhead/metrics.lock"))
            .expect("lock link");

        let err = mutation
            .create_file(Path::new("Metrics/Fine.metrics.ndjson"))
            .await
            .expect_err("a symlinked lock must be refused");

        assert!(
            format!("{err:#}").contains("failed to open metrics write lock"),
            "{err:#}"
        );
        assert!(!planted.exists(), "no file is created through the link");
        assert!(
            !dir.path().join("vault/Metrics").exists(),
            "nothing changes without the lock"
        );
    }

    #[tokio::test]
    async fn file_changes_prune_empty_folders_below_the_metrics_root_only() {
        let (dir, mutation, read) = build_service();
        let vault = dir.path().join("vault");
        mutation
            .create(create_request(
                "Metrics/2026/11/Day.metrics.ndjson",
                "01DAY",
                1.0,
            ))
            .await
            .expect("create in nested folders");
        mutation
            .rename_file(
                Path::new("Metrics/2026/11/Day.metrics.ndjson"),
                Path::new("Metrics/Archive/Day.metrics.ndjson"),
            )
            .await
            .expect("rename into another nested folder");
        assert!(
            !vault.join("Metrics/2026").exists(),
            "rename removes the source folders it empties"
        );
        mutation
            .create_file(Path::new("Metrics/Archive/Other.metrics.ndjson"))
            .await
            .expect("create a sibling file");
        mutation.delete("01DAY").await.expect("delete the last row");
        assert!(
            vault.join("Metrics/Archive").is_dir(),
            "a folder that still holds a file stays"
        );
        mutation
            .delete_file(Path::new("Metrics/Archive/Other.metrics.ndjson"))
            .await
            .expect("delete the sibling file");
        assert!(!vault.join("Metrics/Archive").exists());
        assert!(vault.join("Metrics").is_dir(), "the metrics root stays");
        assert!(read.list_files().await.expect("list files").is_empty());

        let nested_dir = TempDir::new().expect("tempdir");
        let nested = nested_dir.path().join("vault");
        fs::create_dir_all(nested.join(".arrowhead")).expect("arrowhead dir");
        crate::workspace::write_workspace_file(
            &nested
                .join(".arrowhead")
                .join(crate::workspace::WORKSPACE_CONFIG_FILE),
            &crate::workspace::WorkspaceFile {
                metrics: Some(crate::metrics::MetricsConfigFile {
                    root: Some("Data/Metrics".to_string()),
                    ..crate::metrics::MetricsConfigFile::default()
                }),
                ..crate::workspace::WorkspaceFile::default()
            },
        )
        .expect("write workspace config");
        let (nested_mutation, _nested_read) = open_service(&nested);
        nested_mutation
            .create_file(Path::new("Data/Metrics/Only.metrics.ndjson"))
            .await
            .expect("create under a nested root");
        nested_mutation
            .delete_file(Path::new("Data/Metrics/Only.metrics.ndjson"))
            .await
            .expect("delete under a nested root");
        assert!(
            nested.join("Data/Metrics").is_dir(),
            "a nested metrics root and its parents stay"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metrics_changes_need_the_exact_spelling_of_existing_folders() {
        let (dir, mutation, _read) = build_service();
        let vault = dir.path().join("vault");
        mutation
            .create(create_request(
                "Metrics/sub/Data.metrics.ndjson",
                "01CASE",
                1.0,
            ))
            .await
            .expect("seed a nested file");
        if !vault.join("Metrics/SUB").exists() {
            // On a case-sensitive filesystem `SUB` is a different, missing folder.
            return;
        }
        let before = tree(&vault);

        let err = mutation
            .create(create_request(
                "Metrics/SUB/Data.metrics.ndjson",
                "01ALIAS",
                2.0,
            ))
            .await
            .expect_err("another spelling of an existing folder must be refused");

        assert!(
            err.to_string()
                .contains("the vault spells `Metrics/SUB` as `Metrics/sub`"),
            "{err}"
        );
        assert_eq!(tree(&vault), before, "the refused create changes nothing");
    }
}
