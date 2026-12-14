// SPDX-License-Identifier: Apache-2.0

//! Online ingestion: documents encoded by the engine (ADR-0055).
//!
//! The caller hands over a JSONL file holding one document per line, in the
//! shape of the `documents` member of `docs/05-api.md`. Passages without a
//! vector are encoded here, in fp32, on CPU; passages with a vector keep it.
//! Every document then goes through the same door as a batch produced
//! elsewhere: this module writes a real batch directory (format v1) into
//! `<data>/tmp/online-<hash>/`, and [`crate::attach::attach`] validates and
//! applies it. The controls, the semantic table, the report and the recovery
//! are those of `attach`, unchanged (ADR-0055).
//!
//! # Determinism and idempotence
//!
//! The batch identity is derived from the bytes of the input file:
//! `batch_id = online-<blake3 of the file>`, and the manifest is a constant
//! except for the counts and the checksums of the two Parquet files. For a
//! given build of Crible, replaying the same file therefore regenerates the
//! same manifest and `attach` reports the original attach without writing
//! anything (INV-10). The producer version is the version of the online lot
//! format, not the version of the binary, so a replay after an upgrade keeps
//! the same identity and the same producer version.
//!
//! Determinism beyond one build is not claimed: the checksums cover the Parquet
//! bytes, and their encoding belongs to the `arrow` and `parquet` versions
//! (`created_by` is fixed here, the rest is not under our control). A replay
//! across an upgrade of those crates may therefore be refused as a
//! `batch_conflict`; ADR-0055 carries that residual risk in "À surveiller".
//!
//! # Length control before encoding
//!
//! The file is read twice. The first pass hashes the bytes, parses and
//! validates every document, and counts the tokens of every passage with the
//! [`TokenCounter`] of the model (control 8 of `docs/04`, **INV-11**). A passage
//! longer than `max_tokens` is refused there, before the fp32 graph is loaded
//! and before anything is written: a refused file never pays an ONNX Runtime
//! session. `attach` re-checks the lengths of the written batch, so the two
//! controls agree by construction.
//!
//! # Confidentiality and cleanup
//!
//! No document text, no field value and no vector ever reaches a message: the
//! errors name the document key (`doc_id#ord`), the line of the file and
//! figures only. The temporary directory is removed by a guard, on success as
//! on failure. A crash leaves an `online-*` pair behind; the next **write**
//! opening of an index deletes it with [`remove_stale_batches`], and only if it
//! can take the presence lock of that batch (ADR-0056): the lot of a writer
//! still at work is never deleted, and a read-only command never touches
//! `<data>/tmp` at all. The cleanup collects a leftover directory and an
//! **orphan lock file** alike. A guard whose directory cannot be removed keeps
//! its lock file on purpose, so the pair remains collectable instead of
//! leaving a directory no cleanup can prove dead.
//!
//! # Presence lock
//!
//! An ingestion takes an exclusive [`File::try_lock`] on
//! `<data>/tmp/online-<batch_id>.lock` before it creates the batch directory,
//! and holds it until after [`crate::attach::attach`]. Two ingestions of the
//! same file therefore serialise: the second fails with
//! [`ErrorCode::Overloaded`] without creating anything, and the caller retries
//! once the first has finished (ADR-0056). [`remove_stale_batches`] uses the
//! same lock to tell a live lot from a leftover: it deletes only what it can
//! lock.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, Date32Array, FixedSizeBinaryArray, Float64Array, Int64Array,
    StringArray, UInt32Array,
};
use arrow::datatypes::{DataType, Field, Schema as ArrowSchema, SchemaRef};
use arrow::record_batch::RecordBatch;
use crible_core::batch::{
    BATCH_FORMAT, BATCH_FORMAT_VERSION, BatchManifest, BatchMode, BatchModel, Chunker, Counts,
    Producer, Template, VectorDtype,
};
use crible_core::config::{FieldLevel, FieldType, IndexConfig, ReferencePrecision, Schema};
use crible_core::error::{CribleError, ErrorCode};
use crible_core::model::{ModelConfig, ModelKind};
use crible_core::path::path_component;
use crible_encode::{Model, TokenCounter};
use half::f16;
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::attach::AttachReport;
#[cfg(feature = "failpoints")]
use crate::attach::attach_with_observer;
#[cfg(not(feature = "failpoints"))]
use crate::attach::attach_with_progress;
use crate::batch_reader::{parquet_type, vector_width};
use crate::file_lock::{LockAttempt, lock_exclusive};
use crate::filters_index::date_days;
use crate::generation::ProtocolStep;
use crate::generation::{CommitStep, GenerationStore};
use crate::records;

/// Prefix of the batch identifier, and of its temporary directory.
const BATCH_PREFIX: &str = "online-";

/// Suffix of the presence lock of one online batch (ADR-0056).
const LOCK_SUFFIX: &str = ".lock";

/// Prefix of an index directory a `delete_index` job renamed before removing it
/// (ADR-0105, decision 6). The startup purges those leftovers like the
/// `online-*` ones.
const DELETED_PREFIX: &str = "deleted-";

/// Highest number of entries accepted by one online request
/// (`docs/05-api.md`, "Lot en ligne": 10 000 passages and `deletions` together,
/// ADR-0107).
pub const MAX_ONLINE_ENTRIES: u64 = 10_000;

/// Sub-directory of the data root that holds the temporary batches.
pub const TEMPORARY_DIRECTORY: &str = "tmp";

/// Version of the online lot format (ADR-0055). Incremented only when the
/// manifest of an online batch changes shape, never with the binary version.
const ONLINE_FORMAT_VERSION: &str = "1";

/// Producer name of an online batch, constant by decision (ADR-0055).
const PRODUCER_NAME: &str = "crible-online";

/// Producer host of an online batch, constant by decision (ADR-0055).
const PRODUCER_HOST: &str = "crible-online";

/// Sentinel creation time of an online batch: no control and no report reads
/// it, and a file modification time is not stable across copies (ADR-0055).
const CREATED_AT: &str = "1970-01-01T00:00:00Z";

/// Name of the `chunker` and `template` blocks: an online document is not
/// split and its text is encoded as given (ADR-0055).
const NO_TRANSFORM: &str = "none";

/// Version of the `chunker` and `template` blocks.
const NO_TRANSFORM_VERSION: &str = "1";

/// Rows per record batch in the Parquet files of the internal lot.
const ROWS_PER_RECORD_BATCH: usize = 8_192;

/// One document of the online lot, as the `documents` member of
/// `docs/05-api.md` carries it.
///
/// The HTTP route of P6 and `crible ingest` share this type, so that no
/// parallel format grows between them. The envelope refuses unknown members; a
/// key of `fields` is checked against the schema of the index, never silently
/// dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineDocument {
    /// External identifier of the document.
    pub doc_id: String,
    /// Producer-provided digest; derived from the passages when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_hash: Option<String>,
    /// Document fields, inherited by every passage.
    #[serde(default)]
    pub fields: Map<String, Value>,
    /// Passages of the document, in `ord` order; at least one.
    pub passages: Vec<OnlinePassage>,
}

/// One passage of an online document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlinePassage {
    /// Exact text indexed in BM25 and encoded when no vector is provided.
    pub text: String,
    /// Passage fields, specific to this passage.
    #[serde(default)]
    pub fields: Map<String, Value>,
    /// Vector of the passage, base64 of the little-endian fp32 components.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<String>,
}

/// Digest of a document whose `doc_hash` is absent: the blake3 of the canonical
/// JSON of its passages (ADR-0055).
///
/// The form is `blake3:<hex>`. The JSON array holds one object per passage, in
/// `ord` order, with the keys `ord`, `text` and `fields`, sorted at every level
/// as in ADR-0019. A change of a passage field alone therefore changes the
/// digest, which a digest over the texts alone would lose.
///
/// # Errors
///
/// [`ErrorCode::Internal`] when a document holds more passages than `u32::MAX`,
/// a size the batch format cannot number.
pub fn document_hash(document: &OnlineDocument) -> Result<String, CribleError> {
    if let Some(hash) = &document.doc_hash {
        return Ok(hash.clone());
    }
    let mut passages = Vec::with_capacity(document.passages.len());
    for (ord, passage) in document.passages.iter().enumerate() {
        let ord = u32::try_from(ord).map_err(|_| too_many_passages(&document.doc_id))?;
        passages.push(json!({
            "ord": ord,
            "text": passage.text,
            "fields": passage.fields,
        }));
    }
    let canonical = records::canonical_json(&Value::Array(passages))?;
    Ok(format!(
        "blake3:{}",
        blake3::hash(canonical.as_bytes()).to_hex()
    ))
}

/// One online ingestion, as `crible ingest` and the route of P6 describe it.
///
/// The members are the inputs of [`ingest`]; grouping them keeps the call site
/// readable and lets P6 build the same request from an HTTP body without
/// touching the signature.
pub struct OnlineIngest<'a> {
    /// JSONL file holding one document per line.
    pub documents: &'a Path,
    /// Root data directory of the instance; the internal batch goes to its
    /// `tmp/` sub-directory.
    pub data_dir: &'a Path,
    /// Configuration of the target index.
    pub index_config: &'a IndexConfig,
    /// Configuration resolved for the model of the index.
    pub model_config: &'a ModelConfig,
    /// Tokenizer of an `onnx` model (control 8, INV-11); required for `onnx`.
    pub token_counter: Option<&'a TokenCounter>,
    /// Loader of the fp32 encoder of an `onnx` model (control 9, INV-12);
    /// required for `onnx`.
    pub document_encoder: Option<&'a dyn Fn() -> Result<Arc<Model>, CribleError>>,
    /// Mode of the internal manifest: `upsert` only, `replace_all` is refused.
    pub mode: BatchMode,
}

/// Ingests one JSONL file of documents into `store`, then applies the internal
/// batch with [`crate::attach::attach`].
///
/// `data_dir` is the root data directory of the instance: the internal batch is
/// built under `<data_dir>/tmp`, outside the index, and removed before the call
/// returns.
///
/// `token_counter` and `document_encoder` follow [`crate::attach::attach`]:
/// the tokenizer counts the passages (control 8, INV-11), the loader gives the
/// fp32 encoder (control 9, INV-12). Both are required for an `onnx` model and
/// absent for an `external` one. The loader is called at most once here: the
/// encoder it returns serves the online encoding and the acceptance check of
/// `attach`, so a single fp32 graph is loaded.
///
/// `mode` is the mode of the internal manifest. The online lot accepts `upsert`
/// only, for the CLI as for the route of P6: `replace_all` is refused with
/// [`ErrorCode::InvalidRequest`], naming the mode (ADR-0055).
///
/// # Errors
///
/// - [`ErrorCode::InvalidRequest`] for a missing or invalid file, a file that
///   changes while it is read, a file holding more than `MAX_ONLINE_ENTRIES`
///   passages, an empty file, a passage without a vector on an `external`
///   model, a vector that is not base64 of `dims` fp32 components, an undeclared
///   or mistyped field, a passage longer than `max_tokens`, or `replace_all`;
/// - [`ErrorCode::Overloaded`] when another ingestion already holds the
///   presence lock of this batch (same input bytes, ADR-0056);
/// - the errors of [`crate::attach::attach`], which validates the internal
///   batch (model, checksums, lengths, acceptance, conflict).
pub fn ingest(
    store: &mut GenerationStore,
    request: &OnlineIngest<'_>,
) -> Result<AttachReport, CribleError> {
    let OnlineIngest {
        documents,
        data_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
        mode,
    } = *request;
    run(
        store,
        Source::File(documents),
        OnlineIdentity::FileBytes,
        data_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
        mode,
        &mut |_step| {},
        &mut |_step, _total| {},
    )
}

/// Identity of one online batch (ADR-0107, decision 2).
///
/// The CLI derives it from the bytes of its input file (ADR-0055); the route of
/// P6 takes it from the request body. This is the single constructor of a
/// `batch_id`: the two callers hand it over here, never deriving it themselves.
#[derive(Debug, Clone, Copy)]
pub enum OnlineIdentity<'a> {
    /// `online-<blake3 of the input file bytes>` (ADR-0055).
    FileBytes,
    /// The identifier of the request body, mandatory on the route.
    Given(&'a str),
}

/// One online batch whose documents are already parsed, as `POST
/// /v1/indexes/{index}/documents` builds it (ADR-0107).
///
/// The members are the inputs of [`ingest_documents`]; the batch goes through
/// the same internal lot as [`ingest`], so an online batch and a deposited batch
/// share one attach path, one report and one atomicity (INV-03).
pub struct OnlineDocuments<'a> {
    /// Identifier of the batch, taken from the body of the request.
    pub batch_id: &'a str,
    /// Documents to write, in the order of the body.
    pub documents: &'a [OnlineDocument],
    /// External identifiers to remove; their rows fall in the commit of the
    /// attach (ADR-0041, ADR-0107, decision 1).
    pub deletions: &'a [String],
    /// Root data directory of the instance; the internal batch goes to its
    /// `tmp/` sub-directory.
    pub data_dir: &'a Path,
    /// Configuration of the target index.
    pub index_config: &'a IndexConfig,
    /// Configuration resolved for the model of the index.
    pub model_config: &'a ModelConfig,
    /// Tokenizer of an `onnx` model (control 8, INV-11); required for `onnx`.
    pub token_counter: Option<&'a TokenCounter>,
    /// Loader of the fp32 encoder of an `onnx` model (control 9, INV-12);
    /// required for `onnx`.
    pub document_encoder: Option<&'a dyn Fn() -> Result<Arc<Model>, CribleError>>,
}

/// Ingests documents held in memory into `store`, as the route of P6 does.
///
/// The batch identity is the one of the body (ADR-0107, decision 2); the mode is
/// `upsert` only, as for [`ingest`] (ADR-0055). The body was already checked for
/// its shape before the job was queued; the validation of every document and the
/// attach itself run here, on the writer of the index.
///
/// # Errors
///
/// The errors of [`ingest`], with the identity and the deletions of the body.
pub fn ingest_documents(
    store: &mut GenerationStore,
    request: &OnlineDocuments<'_>,
) -> Result<AttachReport, CribleError> {
    ingest_documents_with_progress(store, request, &mut |_step, _total| {})
}

/// Same as [`ingest_documents`], and reports each step boundary of the attach
/// to `progress`, with the number of passages of the internal batch
/// (ADR-0134).
///
/// The encoding of the online batch runs before the internal batch and its
/// manifest exist, so it reports nothing: `progress` stays unpublished until
/// the attach, and the unit is passages from the first publication on
/// (ADR-0134, decision 5).
pub fn ingest_documents_with_progress<P>(
    store: &mut GenerationStore,
    request: &OnlineDocuments<'_>,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    ingest_documents_observed(store, request, &mut |_step| {}, progress)
}

/// Same as [`ingest_documents`], and reports the commit protocol of the attach
/// to `observer`.
///
/// Test hook: like [`crate::attach::attach_with_observer`], it only exists with
/// the `failpoints` cargo feature. A test that blocks in `observer` holds the
/// online attach exactly before or exactly after the SQLite `COMMIT`
/// while a search reads the published generation (INV-02).
#[cfg(feature = "failpoints")]
pub fn ingest_documents_with_observer<F, P>(
    store: &mut GenerationStore,
    request: &OnlineDocuments<'_>,
    observer: F,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    F: FnMut(CommitStep),
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    let mut observer = observer;
    ingest_documents_observed(store, request, &mut observer, progress)
}

/// The single body of the two online entry points.
fn ingest_documents_observed<F, P>(
    store: &mut GenerationStore,
    request: &OnlineDocuments<'_>,
    observer: &mut F,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    F: FnMut(CommitStep) + ?Sized,
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    let OnlineDocuments {
        batch_id,
        documents,
        deletions,
        data_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
    } = *request;
    run(
        store,
        Source::Documents {
            documents,
            deletions,
        },
        OnlineIdentity::Given(batch_id),
        data_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
        BatchMode::Upsert,
        observer,
        progress,
    )
}

/// Where the documents of one online batch come from.
enum Source<'a> {
    /// A JSONL file, surveyed twice so that its bytes are the batch identity
    /// (ADR-0055).
    File(&'a Path),
    /// Documents parsed from a request body (ADR-0107).
    Documents {
        documents: &'a [OnlineDocument],
        deletions: &'a [String],
    },
}

/// The single path of an online batch: survey, internal lot, attach.
#[allow(clippy::too_many_arguments)]
fn run<F, P>(
    store: &mut GenerationStore,
    source: Source<'_>,
    identity: OnlineIdentity<'_>,
    data_dir: &Path,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    token_counter: Option<&TokenCounter>,
    document_encoder: Option<&dyn Fn() -> Result<Arc<Model>, CribleError>>,
    mode: BatchMode,
    observer: &mut F,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    F: FnMut(CommitStep) + ?Sized,
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    if mode != BatchMode::Upsert {
        return Err(invalid(format!(
            "the online lot accepts mode '{}' only, got '{}': at most 10 000 passages per \
             request make '{}' unusable, and a batch deposited by a producer keeps that mode \
             (ADR-0055)",
            BatchMode::Upsert.as_str(),
            mode.as_str(),
            BatchMode::ReplaceAll.as_str()
        )));
    }
    // Caller faults of an `onnx` model, reported before any work as `attach`
    // does, without loading anything: the tokenizer and the loader are only
    // required here, never called.
    if model_config.kind == ModelKind::Onnx {
        if token_counter.is_none() {
            return Err(internal(
                "the index model is onnx, whose passage lengths must be checked, but the caller \
                 passed no token counter (INV-11)",
            ));
        }
        if document_encoder.is_none() {
            return Err(internal(
                "the index model is onnx, whose vectors must pass the acceptance check, but the \
                 caller passed no fp32 encoder (INV-12)",
            ));
        }
    }

    let survey = match &source {
        Source::File(documents) => survey_file(
            documents,
            identity,
            index_config,
            model_config,
            token_counter,
        )?,
        Source::Documents {
            documents,
            deletions,
        } => survey_documents(
            documents,
            deletions,
            identity,
            index_config,
            model_config,
            token_counter,
        )?,
    };
    // The presence lock is taken before anything is created and before the
    // fp32 graph is loaded: a contended ingestion fails without creating a
    // directory and without paying a session (ADR-0056).
    let directory = TemporaryBatch::create(data_dir, &temporary_name(&survey.batch_id))?;
    // The graph is loaded only when a passage needs encoding: a file that
    // brings every vector never pays a session for its own encoding.
    let encoder = if survey.encoded_passage.is_some() {
        Some(load_encoder(model_config, document_encoder)?)
    } else {
        None
    };
    let mut batch = InternalBatch::new(
        directory.path(),
        index_config,
        model_config,
        encoder.as_deref(),
    )?;
    match &source {
        Source::File(documents) => {
            let digest = visit_documents(documents, |document, _number| batch.push(&document))?;
            // The batch identity comes from the first pass. A file modified in
            // between would make `attach` store bytes that the `batch_id` does
            // not describe, so the second pass recomputes the digest and refuses
            // the lot (TOCTOU).
            let surveyed = survey.digest.as_deref().ok_or_else(|| {
                internal("the file identity of the online lot holds no digest of its bytes")
            })?;
            ensure_unchanged(&digest, surveyed, documents)?;
        }
        Source::Documents {
            documents,
            deletions,
        } => {
            batch.set_deletions(deletions)?;
            for document in *documents {
                batch.push(document)?;
            }
        }
    }
    let (counts, files) = batch.finish()?;
    write_manifest(
        directory.path(),
        &survey.batch_id,
        index_config,
        model_config,
        counts,
        files,
    )?;
    if counts != survey.counts {
        return Err(internal(format!(
            "the internal batch of '{}' holds {} document(s), {} passage(s) and {} deletion(s), \
             but the survey counted {}, {} and {}",
            survey.batch_id,
            counts.documents,
            counts.passages,
            counts.deletions,
            survey.counts.documents,
            survey.counts.passages,
            survey.counts.deletions
        )));
    }

    // One fp32 graph serves the online encoding and the acceptance check of
    // `attach` (ADR-0054): the second loader hands out the same session.
    let reload = encoder.as_ref().map(|model| {
        let model = Arc::clone(model);
        move || Ok(Arc::clone(&model))
    });
    let loader: Option<&dyn Fn() -> Result<Arc<Model>, CribleError>> = match &reload {
        Some(closure) => Some(closure),
        None => document_encoder,
    };
    // The guard removes the directory and its presence lock when this function
    // returns, on success as on failure.
    attached(
        store,
        directory.path(),
        index_config,
        model_config,
        token_counter,
        loader,
        observer,
        progress,
    )
}

/// Attaches the internal lot of an online batch, reporting the commit protocol
/// to `observer` when the `failpoints` build offers the hold.
#[cfg(feature = "failpoints")]
#[allow(clippy::too_many_arguments)]
fn attached<F, P>(
    store: &mut GenerationStore,
    batch_dir: &Path,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    token_counter: Option<&TokenCounter>,
    document_encoder: Option<&dyn Fn() -> Result<Arc<Model>, CribleError>>,
    observer: &mut F,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    F: FnMut(CommitStep) + ?Sized,
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    attach_with_observer(
        store,
        batch_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
        observer,
        progress,
    )
}

/// Attaches the internal lot of an online batch; the observer is not used by a
/// normal build.
#[cfg(not(feature = "failpoints"))]
#[allow(clippy::too_many_arguments)]
fn attached<F, P>(
    store: &mut GenerationStore,
    batch_dir: &Path,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    token_counter: Option<&TokenCounter>,
    document_encoder: Option<&dyn Fn() -> Result<Arc<Model>, CribleError>>,
    _observer: &mut F,
    progress: &mut P,
) -> Result<AttachReport, CribleError>
where
    F: FnMut(CommitStep) + ?Sized,
    P: FnMut(ProtocolStep, u64) + ?Sized,
{
    attach_with_progress(
        store,
        batch_dir,
        index_config,
        model_config,
        token_counter,
        document_encoder,
        progress,
    )
}

/// Deletes the `online-*` leftovers of a crash in `<data_dir>/tmp`.
///
/// A lot is **live** while a writer holds the exclusive lock of its
/// `<data_dir>/tmp/online-<batch_id>.lock` neighbour (ADR-0056). For every
/// `online-*` entry, this function takes that lock, then:
///
/// - on success, no writer holds the lot: it is a leftover, and the directory
///   (when it still exists) and the lock file are removed;
/// - on `WouldBlock`, a writer holds it: it is left untouched.
///
/// The lock is taken on the file the path currently names (see
/// `crate::file_lock::lock_exclusive`), so a path replaced under the caller
/// never yields a lock on a vanished inode.
///
/// Two kinds of residue are handled: the usual pair
/// `online-<batch_id>/` + `online-<batch_id>.lock`, and an **orphan lock
/// file** left when the directory was already gone (a crash between the two
/// deletions of the guard, or a failed acquisition). An orphan lock is removed
/// only if it can be locked, like any other residue.
///
/// Any other lock fault, such as a file system that cannot lock (a network
/// mount), removes nothing for that entry and logs a warning. The asymmetry is
/// deliberate: a leftover that accumulates is a cost, a deleted live lot is an
/// outage.
///
/// The caller runs this at a **write** opening only: a read-only command never
/// modifies `<data>/tmp` (ADR-0056).
///
/// # Errors
///
/// [`ErrorCode::Internal`] when the directory cannot be listed, or an unlocked
/// leftover cannot be removed.
pub fn remove_stale_batches(data_dir: &Path) -> Result<(), CribleError> {
    let root = data_dir.join(TEMPORARY_DIRECTORY);
    if !root.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(&root)
        .map_err(|error| io_error("list the temporary directory", &root, &error))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| io_error("read the temporary directory", &root, &error))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(DELETED_PREFIX) {
            // ADR-0105, decision 6: a `delete_index` job that stopped between the
            // rename and the removal leaves `deleted-<name>-<job_id>` in `tmp`.
            // No writer holds it: the job renamed the index it owned, so the
            // startup removes it without a presence lock.
            let path = entry.path();
            if path.is_dir() {
                match fs::remove_dir_all(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(io_error(
                            "remove the quarantined index of a deletion",
                            &path,
                            &error,
                        ));
                    }
                }
            } else {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(io_error(
                            "remove the quarantined entry of a deletion",
                            &path,
                            &error,
                        ));
                    }
                }
            }
            continue;
        }
        if !name.starts_with(BATCH_PREFIX) {
            continue;
        }
        let path = entry.path();
        // One directory `online-<id>` and its lock `online-<id>.lock` are the
        // two names of one lot. The lock is taken once, from whichever name is
        // seen: the directory while it exists, the orphan lock file otherwise.
        let (lock_path, directory) = if path.is_dir() {
            (root.join(format!("{name}{LOCK_SUFFIX}")), Some(path))
        } else if let Some(stem) = name.strip_suffix(LOCK_SUFFIX) {
            if !stem.starts_with(BATCH_PREFIX) {
                continue;
            }
            let directory = root.join(stem);
            if directory.exists() {
                // The directory entry handles this lot, with its lock.
                continue;
            }
            (path, None)
        } else {
            continue;
        };
        let _lock = match lock_exclusive(&lock_path, "presence lock of the online batch") {
            Ok(LockAttempt::Locked(lock)) => lock,
            Ok(LockAttempt::Busy) => {
                tracing::debug!(
                    path = %lock_path.display(),
                    "an online batch is held by another writer; it is left in place"
                );
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    path = %lock_path.display(),
                    %error,
                    "cannot take the presence lock of an online batch; the lot is left in place"
                );
                continue;
            }
        };
        if let Some(directory) = directory {
            match fs::remove_dir_all(&directory) {
                Ok(()) => {}
                // A concurrent writer finished between the listing and the
                // lock: there is nothing left to remove but the lock.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(io_error("remove the temporary batch", &directory, &error));
                }
            }
        }
        // Cleaning up deletes the lock file only while holding its lock, and
        // `lock_exclusive` has just checked that this handle is the file the
        // path names. Since no one but a lock holder unlinks the path, it still
        // names this file here: the two deletions (directory, then lock) cannot
        // leave a lock on a vanished inode behind them.
        match fs::remove_file(&lock_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io_error(
                    "remove the presence lock of a temporary batch",
                    &lock_path,
                    &error,
                ));
            }
        }
    }
    Ok(())
}

/// What the survey of one online batch learned.
struct Survey {
    /// `online-<blake3 of the file bytes>`, or the identifier of the body.
    batch_id: String,
    /// Hex digest of the file bytes, recomputed by the second pass; `None` for a
    /// body, whose identity is not derived from bytes (ADR-0107).
    digest: Option<String>,
    /// Rows the internal batch will hold.
    counts: Counts,
    /// Key of the first passage that needs the encoder (`doc_id#ord`), if any.
    encoded_passage: Option<String>,
}

/// The single constructor of a `batch_id` (ADR-0107, decision 2).
fn batch_id(identity: OnlineIdentity<'_>, digest: Option<&str>) -> Result<String, CribleError> {
    match identity {
        OnlineIdentity::FileBytes => {
            let digest = digest.ok_or_else(|| {
                internal("the file identity of an online batch needs the digest of its bytes")
            })?;
            Ok(format!("{BATCH_PREFIX}{digest}"))
        }
        OnlineIdentity::Given(name) => Ok(path_component(name, "batch id")?.to_owned()),
    }
}

/// Name of the temporary directory and of its presence lock, in `<data>/tmp`.
///
/// The CLI identity already starts with [`BATCH_PREFIX`]; a body identity does
/// not, so it is prefixed here. Both then form a residue the startup collects
/// ([`remove_stale_batches`]).
fn temporary_name(batch_id: &str) -> String {
    if batch_id.starts_with(BATCH_PREFIX) {
        batch_id.to_owned()
    } else {
        format!("{BATCH_PREFIX}{batch_id}")
    }
}

/// First pass over the input file: hashes it, validates every document and
/// counts the tokens of every passage, without writing anything and without
/// loading the graph.
fn survey_file(
    documents: &Path,
    identity: OnlineIdentity<'_>,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    token_counter: Option<&TokenCounter>,
) -> Result<Survey, CribleError> {
    let counter = match model_config.kind {
        ModelKind::External => None,
        ModelKind::Onnx => Some(token_counter.ok_or_else(|| {
            internal(
                "the index model is onnx, whose passage lengths must be checked, but the caller \
                 passed no token counter (INV-11)",
            )
        })?),
    };
    let limit = counter.map(TokenCounter::max_tokens);
    let file = open_input(documents)?;
    let mut reader = BufReader::new(file);
    let mut hasher = blake3::Hasher::new();
    let mut line = Vec::new();
    let mut number = 0_u64;
    let mut counts = Counts {
        documents: 0,
        passages: 0,
        deletions: 0,
    };
    let mut encoded_passage = None;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| io_error("read the input file", documents, &error))?;
        if read == 0 {
            break;
        }
        hasher.update(&line);
        number += 1;
        let document = parse_document(&line, number)?;
        check_fields(
            &document.fields,
            index_config,
            FieldLevel::Document,
            &format!("document '{}'", document.doc_id),
        )?;
        counts.documents = counts.documents.saturating_add(1);
        let after = counts
            .passages
            .saturating_add(u64::try_from(document.passages.len()).unwrap_or(u64::MAX));
        if after > MAX_ONLINE_ENTRIES {
            return Err(invalid(format!(
                "line {number} would bring the online lot to {after} passages, above the \
                 {MAX_ONLINE_ENTRIES} passages of one request (docs/05-api.md, \"Lot en \
                 ligne\"); split the file"
            )));
        }
        for (ord, passage) in document.passages.iter().enumerate() {
            let ord = u32::try_from(ord).map_err(|_| too_many_passages(&document.doc_id))?;
            let key = format!("{}#{ord}", document.doc_id);
            check_fields(
                &passage.fields,
                index_config,
                FieldLevel::Passage,
                &format!("passage '{key}'"),
            )?;
            if let Some(limit) = limit {
                let counter = counter.ok_or_else(|| {
                    internal("the token limit of an onnx model needs its token counter (INV-11)")
                })?;
                let tokens = counter.count_document(&passage.text)?;
                if u64::try_from(tokens).unwrap_or(u64::MAX) > u64::from(limit) {
                    return Err(invalid(format!(
                        "passage '{key}' of the online lot holds {tokens} tokens, above \
                         max_tokens = {limit} (control 8, INV-11); no model truncates a passage, \
                         shorten it or split it"
                    )));
                }
            }
            if passage.vector.is_none() {
                match model_config.kind {
                    ModelKind::External => {
                        return Err(invalid(format!(
                            "passage '{key}' of the online lot holds no vector, and the model '{}' \
                             of the index is external, which has no encoder; provide a vector",
                            model_config.name
                        )));
                    }
                    ModelKind::Onnx => {
                        encoded_passage.get_or_insert(key.clone());
                    }
                }
            }
            counts.passages = counts.passages.saturating_add(1);
        }
    }
    if counts.documents == 0 {
        return Err(invalid(format!(
            "{} holds no document; the online lot needs one JSON document per line",
            documents.display()
        )));
    }
    let digest = hasher.finalize().to_hex().to_string();
    Ok(Survey {
        batch_id: batch_id(identity, Some(&digest))?,
        digest: Some(digest),
        counts,
        encoded_passage,
    })
}

/// Survey of a body: validates every document and every deletion, and counts
/// the entries of the request.
///
/// The limit counts the passages described **and** the `doc_id` of `deletions`
/// (ADR-0107, decision 1 and `docs/05-api.md`, "Lot en ligne"). The checks of
/// fields, vectors and passage lengths are the ones of [`survey_file`], so a
/// body and a file are refused for the same reasons.
fn survey_documents(
    documents: &[OnlineDocument],
    deletions: &[String],
    identity: OnlineIdentity<'_>,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    token_counter: Option<&TokenCounter>,
) -> Result<Survey, CribleError> {
    let counter = match model_config.kind {
        ModelKind::External => None,
        ModelKind::Onnx => Some(token_counter.ok_or_else(|| {
            internal(
                "the index model is onnx, whose passage lengths must be checked, but the caller \
                 passed no token counter (INV-11)",
            )
        })?),
    };
    let limit = counter.map(TokenCounter::max_tokens);
    let mut counts = Counts {
        documents: 0,
        passages: 0,
        deletions: 0,
    };
    let mut encoded_passage = None;
    let mut seen_documents = HashSet::new();
    let mut seen_deletions = HashSet::new();
    for (position, document) in documents.iter().enumerate() {
        if document.doc_id.is_empty() {
            return Err(invalid(format!(
                "documents[{position}] has an empty doc_id"
            )));
        }
        if document.passages.is_empty() {
            return Err(invalid(format!(
                "documents[{position}]: document '{}' holds no passage; an online document \
                 carries at least one",
                document.doc_id
            )));
        }
        if !seen_documents.insert(document.doc_id.as_str()) {
            return Err(invalid(format!(
                "the doc_id '{}' appears twice in the documents of the online lot; a doc_id \
                 appears at most once in documents (ADR-0040)",
                document.doc_id
            )));
        }
        check_fields(
            &document.fields,
            index_config,
            FieldLevel::Document,
            &format!("document '{}'", document.doc_id),
        )?;
        counts.documents = counts.documents.saturating_add(1);
        for (ord, passage) in document.passages.iter().enumerate() {
            let ord = u32::try_from(ord).map_err(|_| too_many_passages(&document.doc_id))?;
            let key = format!("{}#{ord}", document.doc_id);
            check_fields(
                &passage.fields,
                index_config,
                FieldLevel::Passage,
                &format!("passage '{key}'"),
            )?;
            if let Some(limit) = limit {
                let counter = counter.ok_or_else(|| {
                    internal("the token limit of an onnx model needs its token counter (INV-11)")
                })?;
                let tokens = counter.count_document(&passage.text)?;
                if u64::try_from(tokens).unwrap_or(u64::MAX) > u64::from(limit) {
                    return Err(invalid(format!(
                        "passage '{key}' of the online lot holds {tokens} tokens, above \
                         max_tokens = {limit} (control 8, INV-11); no model truncates a passage, \
                         shorten it or split it"
                    )));
                }
            }
            if passage.vector.is_none() && model_config.kind == ModelKind::External {
                return Err(invalid(format!(
                    "passage '{key}' of the online lot holds no vector, and the model '{}' of \
                     the index is external, which has no encoder; provide a vector",
                    model_config.name
                )));
            }
            if passage.vector.is_none() {
                encoded_passage.get_or_insert_with(|| key.clone());
            }
            counts.passages = counts.passages.saturating_add(1);
        }
    }
    for doc_id in deletions {
        if doc_id.is_empty() {
            return Err(invalid("a deletion of the online lot has an empty doc_id"));
        }
        if !seen_deletions.insert(doc_id.as_str()) {
            return Err(invalid(format!(
                "the deletion '{doc_id}' appears twice in the online lot; a doc_id appears at \
                 most once in deletions (ADR-0040)"
            )));
        }
        if seen_documents.contains(doc_id.as_str()) {
            return Err(invalid(format!(
                "the doc_id '{doc_id}' is declared both in the documents and in the deletions \
                 of the online lot; a batch cannot add and remove one document (ADR-0040)"
            )));
        }
        counts.deletions = counts.deletions.saturating_add(1);
    }
    let entries = counts.passages.saturating_add(counts.deletions);
    if entries > MAX_ONLINE_ENTRIES {
        return Err(invalid(format!(
            "the online lot holds {entries} entries, above the {MAX_ONLINE_ENTRIES} entries of \
             one request (docs/05-api.md, \"Lot en ligne\"); passages and deletions count \
             together, split the request"
        )));
    }
    Ok(Survey {
        batch_id: batch_id(identity, None)?,
        digest: None,
        counts,
        encoded_passage,
    })
}

/// Loads the fp32 encoder once, for the online encoding; `attach` reuses it.
fn load_encoder(
    model_config: &ModelConfig,
    document_encoder: Option<&dyn Fn() -> Result<Arc<Model>, CribleError>>,
) -> Result<Arc<Model>, CribleError> {
    let loader = document_encoder.ok_or_else(|| {
        internal(format!(
            "the model '{}' is onnx and the online lot holds a passage without a vector, but the \
             caller passed no fp32 encoder",
            model_config.name
        ))
    })?;
    loader()
}

/// Reads the input file and hands every parsed document to `visit`, with its
/// one-based line number. Returns the hex digest of the bytes it read, which
/// the second pass compares with the survey (TOCTOU).
fn visit_documents(
    documents: &Path,
    mut visit: impl FnMut(OnlineDocument, u64) -> Result<(), CribleError>,
) -> Result<String, CribleError> {
    let file = open_input(documents)?;
    let mut reader = BufReader::new(file);
    let mut hasher = blake3::Hasher::new();
    let mut line = Vec::new();
    let mut number = 0_u64;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| io_error("read the input file", documents, &error))?;
        if read == 0 {
            break;
        }
        hasher.update(&line);
        number += 1;
        visit(parse_document(&line, number)?, number)?;
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Refuses a file whose second pass did not read the surveyed bytes.
fn ensure_unchanged(seen: &str, surveyed: &str, documents: &Path) -> Result<(), CribleError> {
    if seen == surveyed {
        return Ok(());
    }
    Err(invalid(format!(
        "the input file {} changed while it was being ingested; the batch identity covers the \
         surveyed bytes, so write a stable file and retry",
        documents.display()
    )))
}

/// Opens the input file: a missing file is a caller fault, any other I/O fault
/// is the environment's.
///
/// The rule is the one of `vector::load` and of the batch reader: the caller
/// who names a file that does not exist passed a wrong request, while a refused
/// read (permissions, device) is an internal fault.
fn open_input(path: &Path) -> Result<File, CribleError> {
    File::open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => invalid(format!(
            "the input file {} does not exist: {error}",
            path.display()
        )),
        _ => io_error("read the input file", path, &error),
    })
}

/// Parses one line of the input file.
///
/// The message names the line, the column and the category of the fault, never
/// the value that caused it: `serde_json` echoes the offending value of a type
/// error, which would put a document text or a field value in a log.
fn parse_document(raw: &[u8], number: u64) -> Result<OnlineDocument, CribleError> {
    let document: OnlineDocument = serde_json::from_slice(raw).map_err(|error| {
        invalid(format!(
            "documents.jsonl line {number}, column {}: not a valid online document ({:?})",
            error.column(),
            error.classify()
        ))
    })?;
    if document.doc_id.is_empty() {
        return Err(invalid(format!(
            "documents.jsonl line {number}: doc_id is empty"
        )));
    }
    if document.passages.is_empty() {
        return Err(invalid(format!(
            "documents.jsonl line {number}: document '{}' holds no passage",
            document.doc_id
        )));
    }
    Ok(document)
}

/// Rejects a key of `fields` the schema does not declare at `level`.
///
/// A mistyped value is refused when the column is built; an undeclared key is
/// refused here, at the survey, so that a file is refused before anything is
/// written. The message names the field, never its value.
fn check_fields(
    fields: &Map<String, Value>,
    index_config: &IndexConfig,
    level: FieldLevel,
    what: &str,
) -> Result<(), CribleError> {
    for name in fields.keys() {
        match index_config.schema.field(name) {
            Some((_, declared)) if declared == level => {}
            Some((_, declared)) => {
                return Err(invalid(format!(
                    "{what}: field '{name}' is declared as a {} field, not a {} field",
                    declared.as_str(),
                    level.as_str()
                )));
            }
            None => {
                return Err(invalid(format!(
                    "{what}: field '{name}' is not declared by the schema of index '{}'; \
                     declared {} fields: {}",
                    index_config.name,
                    level.as_str(),
                    names_at(&index_config.schema, level)
                )));
            }
        }
    }
    Ok(())
}

/// Names of the declared fields of one level, for an error message.
fn names_at(schema: &Schema, level: FieldLevel) -> String {
    let names: Vec<&str> = schema
        .fields()
        .filter(|(_, declared, _)| *declared == level)
        .map(|(name, _, _)| name)
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

/// Exclusive presence lock of one internal batch (ADR-0056).
///
/// The lock is the neighbour file `<data_dir>/tmp/online-<batch_id>.lock`, held
/// from before the batch directory exists until the guard that owns it is
/// dropped, after `attach`.
struct BatchLock {
    /// Handle holding the lock; dropping it releases the lock.
    _file: File,
    /// Path of the lock file, removed while the lock is still held.
    path: PathBuf,
}

impl BatchLock {
    /// Opens the lock file (creating it) and takes its exclusive lock.
    ///
    /// A lock file is never unlinked here, whatever the outcome: on a
    /// contention the file belongs to the writer that holds it, and unlinking it
    /// would let a third writer lock a new inode and delete the live lot
    /// (ADR-0056). A lock file this call created and left behind is an orphan,
    /// collected by the next [`remove_stale_batches`].
    ///
    /// A held lock is a contention, not a fault: the same file is being ingested
    /// by another writer, and the caller retries (ADR-0056).
    fn acquire(data_dir: &Path, batch_id: &str) -> Result<Self, CribleError> {
        let root = data_dir.join(TEMPORARY_DIRECTORY);
        fs::create_dir_all(&root)
            .map_err(|error| io_error("create the temporary directory", &root, &error))?;
        let path = root.join(format!("{batch_id}{LOCK_SUFFIX}"));
        match lock_exclusive(&path, "presence lock of the online batch")? {
            LockAttempt::Locked(file) => Ok(Self { _file: file, path }),
            LockAttempt::Busy => Err(CribleError::new(
                ErrorCode::Overloaded,
                format!(
                    "the online batch '{batch_id}' is being ingested by another writer (lock \
                     {}); retry once it has finished",
                    path.display()
                ),
            )),
        }
    }
}

/// Guarded internal batch: its directory and its presence lock, removed when
/// the guard leaves the scope, on success as on failure.
struct TemporaryBatch {
    /// `<data_dir>/tmp/online-<hash>`.
    directory: PathBuf,
    /// Presence lock, held for the whole life of the batch.
    lock: BatchLock,
}

impl TemporaryBatch {
    /// Takes the presence lock, then creates the directory, replacing a
    /// leftover of the same input file.
    ///
    /// The lock comes first: a second ingestion of the same bytes must fail
    /// before it creates anything (ADR-0056).
    fn create(data_dir: &Path, batch_id: &str) -> Result<Self, CribleError> {
        let lock = BatchLock::acquire(data_dir, batch_id)?;
        let batch = Self {
            directory: data_dir.join(TEMPORARY_DIRECTORY).join(batch_id),
            lock,
        };
        if batch.directory.exists() {
            // Same input bytes, so a leftover is a batch a crash interrupted:
            // it is rebuilt from scratch rather than appended to. No writer can
            // hold it, since its lock is ours.
            fs::remove_dir_all(&batch.directory).map_err(|error| {
                io_error("remove a stale temporary batch", &batch.directory, &error)
            })?;
        }
        fs::create_dir_all(&batch.directory)
            .map_err(|error| io_error("create the temporary batch", &batch.directory, &error))?;
        Ok(batch)
    }

    /// Directory of the batch, as `attach` wants it.
    fn path(&self) -> &Path {
        &self.directory
    }
}

impl Drop for TemporaryBatch {
    fn drop(&mut self) {
        // A failure here has no better report than the error the caller is
        // already returning, and the next write opening collects the leftover.
        // The directory goes first, then the lock file, which stays held while
        // it is removed (ADR-0056). Only the holder of the lock unlinks it, so
        // the path still names this file here; releasing the handle comes last,
        // with the end of this `drop`.
        //
        // When the directory survives, the lock file is kept on purpose: the
        // pair stays a residue that the next write opening can lock and remove.
        // Deleting the lock file alone would leave a directory no cleanup can
        // prove dead.
        match fs::remove_dir_all(&self.directory) {
            Ok(()) => {
                let _ = fs::remove_file(&self.lock.path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let _ = fs::remove_file(&self.lock.path);
            }
            Err(_) => {}
        }
    }
}

/// One pending document row.
struct PendingDocument {
    doc_id: String,
    doc_hash: String,
    fields: Map<String, Value>,
}

/// One pending passage row.
struct PendingPassage {
    doc_id: String,
    ord: u32,
    text: String,
    fields: Map<String, Value>,
    /// Stored bytes of the vector; `None` until the passage, which came without
    /// a vector, is encoded with the others of its record batch (ADR-0163,
    /// decision 2).
    vector: Option<Vec<u8>>,
}

/// Writer of the internal batch: streams the rows into the two Parquet files.
struct InternalBatch<'a> {
    directory: PathBuf,
    schema: &'a Schema,
    model_config: &'a ModelConfig,
    /// fp32 encoder of the passages that come without a vector; `None` when
    /// every passage of the lot brings its own.
    encoder: Option<&'a Model>,
    precision: ReferencePrecision,
    documents_schema: SchemaRef,
    passages_schema: SchemaRef,
    deletions_schema: SchemaRef,
    documents: ArrowWriter<File>,
    passages: ArrowWriter<File>,
    pending_documents: Vec<PendingDocument>,
    pending_passages: Vec<PendingPassage>,
    pending_deletions: Vec<String>,
    counts: Counts,
}

impl<'a> InternalBatch<'a> {
    /// Creates the two Parquet files and their Arrow schemas.
    fn new(
        directory: &Path,
        index_config: &'a IndexConfig,
        model_config: &'a ModelConfig,
        encoder: Option<&'a Model>,
    ) -> Result<Self, CribleError> {
        let schema = &index_config.schema;
        let precision = index_config.reference_precision;
        let width = i32::try_from(vector_width(model_config.dims, precision)).map_err(|_| {
            internal(format!(
                "a vector of {} dimensions is too wide for the batch format",
                model_config.dims
            ))
        })?;
        let documents_schema = Arc::new(ArrowSchema::new(document_fields(schema)));
        let mut fields = vec![
            Field::new("doc_id", DataType::Utf8, false),
            Field::new("ord", DataType::UInt32, false),
            Field::new("text", DataType::Utf8, false),
        ];
        for (name, level, spec) in schema.fields() {
            if level == FieldLevel::Passage {
                fields.push(Field::new(name, parquet_type(spec.field_type), true));
            }
        }
        fields.push(Field::new(
            "vector",
            DataType::FixedSizeBinary(width),
            false,
        ));
        let passages_schema = Arc::new(ArrowSchema::new(fields));
        let deletions_schema = Arc::new(ArrowSchema::new(vec![Field::new(
            "doc_id",
            DataType::Utf8,
            false,
        )]));
        let properties = WriterProperties::builder()
            // Fixed so that the Parquet bytes of an online batch do not carry
            // the version of the `parquet` crate: the checksums of the manifest
            // then depend only on the rows and on the encoding itself.
            .set_created_by(format!("{PRODUCER_NAME}/{ONLINE_FORMAT_VERSION}"))
            .build();
        let documents_path = directory.join("documents.parquet");
        let passages_path = directory.join("passages.parquet");
        let documents_file = File::create(&documents_path)
            .map_err(|error| io_error("create a Parquet file", &documents_path, &error))?;
        let passages_file = File::create(&passages_path)
            .map_err(|error| io_error("create a Parquet file", &passages_path, &error))?;
        let documents = ArrowWriter::try_new(
            documents_file,
            documents_schema.clone(),
            Some(properties.clone()),
        )
        .map_err(|error| parquet_error("open a Parquet file", &documents_path, &error))?;
        let passages =
            ArrowWriter::try_new(passages_file, passages_schema.clone(), Some(properties))
                .map_err(|error| parquet_error("open a Parquet file", &passages_path, &error))?;
        Ok(Self {
            directory: directory.to_path_buf(),
            schema,
            model_config,
            encoder,
            precision,
            documents_schema,
            passages_schema,
            deletions_schema,
            documents,
            passages,
            pending_documents: Vec::new(),
            pending_passages: Vec::new(),
            pending_deletions: Vec::new(),
            counts: Counts {
                documents: 0,
                passages: 0,
                deletions: 0,
            },
        })
    }

    /// Sets the deletions of the lot: their rows go to a `deletions.parquet`,
    /// written at [`InternalBatch::finish`] (ADR-0107, decision 1).
    fn set_deletions(&mut self, deletions: &[String]) -> Result<(), CribleError> {
        self.pending_deletions = deletions.to_vec();
        self.counts.deletions = u64::try_from(deletions.len())
            .map_err(|_| internal("the online lot holds more deletions than a u64 can count"))?;
        Ok(())
    }

    /// Buffers one document and its passages.
    ///
    /// A provided vector is decoded here; a passage without one is encoded when
    /// its record batch is written, with the other passages of that batch
    /// (ADR-0163, decision 2).
    fn push(&mut self, document: &OnlineDocument) -> Result<(), CribleError> {
        let hash = document_hash(document)?;
        for (ord, passage) in document.passages.iter().enumerate() {
            let ord = u32::try_from(ord).map_err(|_| too_many_passages(&document.doc_id))?;
            let key = format!("{}#{ord}", document.doc_id);
            let vector = self.provided_vector(passage, &key)?;
            self.pending_passages.push(PendingPassage {
                doc_id: document.doc_id.clone(),
                ord,
                text: passage.text.clone(),
                fields: passage.fields.clone(),
                vector,
            });
            if self.pending_passages.len() >= ROWS_PER_RECORD_BATCH {
                self.flush_passages()?;
            }
        }
        self.pending_documents.push(PendingDocument {
            doc_id: document.doc_id.clone(),
            doc_hash: hash,
            fields: document.fields.clone(),
        });
        if self.pending_documents.len() >= ROWS_PER_RECORD_BATCH {
            self.flush_documents()?;
        }
        Ok(())
    }

    /// Returns the stored bytes of the vector a passage provides, or `None`
    /// for a passage that the encoder will encode.
    ///
    /// A provided vector is decoded from base64, checked for width and
    /// converted to the reference precision of the index. A passage without a
    /// vector needs an encoder, which an `external` model does not have. In both
    /// cases the stored width and the `vector_dtype` of the manifest are those of
    /// the index, so control 3 of `docs/04` accepts the internal batch, even
    /// when the index stores fp16 and the encoder works in fp32.
    fn provided_vector(
        &self,
        passage: &OnlinePassage,
        key: &str,
    ) -> Result<Option<Vec<u8>>, CribleError> {
        let dims = self.model_config.dims;
        let Some(encoded) = &passage.vector else {
            if self.encoder.is_none() {
                return Err(invalid(format!(
                    "passage '{key}' of the online lot holds no vector, and the model '{}' of \
                     the index is external, which has no encoder; provide a vector",
                    self.model_config.name
                )));
            }
            return Ok(None);
        };
        let bytes = decode_base64(encoded)
            .map_err(|fault| invalid(format!("the vector of passage '{key}' {fault}")))?;
        let expected = usize::try_from(dims)
            .unwrap_or(usize::MAX)
            .saturating_mul(4);
        if bytes.len() != expected {
            return Err(invalid(format!(
                "the vector of passage '{key}' is {} bytes, but {dims} fp32 dimensions need \
                 {expected}",
                bytes.len()
            )));
        }
        let vector = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|component| {
                let mut word = [0_u8; 4];
                word.copy_from_slice(component);
                f32::from_le_bytes(word)
            })
            .collect::<Vec<f32>>();
        Ok(Some(store_vector(&vector, self.precision)))
    }

    /// Encodes, in batches, the passages of `rows` that hold no vector yet.
    fn encode_pending(&self, rows: &mut [PendingPassage]) -> Result<(), CribleError> {
        let pending: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.vector.is_none())
            .map(|(position, _)| position)
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let encoder = self.encoder.ok_or_else(|| {
            internal("an online passage waits for its encoding, but the lot holds no encoder")
        })?;
        let texts: Vec<&str> = pending
            .iter()
            .map(|&position| rows[position].text.as_str())
            .collect();
        let vectors = encoder.encode_documents(&texts)?;
        if vectors.len() != pending.len() {
            return Err(internal(format!(
                "the encoder returned {} vectors for {} passages",
                vectors.len(),
                pending.len()
            )));
        }
        let dims = usize::try_from(self.model_config.dims).unwrap_or(usize::MAX);
        for (position, vector) in pending.into_iter().zip(vectors) {
            let row = &mut rows[position];
            if vector.len() != dims {
                return Err(internal(format!(
                    "the encoder returned {} dimensions for passage '{}#{}', but the index \
                     declares {dims}",
                    vector.len(),
                    row.doc_id,
                    row.ord
                )));
            }
            row.vector = Some(store_vector(&vector, self.precision));
        }
        Ok(())
    }

    /// Writes the pending document rows.
    fn flush_documents(&mut self) -> Result<(), CribleError> {
        if self.pending_documents.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.pending_documents);
        let ids = rows
            .iter()
            .map(|row| row.doc_id.as_str())
            .collect::<Vec<_>>();
        let hashes = rows
            .iter()
            .map(|row| row.doc_hash.as_str())
            .collect::<Vec<_>>();
        let keys = ids.clone();
        let values = rows.iter().map(|row| &row.fields).collect::<Vec<_>>();
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(ids)),
            Arc::new(StringArray::from(hashes)),
        ];
        columns.extend(field_columns(
            self.schema,
            FieldLevel::Document,
            &keys,
            &values,
        )?);
        let batch =
            RecordBatch::try_new(self.documents_schema.clone(), columns).map_err(|error| {
                internal(format!("cannot build the documents record batch: {error}"))
            })?;
        self.documents
            .write(&batch)
            .map_err(|error| internal(format!("cannot write documents.parquet: {error}")))?;
        self.counts.documents = self
            .counts
            .documents
            .saturating_add(u64::try_from(rows.len()).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Writes the pending passage rows.
    fn flush_passages(&mut self) -> Result<(), CribleError> {
        if self.pending_passages.is_empty() {
            return Ok(());
        }
        let mut rows = std::mem::take(&mut self.pending_passages);
        self.encode_pending(&mut rows)?;
        let ids = rows
            .iter()
            .map(|row| row.doc_id.as_str())
            .collect::<Vec<_>>();
        let ords = rows.iter().map(|row| row.ord).collect::<Vec<_>>();
        let texts = rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>();
        let keys = rows
            .iter()
            .map(|row| format!("{}#{}", row.doc_id, row.ord))
            .collect::<Vec<_>>();
        let key_refs = keys.iter().map(String::as_str).collect::<Vec<_>>();
        let values = rows.iter().map(|row| &row.fields).collect::<Vec<_>>();
        let vectors = rows
            .iter()
            .map(|row| row.vector.as_deref())
            .collect::<Vec<_>>();
        if vectors.iter().any(Option::is_none) {
            return Err(internal(
                "an online passage reached its record batch without a vector",
            ));
        }
        let width = i32::try_from(vector_width(self.model_config.dims, self.precision))
            .map_err(|_| internal("the width of a stored vector does not fit in i32"))?;
        let vector =
            FixedSizeBinaryArray::try_from_sparse_iter_with_size(vectors.into_iter(), width)
                .map_err(|error| internal(format!("cannot build the vector column: {error}")))?;
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(ids)),
            Arc::new(UInt32Array::from(ords)),
            Arc::new(StringArray::from(texts)),
        ];
        columns.extend(field_columns(
            self.schema,
            FieldLevel::Passage,
            &key_refs,
            &values,
        )?);
        columns.push(Arc::new(vector));
        let batch =
            RecordBatch::try_new(self.passages_schema.clone(), columns).map_err(|error| {
                internal(format!("cannot build the passages record batch: {error}"))
            })?;
        self.passages
            .write(&batch)
            .map_err(|error| internal(format!("cannot write passages.parquet: {error}")))?;
        self.counts.passages = self
            .counts
            .passages
            .saturating_add(u64::try_from(rows.len()).unwrap_or(u64::MAX));
        Ok(())
    }

    /// Writes the deletions file, when the lot carries deletions.
    ///
    /// The format requires the file if and only if `counts.deletions > 0`
    /// (`docs/format-lot-v1.md`), so a lot without deletion has no
    /// `deletions.parquet` and no entry for it in the manifest checksums.
    fn write_deletions(&self) -> Result<(), CribleError> {
        if self.pending_deletions.is_empty() {
            return Ok(());
        }
        let path = self.directory.join("deletions.parquet");
        let file = File::create(&path)
            .map_err(|error| io_error("create a Parquet file", &path, &error))?;
        let mut writer = ArrowWriter::try_new(file, self.deletions_schema.clone(), None)
            .map_err(|error| parquet_error("open a Parquet file", &path, &error))?;
        let ids = self
            .pending_deletions
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let batch = RecordBatch::try_new(
            self.deletions_schema.clone(),
            vec![Arc::new(StringArray::from(ids))],
        )
        .map_err(|error| internal(format!("cannot build the deletions record batch: {error}")))?;
        writer
            .write(&batch)
            .map_err(|error| internal(format!("cannot write deletions.parquet: {error}")))?;
        writer
            .close()
            .map(|_| ())
            .map_err(|error| internal(format!("cannot close deletions.parquet: {error}")))
    }

    /// Writes the remaining rows, closes the files and returns their checksums.
    fn finish(mut self) -> Result<(Counts, BTreeMap<String, String>), CribleError> {
        self.flush_documents()?;
        self.flush_passages()?;
        self.write_deletions()?;
        let counts = self.counts;
        self.documents
            .close()
            .map_err(|error| internal(format!("cannot close documents.parquet: {error}")))?;
        self.passages
            .close()
            .map_err(|error| internal(format!("cannot close passages.parquet: {error}")))?;
        let mut files = BTreeMap::new();
        for name in ["documents.parquet", "passages.parquet"] {
            let path = self.directory.join(name);
            files.insert(name.to_owned(), format!("blake3:{}", hash_file(&path)?));
        }
        if counts.deletions > 0 {
            let path = self.directory.join("deletions.parquet");
            files.insert(
                "deletions.parquet".to_owned(),
                format!("blake3:{}", hash_file(&path)?),
            );
        }
        Ok((counts, files))
    }
}

/// Arrow fields of the `documents` file: the reserved columns, then the document
/// fields of the schema in its own order.
pub(crate) fn document_fields(schema: &Schema) -> Vec<Field> {
    let mut fields = vec![
        Field::new("doc_id", DataType::Utf8, false),
        Field::new("doc_hash", DataType::Utf8, false),
    ];
    for (name, level, spec) in schema.fields() {
        if level == FieldLevel::Document {
            fields.push(Field::new(name, parquet_type(spec.field_type), true));
        }
    }
    fields
}

/// Builds one Arrow column per declared field of `level`.
///
/// `keys` names the row for an error message (`doc_id` or `doc_id#ord`); a null
/// value stays null, a value of another JSON type than the declared one is
/// refused with [`ErrorCode::InvalidRequest`]. The message never carries the
/// value.
pub(crate) fn field_columns(
    schema: &Schema,
    level: FieldLevel,
    keys: &[&str],
    rows: &[&Map<String, Value>],
) -> Result<Vec<ArrayRef>, CribleError> {
    let mut columns = Vec::new();
    for (name, declared, spec) in schema.fields() {
        if declared != level {
            continue;
        }
        columns.push(field_column(name, spec.field_type, keys, rows)?);
    }
    Ok(columns)
}

/// Builds one Arrow column of a declared type.
fn field_column(
    name: &str,
    field_type: FieldType,
    keys: &[&str],
    rows: &[&Map<String, Value>],
) -> Result<ArrayRef, CribleError> {
    match field_type {
        FieldType::Keyword => {
            let mut values: Vec<Option<&str>> = Vec::with_capacity(rows.len());
            for (key, row) in keys.iter().zip(rows) {
                values.push(match row.get(name) {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(text.as_str()),
                    Some(_) => return Err(type_error(key, name, "a string")),
                });
            }
            Ok(Arc::new(StringArray::from(values)))
        }
        FieldType::Integer => {
            let mut values: Vec<Option<i64>> = Vec::with_capacity(rows.len());
            for (key, row) in keys.iter().zip(rows) {
                values.push(match row.get(name) {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(number)) => {
                        Some(number.as_i64().ok_or_else(|| {
                            type_error(key, name, "an integer that fits in 64 bits")
                        })?)
                    }
                    Some(_) => return Err(type_error(key, name, "an integer")),
                });
            }
            Ok(Arc::new(Int64Array::from(values)))
        }
        FieldType::Float => {
            let mut values: Vec<Option<f64>> = Vec::with_capacity(rows.len());
            for (key, row) in keys.iter().zip(rows) {
                values.push(match row.get(name) {
                    None | Some(Value::Null) => None,
                    Some(Value::Number(number)) => Some(
                        number
                            .as_f64()
                            .ok_or_else(|| type_error(key, name, "a number"))?,
                    ),
                    Some(_) => return Err(type_error(key, name, "a number")),
                });
            }
            Ok(Arc::new(Float64Array::from(values)))
        }
        FieldType::Date => {
            let mut values: Vec<Option<i32>> = Vec::with_capacity(rows.len());
            for (key, row) in keys.iter().zip(rows) {
                values.push(match row.get(name) {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(
                        date_days(text)
                            .ok_or_else(|| type_error(key, name, "a date written YYYY-MM-DD"))?,
                    ),
                    Some(_) => {
                        return Err(type_error(key, name, "a date written YYYY-MM-DD"));
                    }
                });
            }
            Ok(Arc::new(Date32Array::from(values)))
        }
        FieldType::Bool => {
            let mut values: Vec<Option<bool>> = Vec::with_capacity(rows.len());
            for (key, row) in keys.iter().zip(rows) {
                values.push(match row.get(name) {
                    None | Some(Value::Null) => None,
                    Some(Value::Bool(value)) => Some(*value),
                    Some(_) => return Err(type_error(key, name, "a boolean")),
                });
            }
            Ok(Arc::new(BooleanArray::from(values)))
        }
    }
}

/// Error of a field whose JSON value has not the declared type.
fn type_error(key: &str, name: &str, expected: &str) -> CribleError {
    invalid(format!(
        "the field '{name}' of '{key}' must be {expected}, matching the schema of the index"
    ))
}

/// Converts one encoded vector to the reference precision of the index, in
/// little-endian bytes.
pub(crate) fn store_vector(vector: &[f32], precision: ReferencePrecision) -> Vec<u8> {
    match precision {
        ReferencePrecision::Fp16 => vector
            .iter()
            .flat_map(|component| f16::from_f32(*component).to_le_bytes())
            .collect(),
        ReferencePrecision::Fp32 => vector
            .iter()
            .flat_map(|component| component.to_le_bytes())
            .collect(),
    }
}

/// Decodes the standard base64 alphabet of `docs/05-api.md`.
///
/// The crate list of `docs/07-stack-et-deploiement.md` holds no base64 decoder
/// and adding one for twenty lines would need an ADR, so the canonical form is
/// implemented here: groups of four, `=` only at the end of the last group, at
/// most two of them, and the bits a padding character covers must be zero. A
/// non-zero remainder is refused, so `Zh==` is not another spelling of `Zg==`.
/// The returned message never quotes the text.
///
/// The route of `POST /v1/indexes/{index}/search` decodes the `vector` of a
/// request with this function, so the online batch and the search accept
/// exactly the same spelling (ADR-0109, `docs/05-api.md`).
pub fn decode_base64(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(format!(
            "is not valid base64: {} characters, not a multiple of 4",
            bytes.len()
        ));
    }
    let groups = bytes.len() / 4;
    let mut decoded = Vec::with_capacity(groups * 3);
    for (index, group) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let padding = group.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 {
            return Err("is not valid base64: more than two padding characters".to_owned());
        }
        if padding > 0 && index + 1 != groups {
            return Err("is not valid base64: padding before the last group".to_owned());
        }
        let first = sextet(group[0])?;
        let second = sextet(group[1])?;
        let third = if padding >= 2 { 0 } else { sextet(group[2])? };
        let fourth = if padding >= 1 { 0 } else { sextet(group[3])? };
        // Canonical form: the bits under the padding are zero, as in RFC 4648,
        // section 3.5. `Zh==` would otherwise decode `f` like `Zg==`.
        if (padding == 2 && second & 0x0f != 0) || (padding == 1 && third & 0x03 != 0) {
            return Err("is not valid base64: non-zero bits under the padding".to_owned());
        }
        decoded.push((first << 2) | (second >> 4));
        if padding < 2 {
            decoded.push((second << 4) | (third >> 2));
        }
        if padding < 1 {
            decoded.push((third << 6) | fourth);
        }
    }
    Ok(decoded)
}

/// Encodes bytes in the standard base64 alphabet of `docs/05-api.md`.
///
/// The inverse of [`decode_base64`], written by hand for the same reason: the
/// crate list of `docs/07-stack-et-deploiement.md` holds no base64 encoder.
/// `crible eval` encodes the `vector` of a query of its game with it, so the
/// server decodes exactly the bytes this process wrote (ADR-0131, decision 8).
#[must_use]
pub fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let first = group[0];
        let second = group.get(1).copied().unwrap_or(0);
        let third = group.get(2).copied().unwrap_or(0);
        encoded.push(char::from(ALPHABET[usize::from(first >> 2)]));
        encoded.push(char::from(
            ALPHABET[usize::from((first & 0x03) << 4 | second >> 4)],
        ));
        if group.len() > 1 {
            encoded.push(char::from(
                ALPHABET[usize::from((second & 0x0f) << 2 | third >> 6)],
            ));
        } else {
            encoded.push('=');
        }
        if group.len() > 2 {
            encoded.push(char::from(ALPHABET[usize::from(third & 0x3f)]));
        } else {
            encoded.push('=');
        }
    }
    encoded
}

/// Value of one base64 character, or the fault that names its position.
fn sextet(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err("is not valid base64: an unexpected character".to_owned()),
    }
}

/// Writes the deterministic `manifest.json` of the internal batch (ADR-0055).
fn write_manifest(
    directory: &Path,
    batch_id: &str,
    index_config: &IndexConfig,
    model_config: &ModelConfig,
    counts: Counts,
    files: BTreeMap<String, String>,
) -> Result<(), CribleError> {
    let manifest = BatchManifest {
        format: BATCH_FORMAT.to_owned(),
        format_version: BATCH_FORMAT_VERSION,
        batch_id: batch_id.to_owned(),
        index: index_config.name.clone(),
        mode: BatchMode::Upsert,
        created_at: CREATED_AT.to_owned(),
        producer: Producer {
            name: PRODUCER_NAME.to_owned(),
            version: ONLINE_FORMAT_VERSION.to_owned(),
            host: PRODUCER_HOST.to_owned(),
        },
        model: BatchModel {
            hf_id: model_config.hf_id.clone(),
            revision: model_config.revision.clone(),
            dims: model_config.dims,
            pooling: model_config.pooling.clone(),
            normalize: model_config.normalize,
            prompt_document: model_config
                .prompts
                .as_ref()
                .map(|prompts| prompts.document.clone()),
            vector_dtype: VectorDtype::from_reference_precision(index_config.reference_precision),
            runtime: BTreeMap::new(),
        },
        chunker: Chunker {
            name: NO_TRANSFORM.to_owned(),
            version: NO_TRANSFORM_VERSION.to_owned(),
            params: Map::new(),
        },
        template: Template {
            name: NO_TRANSFORM.to_owned(),
            version: NO_TRANSFORM_VERSION.to_owned(),
        },
        counts,
        files,
    };
    let raw = serde_json::to_string(&manifest)
        .map_err(|error| internal(format!("cannot serialize the internal manifest: {error}")))?;
    let path = directory.join("manifest.json");
    fs::write(&path, raw).map_err(|error| io_error("write the internal manifest", &path, &error))
}

/// Hashes a file with blake3, streaming it.
pub(crate) fn hash_file(path: &Path) -> Result<String, CribleError> {
    let mut file = File::open(path).map_err(|error| io_error("read a batch file", path, &error))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| io_error("read a batch file", path, &error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Error of a document with more passages than the batch format can number.
fn too_many_passages(doc_id: &str) -> CribleError {
    internal(format!(
        "document '{doc_id}' holds more passages than the batch format can number"
    ))
}

/// Error raised when the request itself is malformed.
fn invalid(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::InvalidRequest, message)
}

/// Error raised when the process cannot carry out the request.
fn internal(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::Internal, message)
}

/// Wraps an I/O fault with the path it concerns.
fn io_error(action: &str, path: &Path, error: &std::io::Error) -> CribleError {
    internal(format!("cannot {action} {}: {error}", path.display()))
}

/// Wraps a Parquet fault with the path it concerns.
fn parquet_error(action: &str, path: &Path, error: &parquet::errors::ParquetError) -> CribleError {
    internal(format!("cannot {action} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    // Test helpers may panic; `allow-panic-in-tests` covers `#[test]` functions.
    #![allow(clippy::panic)]

    use super::*;
    use crate::file_lock::names_same_file;
    use std::fs::TryLockError;

    #[test]
    fn base64_decodes_the_standard_alphabet() {
        assert_eq!(decode_base64("").unwrap_or_default(), Vec::<u8>::new());
        assert_eq!(decode_base64("Zg==").unwrap_or_default(), b"f".to_vec());
        assert_eq!(decode_base64("Zm8=").unwrap_or_default(), b"fo".to_vec());
        assert_eq!(decode_base64("Zm9v").unwrap_or_default(), b"foo".to_vec());
        assert_eq!(
            decode_base64("AAECAwQ=").unwrap_or_default(),
            vec![0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn base64_refuses_the_malformed_forms() {
        for text in [
            "Zg=",      // not a multiple of 4
            "Z===",     // more than two padding characters
            "Zg==Zg==", // padding before the last group
            "Z!==",     // an unexpected character
            "Zg=a",     // an unexpected character after padding
            "=AAA",     // padding at the head of a group
            "Zh==",     // non-zero bits under the padding: non-canonical `f`
            "Zm9=",     // non-zero bits under the padding: non-canonical `fo`
        ] {
            assert!(
                decode_base64(text).is_err(),
                "'{text}' must be refused as base64"
            );
        }
    }

    #[test]
    fn base64_encodes_the_standard_alphabet() {
        // The canonical vectors of RFC 4648, section 10, then every length and
        // every byte value: `decode_base64` reads back exactly what
        // `encode_base64` wrote, padding and canonical bits included.
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(encode_base64(&[0, 1, 2, 3, 4]), "AAECAwQ=");
        for length in 0..=32_usize {
            let bytes: Vec<u8> = (0..length)
                .map(|index| u8::try_from(index * 37 % 256).unwrap_or_default())
                .collect();
            let encoded = encode_base64(&bytes);
            assert_eq!(encoded.len() % 4, 0, "'{encoded}' is a multiple of four");
            assert_eq!(
                decode_base64(&encoded),
                Ok(bytes),
                "'{encoded}' must read back what it encoded"
            );
        }
    }

    #[test]
    fn a_file_that_changed_between_the_two_passes_is_refused() {
        let documents = Path::new("documents.jsonl");
        assert!(
            ensure_unchanged("aa", "aa", documents).is_ok(),
            "the same digest is accepted"
        );
        let error = ensure_unchanged("aa", "bb", documents)
            .expect_err("a different digest must be refused");
        assert_eq!(error.code(), ErrorCode::InvalidRequest);
        assert!(
            error.to_string().contains("changed"),
            "the message names the cause: {error}"
        );
    }

    #[test]
    fn the_presence_lock_is_only_valid_on_the_file_the_path_names() {
        let temp = tempfile::tempdir().expect("a temporary directory is creatable");
        let path = temp.path().join("online-test.lock");
        fs::write(&path, "").expect("the lock file must be creatable");
        let held = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .expect("the lock file must open");
        held.try_lock().expect("the test takes the lock");
        assert!(
            names_same_file(&held, &path),
            "an open handle names its own path"
        );

        fs::remove_file(&path).expect("the lock file must be removable");
        fs::write(&path, "").expect("a new lock file must be creatable");
        assert!(
            !names_same_file(&held, &path),
            "a path recreated under an open handle is another file, so its lock proves nothing"
        );
    }

    #[test]
    fn a_contended_presence_lock_is_never_removed_by_the_loser() {
        for _ in 0..16 {
            let temp = tempfile::tempdir().expect("a temporary directory is creatable");
            let data = temp.path().to_path_buf();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let starts: Vec<_> = (0..2)
                .map(|_| {
                    let data = data.clone();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        BatchLock::acquire(&data, "online-test")
                    })
                })
                .collect();
            let outcomes: Vec<Result<BatchLock, CribleError>> = starts
                .into_iter()
                .map(|start| start.join().expect("the thread must finish"))
                .collect();
            assert_eq!(
                outcomes.iter().filter(|outcome| outcome.is_ok()).count(),
                1,
                "exactly one writer takes the lock of the same batch"
            );
            let loser = outcomes
                .iter()
                .find_map(|outcome| outcome.as_ref().err())
                .expect("the other writer is refused");
            assert_eq!(loser.code(), ErrorCode::Overloaded);

            let path = data
                .join(TEMPORARY_DIRECTORY)
                .join(format!("online-test{LOCK_SUFFIX}"));
            assert!(
                path.exists(),
                "the loser never unlinks the lock of the writer that took it"
            );
            let probe = File::options()
                .read(true)
                .write(true)
                .open(&path)
                .expect("the lock file must open");
            assert!(
                matches!(probe.try_lock(), Err(TryLockError::WouldBlock)),
                "the winner still holds the lock on the file the path names"
            );
        }
    }

    #[test]
    fn a_missing_input_file_is_a_caller_fault_and_a_read_fault_is_internal() {
        let missing = Path::new("/nonexistent/crible/documents.jsonl");
        let error = open_input(missing).expect_err("a missing file must be refused");
        assert_eq!(error.code(), ErrorCode::InvalidRequest);

        let temp = tempfile::tempdir().expect("a temporary directory is creatable");
        let plain = temp.path().join("plain");
        fs::write(&plain, "not a directory").expect("the file must be writable");
        let error = open_input(&plain.join("documents.jsonl"))
            .expect_err("a path below a regular file must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::Internal,
            "only a missing file is a caller fault"
        );
    }

    #[test]
    fn the_doc_hash_covers_the_passage_fields() {
        let before: OnlineDocument = serde_json::from_str(
            r#"{"doc_id":"D1","passages":[{"text":"article","fields":{"partie":"corps"}}]}"#,
        )
        .expect("the document is valid");
        let after: OnlineDocument = serde_json::from_str(
            r#"{"doc_id":"D1","passages":[{"text":"article","fields":{"partie":"expose"}}]}"#,
        )
        .expect("the document is valid");
        let hash = document_hash(&before).expect("the hash is computed");
        assert!(hash.starts_with("blake3:"), "the form is 'blake3:<hex>'");
        assert_ne!(
            hash,
            document_hash(&after).expect("the hash is computed"),
            "a change of a passage field alone must change the doc_hash"
        );
    }

    #[test]
    fn a_provided_doc_hash_is_kept_verbatim() {
        let document: OnlineDocument = serde_json::from_str(
            r#"{"doc_id":"D1","doc_hash":"blake3:00","passages":[{"text":"article"}]}"#,
        )
        .expect("the document is valid");
        assert_eq!(
            document_hash(&document).expect("the hash is kept"),
            "blake3:00"
        );
    }
}
