// SPDX-License-Identifier: Apache-2.0

//! Reference state of one epoch: `records.sqlite`.
//!
//! The schema is the one of `docs/02-architecture.md` ("Tables SQLite"): `meta`,
//! `batches`, `segments`, `documents` and `passages`, plus the index on
//! `passages(doc_id)` and the one on `passages(dead_since_gen)`. Fields are
//! stored as canonical JSON (ADR-0019), passage texts as zstd frames and vectors
//! live in segments, not here.
//!
//! Every write commits before the call returns, so another connection of the
//! same WAL database observes it. Reads go through [`RecordStore`] or through a
//! [`ReadPool`], so payload reads never wait on the writer (INV-02).
//!
//! Every connection waits up to 1 000 ms on a SQLite lock and reports a
//! remaining contention as `overloaded`, not `internal` (ADR-0038).
//!
//! **The store commits each write on its own.** A change of the visible state
//! must therefore be written inside one transaction opened by the caller, which
//! belongs to the generation protocol: attach a batch, apply the tombstones,
//! move `meta.generation` and `meta.next_iid` in the same transaction, and commit
//! once (`GERER-GENERATIONS`, `ATTACHER-LOT`, ADR-0016). Without that envelope,
//! a loop over [`RecordStore::write_passage`] would expose a partial generation
//! and break INV-03. `RecordStore::begin` opens that envelope, and the typed
//! helpers `insert_segment`, `insert_passage`, `tombstone_passage` and
//! `advance_meta` write inside it, so the SQL of the commit point stays in
//! this module, the only writer of the database.

use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crible_core::error::{CribleError, ErrorCode};
use crible_core::ids::{DocId, Epoch, Generation, Iid, PassageKey};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, params};
use serde_json::{Map, Value};

use crate::segment::SegmentMeta;
use crate::sqlite::{check_format_version, configure_busy_timeout, enable_wal};

/// Version of the `records.sqlite` on-disk format (INV-15).
pub const FORMAT_VERSION: u32 = 1;

/// Compression level used for `passages.text`.
const TEXT_COMPRESSION_LEVEL: i32 = zstd::DEFAULT_COMPRESSION_LEVEL;

/// Statements building the schema of a new epoch database.
///
/// `meta` holds a single row: its `id` is pinned to 1, which lets
/// `INSERT OR IGNORE` create the row exactly once.
const SCHEMA: [&str; 7] = [
    "CREATE TABLE IF NOT EXISTS meta (
         id                       INTEGER PRIMARY KEY CHECK (id = 1),
         generation               INTEGER NOT NULL DEFAULT 0,
         epoch                    INTEGER NOT NULL DEFAULT 0,
         format_version           INTEGER NOT NULL,
         next_iid                 INTEGER NOT NULL DEFAULT 0,
         passage_change_generation INTEGER
     )",
    "CREATE TABLE IF NOT EXISTS batches (
         batch_id        TEXT PRIMARY KEY,
         generation      INTEGER NOT NULL,
         applied_at      TEXT NOT NULL,
         manifest_blake3 TEXT NOT NULL,
         manifest        TEXT NOT NULL,
         report          TEXT NOT NULL
     )",
    "CREATE TABLE IF NOT EXISTS segments (
         segment_id TEXT PRIMARY KEY,
         iid_start  INTEGER NOT NULL,
         count      INTEGER NOT NULL,
         generation INTEGER NOT NULL,
         batch_id   TEXT NOT NULL,
         checksums  TEXT NOT NULL
     )",
    "CREATE TABLE IF NOT EXISTS documents (
         doc_id             TEXT PRIMARY KEY,
         doc_hash           TEXT NOT NULL,
         fields             TEXT NOT NULL,
         updated_generation INTEGER NOT NULL
     )",
    "CREATE TABLE IF NOT EXISTS passages (
         iid                INTEGER PRIMARY KEY,
         doc_id             TEXT NOT NULL,
         ord                INTEGER NOT NULL,
         text               BLOB NOT NULL,
         passage_hash       TEXT NOT NULL,
         fields             TEXT NOT NULL,
         segment_id         TEXT NOT NULL,
         created_generation INTEGER NOT NULL,
         dead_since_gen     INTEGER
     )",
    "CREATE INDEX IF NOT EXISTS passages_doc_id ON passages(doc_id)",
    "CREATE INDEX IF NOT EXISTS passages_dead_since_gen ON passages(dead_since_gen)",
];

/// One row of `documents`.
///
/// `doc_id` stays a `String`: a row mirrors the external identifier exactly as
/// the producer sent it. Validation (`DocId`) happens once, at the ingestion
/// boundary, and every query accepts a `&str`.
#[derive(Debug, Clone, PartialEq)]
pub struct DocumentRecord {
    /// External identifier of the document, the only identifier visible outside
    /// the engine.
    pub doc_id: String,
    /// Hash of the document content, used to detect a real republication.
    pub doc_hash: String,
    /// Document fields, stored as canonical JSON.
    pub fields: Value,
    /// Generation that last wrote the document or its fields.
    pub updated_generation: Generation,
}

/// One row of `batches`, as the idempotence check of an attach reads it.
///
/// Only what a replay needs is kept: the digest that identifies its manifest
/// and the report of the original attach (INV-10, ADR-0041). `applied_at` names
/// the wall clock, which no decision depends on, and the generation of the
/// batch is read from the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredBatch {
    /// `blake3:<hex>` digest of the bytes of its `manifest.json` (ADR-0041).
    pub manifest_blake3: String,
    /// Report of the original attach, as JSON.
    pub report: String,
}

/// One whole row of `batches`, as a compaction copies it into the next epoch.
///
/// A compaction keeps the history of the applied batches, so the idempotence
/// check of a later attach still finds the batches of the previous epochs
/// (INV-10). The row is copied verbatim, `applied_at` included, because the
/// column names a fact that no compaction may rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredBatchRow {
    /// Identifier of the batch, its primary key.
    pub batch_id: String,
    /// Generation that applied it.
    pub generation: Generation,
    /// Wall clock of the original apply, in RFC 3339 UTC.
    pub applied_at: String,
    /// Digest of the bytes of its `manifest.json`.
    pub manifest_blake3: String,
    /// The `manifest.json` of the batch, as it was read.
    pub manifest: String,
    /// Report of the original attach, as JSON.
    pub report: String,
}

/// One row of `passages`.
#[derive(Debug, Clone, PartialEq)]
pub struct PassageRecord {
    /// Internal identifier, never exposed outside the engine (INV-01).
    pub iid: Iid,
    /// External identifier of the document this passage belongs to.
    pub doc_id: String,
    /// Position of the passage in its document, from 0.
    pub ord: u32,
    /// Exact encoder input, also indexed in BM25. Stored as a zstd frame.
    pub text: String,
    /// Hash of the passage content.
    pub passage_hash: String,
    /// Passage fields, stored as canonical JSON.
    pub fields: Value,
    /// Segment holding the reference vectors of this passage.
    pub segment_id: String,
    /// Generation that created the passage.
    pub created_generation: Generation,
    /// Generation that marked the passage dead, or `None` while it is alive.
    pub dead_since_gen: Option<Generation>,
}

/// Values of the single `meta` row, the authority on the visible generation.
///
/// `next_iid` is the first internal identifier the next attach may hand out:
/// an iid is never reused within an epoch (`docs/02-architecture.md`,
/// "Identifiants").
///
/// `passage_change_generation` is the last generation that created or killed a
/// passage in the epoch, `0` when the epoch never carried one (`ADR-0088`). The
/// lexical index of the epoch is up to date for `G` when
/// `passage_change_generation ≤ Gt ≤ G`, where `Gt` is the payload of its last
/// tantivy commit, so a generation that changes no passage text — a metadata
/// patch — leaves it untouched. `None` means the column is absent from the
/// database, or holds `NULL`: an epoch written before P5 was opened for writing,
/// whose state the lexical branch cannot certify (`ADR-0088`, decision 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Meta {
    /// Generation last committed by [`RecordStore::begin`] callers.
    pub generation: Generation,
    /// Epoch the database belongs to, mirrored in `CURRENT_EPOCH`.
    pub epoch: Epoch,
    /// First internal identifier still free in this epoch.
    pub next_iid: u32,
    /// Last generation that created or killed a passage, or `None` when the
    /// marker is not certified.
    pub passage_change_generation: Option<Generation>,
}

/// Owner of the reference database of an epoch, and the only writer of it.
#[derive(Debug)]
pub struct RecordStore {
    connection: Connection,
    format_version: u32,
}

impl RecordStore {
    /// Creates the database at `path` if needed, writes the schema, enables WAL
    /// and records [`FORMAT_VERSION`].
    ///
    /// An existing database is accepted only when its format version is the one
    /// of this build; an unknown version, or a file that is not a records
    /// database, is refused before anything is written to it.
    pub fn create(path: &Path) -> Result<Self, CribleError> {
        let connection = if is_new_database(path) {
            open_or_create(path)?
        } else {
            let connection = open_writable(path)?;
            // Refuse before the DDL: a foreign database must not be extended
            // with our tables on the way out.
            check_format_version(&connection, FORMAT_VERSION, "records")?;
            connection
        };
        enable_wal(&connection, "records")?;
        for statement in SCHEMA {
            connection
                .execute(statement, [])
                .map_err(|error| database_error("create the records schema", &error))?;
        }
        connection
            .execute(
                "INSERT OR IGNORE INTO meta
                     (id, generation, epoch, format_version, next_iid, passage_change_generation)
                 VALUES (1, 0, 0, ?1, 0, 0)",
                params![i64::from(FORMAT_VERSION)],
            )
            .map_err(|error| database_error("record the format version", &error))?;
        let format_version = check_format_version(&connection, FORMAT_VERSION, "records")?;
        Ok(Self {
            connection,
            format_version,
        })
    }

    /// Opens an existing database, refusing a format version this build does not
    /// know (INV-15), and reasserts WAL mode so readers never block the writer
    /// (INV-02).
    ///
    /// A `SQLITE_BUSY` waits on the lock for the busy timeout of ADR-0038
    /// (1 000 ms) and is then reported as `overloaded`, not `internal`: the
    /// contention is transient and the caller may retry.
    pub fn open(path: &Path) -> Result<Self, CribleError> {
        let connection = open_writable(path)?;
        let format_version = check_format_version(&connection, FORMAT_VERSION, "records")?;
        enable_wal(&connection, "records")?;
        Ok(Self {
            connection,
            format_version,
        })
    }

    /// Format version stored in `meta.format_version`.
    #[must_use]
    pub fn format_version(&self) -> u32 {
        self.format_version
    }

    /// Inserts or replaces one document, and commits before returning.
    pub fn write_document(&mut self, record: &DocumentRecord) -> Result<(), CribleError> {
        upsert_document(&self.connection, record)
    }

    /// Reads one document, or `None` when the `doc_id` is unknown.
    pub fn read_document(&self, doc_id: &str) -> Result<Option<DocumentRecord>, CribleError> {
        document_by_id(&self.connection, doc_id)
    }

    /// Inserts or replaces one passage, and commits before returning.
    pub fn write_passage(&mut self, record: &PassageRecord) -> Result<(), CribleError> {
        // One passage is its own batch, so the compressor is built for it and
        // dropped at once; batched writes share one across the whole batch.
        let mut compressor = TextCompressor::new()?;
        let text = compressor.encode(&record.text)?;
        let fields = canonical_json(&record.fields)?;
        let dead_since_gen = record
            .dead_since_gen
            .map(|generation| to_sql_u64(generation.get(), "dead_since_gen"))
            .transpose()?;
        self.connection
            .execute(
                "INSERT INTO passages (iid, doc_id, ord, text, passage_hash, fields,
                                       segment_id, created_generation, dead_since_gen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(iid) DO UPDATE SET
                     doc_id = excluded.doc_id,
                     ord = excluded.ord,
                     text = excluded.text,
                     passage_hash = excluded.passage_hash,
                     fields = excluded.fields,
                     segment_id = excluded.segment_id,
                     created_generation = excluded.created_generation,
                     dead_since_gen = excluded.dead_since_gen",
                params![
                    i64::from(record.iid.get()),
                    record.doc_id.as_str(),
                    i64::from(record.ord),
                    text,
                    record.passage_hash.as_str(),
                    fields,
                    record.segment_id.as_str(),
                    to_sql_u64(record.created_generation.get(), "created_generation")?,
                    dead_since_gen,
                ],
            )
            .map_err(|error| database_error("write a passage", &error))?;
        Ok(())
    }

    /// Reads one passage by internal identifier, or `None` when it is unknown.
    ///
    /// Dead passages are returned too: this is the row-level view used for
    /// inspection and export.
    pub fn read_passage(&self, iid: Iid) -> Result<Option<PassageRecord>, CribleError> {
        passage_by_iid(&self.connection, iid)
    }

    /// Passages of one document, in reading order.
    ///
    /// Dead passages are included on purpose: this is the inspection and export
    /// view of a document, the one used to explain why a passage is absent from
    /// the results. Search results only range over the live passages, as
    /// [`RecordStore::live_iids`] defines them.
    pub fn passages_of_document(&self, doc_id: &str) -> Result<Vec<PassageRecord>, CribleError> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT iid, doc_id, ord, text, passage_hash, fields, segment_id,
                        created_generation, dead_since_gen
                 FROM passages WHERE doc_id = ?1 ORDER BY ord",
            )
            .map_err(|error| database_error("prepare the passages query", &error))?;
        let rows = statement
            .query_map(params![doc_id], passage_row)
            .map_err(|error| database_error("query the passages of a document", &error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| database_error("read the passages of a document", &error))?;
        rows.into_iter().map(passage_from_row).collect()
    }

    /// Internal identifiers of the passages that are not dead, in ascending
    /// order.
    pub fn live_iids(&self) -> Result<Vec<Iid>, CribleError> {
        let mut statement = self
            .connection
            .prepare("SELECT iid FROM passages WHERE dead_since_gen IS NULL ORDER BY iid")
            .map_err(|error| database_error("prepare the live iids query", &error))?;
        let iids = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|error| database_error("query the live iids", &error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| database_error("read the live iids", &error))?;
        iids.into_iter()
            .map(|iid| from_sql_u32(iid, "iid").map(Iid::new))
            .collect()
    }

    /// Borrows the writable connection of the reference database.
    ///
    /// Only `GenerationStore` uses it, to read the reference state outside a
    /// transaction while it holds the single writer of the index.
    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Values of the `meta` row of this database.
    pub(crate) fn meta(&self) -> Result<Meta, CribleError> {
        read_meta(&self.connection)
    }

    /// Reads the `batches` row of `batch_id`, or `None` when the batch has
    /// never been applied (INV-10).
    pub(crate) fn batch(&self, batch_id: &str) -> Result<Option<StoredBatch>, CribleError> {
        batch_by_id(&self.connection, batch_id)
    }

    /// Identifiers of the segments SQLite references, in ascending order.
    ///
    /// This is the authoritative set of the visible segments: a directory of
    /// `segments/` that is absent from it is an orphan, left by an aborted
    /// attach (ADR-0016, INV-04).
    pub(crate) fn segment_ids(&self) -> Result<Vec<String>, CribleError> {
        segment_ids(&self.connection)
    }

    /// Row counts of the reference state, as inspection reports them.
    pub(crate) fn counts(&self) -> Result<Counts, CribleError> {
        counts(&self.connection)
    }

    /// Records the epoch in `meta.epoch`, at the creation of the database.
    ///
    /// A database without its `meta` row cannot name its epoch, so the update
    /// must touch exactly one row.
    pub(crate) fn set_epoch(&mut self, epoch: Epoch) -> Result<(), CribleError> {
        let changed = self
            .connection
            .execute(
                "UPDATE meta SET epoch = ?1 WHERE id = 1",
                params![epoch.get()],
            )
            .map_err(|error| database_error("record the epoch", &error))?;
        if changed != 1 {
            return Err(CribleError::new(
                ErrorCode::Internal,
                "meta has no row, so the epoch cannot be recorded",
            ));
        }
        Ok(())
    }

    /// Opens the transaction that carries one whole generation change.
    ///
    /// The caller writes the batches, the segments, the documents, the
    /// passages, the tombstones and `meta.generation` through the functions of
    /// this module that take a [`Transaction`], then commits once: that commit
    /// is the single commit point of the index (ADR-0016). Dropping the
    /// transaction, which a returned error or a panic does, rolls it back, so a
    /// failed change leaves the previous generation untouched (INV-03).
    pub(crate) fn begin(&mut self) -> Result<Transaction<'_>, CribleError> {
        self.connection
            .transaction()
            .map_err(|error| database_error("open the commit transaction", &error))
    }

    /// Completes the `passage_change_generation` marker of an epoch created
    /// before P5 (`ADR-0088`, decision 4).
    ///
    /// The column is added when it is absent, then the marker is computed once
    /// from the rows `passages` holds and written in the same transaction. That
    /// changes no generation, no manifest and no visible state: the marker
    /// describes rows the reference state already committed. A read-only open
    /// never calls this method, because it writes nothing into the epoch
    /// (ADR-0056, ADR-0087).
    pub(crate) fn ensure_passage_change_generation(&mut self) -> Result<(), CribleError> {
        if has_passage_change_generation(&self.connection)? {
            return Ok(());
        }
        let transaction = self
            .connection
            .transaction()
            .map_err(|error| database_error("open the schema completion transaction", &error))?;
        transaction
            .execute(ADD_PASSAGE_CHANGE_GENERATION, [])
            .map_err(|error| database_error("add the passage change marker", &error))?;
        let marker = passage_change_generation(&transaction)?;
        transaction
            .execute(
                "UPDATE meta SET passage_change_generation = ?1 WHERE id = 1",
                params![to_sql_u64(marker.get(), "passage_change_generation")?],
            )
            .map_err(|error| database_error("complete the passage change marker", &error))?;
        transaction
            .commit()
            .map_err(|error| database_error("commit the passage change marker", &error))
    }
}

/// Reads the `meta` row, which [`RecordStore::create`] always writes.
///
/// `passage_change_generation` is read by name on `SELECT *`: a database written
/// before P5 does not have the column, and SQLite then reports the name as
/// unknown, which is read as `NULL` (`ADR-0088`, decision 4 — the column is
/// additive, and `format_version` stays 1). The same read reports `NULL` for a
/// row the column was never completed on. Reading by name keeps the commit path
/// free of a schema query: the marker is one column of the row this statement
/// already visits.
pub(crate) fn read_meta(connection: &Connection) -> Result<Meta, CribleError> {
    let row = connection
        .query_row("SELECT * FROM meta WHERE id = 1", [], |row| {
            let generation: i64 = row.get("generation")?;
            let epoch: i64 = row.get("epoch")?;
            let next_iid: i64 = row.get("next_iid")?;
            let marker = match row.get::<_, Option<i64>>("passage_change_generation") {
                Ok(marker) => marker,
                // The column is absent: an epoch this build never opened for
                // writing, whose marker is not certified.
                Err(rusqlite::Error::InvalidColumnName(_)) => None,
                Err(error) => return Err(error),
            };
            Ok((generation, epoch, next_iid, marker))
        })
        .optional()
        .map_err(|error| database_error("read meta", &error))?;
    let Some((generation, epoch, next_iid, passage_change_generation)) = row else {
        return Err(CribleError::new(
            ErrorCode::Internal,
            "meta is empty: the records database has no generation row",
        ));
    };
    let passage_change_generation = passage_change_generation
        .map(|marker| from_sql_u64(marker, "passage_change_generation").map(Generation::new))
        .transpose()?;
    Ok(Meta {
        generation: Generation::new(from_sql_u64(generation, "generation")?),
        epoch: Epoch::new(from_sql_u32(epoch, "epoch")?),
        next_iid: from_sql_u32(next_iid, "next_iid")?,
        passage_change_generation,
    })
}

/// Reads the segment identifiers of the `segments` table, in ascending order.
pub(crate) fn segment_ids(connection: &Connection) -> Result<Vec<String>, CribleError> {
    let mut statement = connection
        .prepare("SELECT segment_id FROM segments ORDER BY segment_id")
        .map_err(|error| database_error("prepare the segment ids query", &error))?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| database_error("query the segment ids", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the segment ids", &error))
}

/// Row counts of the reference state, as inspection reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Rows of the `documents` table.
    pub(crate) documents: u64,
    /// Rows of the `passages` table, dead passages included.
    pub(crate) passages: u64,
}

/// Counts the rows of the two content tables.
pub(crate) fn counts(connection: &Connection) -> Result<Counts, CribleError> {
    let documents: i64 = connection
        .query_row("SELECT count(*) FROM documents", [], |row| row.get(0))
        .map_err(|error| database_error("count the documents", &error))?;
    let passages: i64 = connection
        .query_row("SELECT count(*) FROM passages", [], |row| row.get(0))
        .map_err(|error| database_error("count the passages", &error))?;
    Ok(Counts {
        documents: from_sql_u64(documents, "documents count")?,
        passages: from_sql_u64(passages, "passages count")?,
    })
}

/// Counts the batches the reference state applied, for the daily analytics row
/// (ADR-0117, decision 1; ADR-0118, decision 5).
pub(crate) fn count_batches(connection: &Connection) -> Result<u64, CribleError> {
    let batches: i64 = connection
        .query_row("SELECT count(*) FROM batches", [], |row| row.get(0))
        .map_err(|error| database_error("count the batches", &error))?;
    from_sql_u64(batches, "batches count")
}

/// Reads the `batches` row of one batch, or `None` when it was never applied.
pub(crate) fn batch_by_id(
    connection: &Connection,
    batch_id: &str,
) -> Result<Option<StoredBatch>, CribleError> {
    let row = connection
        .query_row(
            "SELECT manifest_blake3, report FROM batches WHERE batch_id = ?1",
            params![batch_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| database_error("read a batch", &error))?;
    row.map(|(manifest_blake3, report)| {
        Ok(StoredBatch {
            manifest_blake3,
            report,
        })
    })
    .transpose()
}

/// Reads every row of `batches`, in ascending `batch_id`, the way a compaction
/// copies the history of the applied batches into the next epoch (INV-10).
pub(crate) fn all_batches(connection: &Connection) -> Result<Vec<StoredBatchRow>, CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT batch_id, generation, applied_at, manifest_blake3, manifest, report
             FROM batches ORDER BY batch_id",
        )
        .map_err(|error| database_error("prepare the batches query", &error))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(|error| database_error("query the batches", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the batches", &error))?;
    rows.into_iter()
        .map(|row| {
            let (batch_id, generation, applied_at, manifest_blake3, manifest, report) = row;
            Ok(StoredBatchRow {
                batch_id,
                generation: Generation::new(from_sql_u64(generation, "generation")?),
                applied_at,
                manifest_blake3,
                manifest,
                report,
            })
        })
        .collect()
}

/// Copies one `batches` row verbatim into the transaction of an epoch.
///
/// Unlike [`insert_batch`], which stamps the wall clock of the apply, this keeps
/// the `applied_at` of the original row: a compaction moves the history, it does
/// not rewrite it.
pub(crate) fn insert_batch_row(
    transaction: &Transaction<'_>,
    row: &StoredBatchRow,
) -> Result<(), CribleError> {
    transaction
        .execute(
            "INSERT INTO batches (batch_id, generation, applied_at, manifest_blake3, manifest, report)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                row.batch_id.as_str(),
                to_sql_u64(row.generation.get(), "generation")?,
                row.applied_at.as_str(),
                row.manifest_blake3.as_str(),
                row.manifest.as_str(),
                row.report.as_str(),
            ],
        )
        .map_err(|error| database_error("copy a batch row into the commit transaction", &error))?;
    Ok(())
}

/// Reads every row of `documents`, in ascending `doc_id`, the way a compaction
/// copies the living documents into the next epoch.
pub(crate) fn all_documents(connection: &Connection) -> Result<Vec<DocumentRecord>, CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT doc_id, doc_hash, fields, updated_generation
             FROM documents ORDER BY doc_id",
        )
        .map_err(|error| database_error("prepare the documents query", &error))?;
    let rows = statement
        .query_map([], document_row)
        .map_err(|error| database_error("query the documents", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the documents", &error))?;
    rows.into_iter().map(document_from_row).collect()
}

/// Identity of one live passage, with the fields a compaction orders it by.
///
/// `docs/02-architecture.md` (compaction, step 2) sorts the live passages by
/// (`cluster_by`, `doc_id`, `ord`): a clustered field may be declared at document
/// level or at passage level. Only the passage fields are read here, and only
/// when a clustered field lives at passage level; the document fields come from
/// the document rows the compaction already reads once per document, because
/// materialising them once per passage would duplicate every document on the
/// heap. The text stays unread until the passage is copied.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LiveIdentity {
    /// Internal identifier in the epoch the row comes from.
    pub iid: Iid,
    /// External identifier of the document this passage belongs to.
    pub doc_id: String,
    /// Position of the passage in its document.
    pub ord: u32,
    /// Passage fields, parsed from their canonical JSON, or `None` when the
    /// caller reads no passage-level field.
    pub passage_fields: Option<Value>,
}

/// Reads one identity per live passage of the epoch.
///
/// `reads_passage_fields` selects the `fields` column of `passages`: a compaction
/// that clusters on document fields only, or on nothing, does not read it, so no
/// JSON value is built for the passages it does not need.
pub(crate) fn live_identities(
    connection: &Connection,
    reads_passage_fields: bool,
) -> Result<Vec<LiveIdentity>, CribleError> {
    let sql = if reads_passage_fields {
        "SELECT iid, doc_id, ord, fields
         FROM passages
         WHERE dead_since_gen IS NULL
         ORDER BY iid"
    } else {
        "SELECT iid, doc_id, ord, NULL
         FROM passages
         WHERE dead_since_gen IS NULL
         ORDER BY iid"
    };
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| database_error("prepare the live passages query", &error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| database_error("query the live passages", &error))?;
    let mut identities = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| database_error("read a live passage", &error))?
    {
        let iid = Iid::new(from_sql_u32(
            row.get(0)
                .map_err(|error| database_error("read an iid", &error))?,
            "iid",
        )?);
        let doc_id = row
            .get::<_, String>(1)
            .map_err(|error| database_error("read a doc_id", &error))?;
        let ord = from_sql_u32(
            row.get(2)
                .map_err(|error| database_error("read an ord", &error))?,
            "ord",
        )?;
        let passage_fields = match row
            .get::<_, Option<String>>(3)
            .map_err(|error| database_error("read the passage fields", &error))?
        {
            Some(raw) => Some(parse_fields(&raw)?),
            None => None,
        };
        identities.push(LiveIdentity {
            iid,
            doc_id,
            ord,
            passage_fields,
        });
    }
    Ok(identities)
}

/// Number of rows of `passages` that carry a tombstone.
///
/// A compacted epoch must hold none of them: the compaction copies the live
/// passages only, so a non-zero count is a verification failure (INV-14).
pub(crate) fn tombstoned_passages(connection: &Connection) -> Result<u64, CribleError> {
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM passages WHERE dead_since_gen IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|error| database_error("count the tombstoned passages", &error))?;
    from_sql_u64(count, "tombstoned passages count")
}

/// Records one applied batch in the transaction of its generation (INV-10).
///
/// `applied_at` is written by SQLite in RFC 3339 UTC: no decision of the engine
/// reads it, and the value is only there for an operator.
pub(crate) fn insert_batch(
    transaction: &Transaction<'_>,
    batch_id: &str,
    generation: Generation,
    manifest_blake3: &str,
    manifest: &str,
    report: &str,
) -> Result<(), CribleError> {
    transaction
        .execute(
            "INSERT INTO batches (batch_id, generation, applied_at, manifest_blake3, manifest, report)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), ?3, ?4, ?5)",
            params![
                batch_id,
                to_sql_u64(generation.get(), "generation")?,
                manifest_blake3,
                manifest,
                report,
            ],
        )
        .map_err(|error| database_error("record the batch in the commit transaction", &error))?;
    Ok(())
}

/// `doc_id`s of the live documents, in ascending order.
///
/// A document row exists only for a living document (ADR-0041), so this is the
/// set a `replace_all` batch compares itself with.
pub(crate) fn document_ids(connection: &Connection) -> Result<Vec<String>, CribleError> {
    let mut statement = connection
        .prepare("SELECT doc_id FROM documents ORDER BY doc_id")
        .map_err(|error| database_error("prepare the document ids query", &error))?;
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| database_error("query the document ids", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the document ids", &error))
}

/// Internal identifiers of the live passages of one document, in ascending
/// order.
///
/// Read before the new passages of a replacement are added, so the returned
/// set is exactly the passages the replacement or the deletion must tombstone.
pub(crate) fn live_iids_of_document(
    connection: &Connection,
    doc_id: &str,
) -> Result<Vec<Iid>, CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT iid FROM passages
             WHERE doc_id = ?1 AND dead_since_gen IS NULL ORDER BY iid",
        )
        .map_err(|error| database_error("prepare the live iids of a document", &error))?;
    let iids = statement
        .query_map(params![doc_id], |row| row.get::<_, i64>(0))
        .map_err(|error| database_error("query the live iids of a document", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the live iids of a document", &error))?;
    iids.into_iter()
        .map(|iid| from_sql_u32(iid, "iid").map(Iid::new))
        .collect()
}

/// Removes the `documents` row of a deleted document, in the transaction of its
/// generation (ADR-0041).
///
/// A removed document must exist: a missing row means the caller and the
/// reference state disagree, which is an internal error rather than a silent
/// no-op.
pub(crate) fn delete_document(
    transaction: &Transaction<'_>,
    doc_id: &str,
) -> Result<(), CribleError> {
    let changed = transaction
        .execute("DELETE FROM documents WHERE doc_id = ?1", params![doc_id])
        .map_err(|error| database_error("remove a document in the commit transaction", &error))?;
    if changed != 1 {
        return Err(CribleError::new(
            ErrorCode::Internal,
            format!("no document row has doc_id '{doc_id}', so it cannot be removed"),
        ));
    }
    Ok(())
}

/// Records one segment in the transaction of the generation that makes it
/// visible.
pub(crate) fn insert_segment(
    transaction: &Transaction<'_>,
    meta: &SegmentMeta,
) -> Result<(), CribleError> {
    let checksums = serde_json::to_string(&meta.checksums).map_err(|error| {
        CribleError::new(
            ErrorCode::Internal,
            format!(
                "cannot serialize the checksums of segment {}: {error}",
                meta.segment_id
            ),
        )
    })?;
    transaction
        .execute(
            "INSERT INTO segments (segment_id, iid_start, count, generation, batch_id, checksums)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                meta.segment_id.as_str(),
                meta.iid_start.get(),
                meta.count,
                to_sql_u64(meta.generation.get(), "generation")?,
                meta.batch_id.as_str(),
                checksums,
            ],
        )
        .map_err(|error| database_error("record a segment in the commit transaction", &error))?;
    Ok(())
}

/// Inserts or replaces one document inside the transaction of a generation.
///
/// A document row is mutable state, keyed by its external identifier: an attach
/// that only changes the fields of a document rewrites the row, without a new
/// passage (see the table of `docs/02-architecture.md`, "Suppressions, pierres
/// tombales et compaction").
pub(crate) fn insert_document(
    transaction: &Transaction<'_>,
    record: &DocumentRecord,
) -> Result<(), CribleError> {
    upsert_document(transaction, record)
}

/// Inserts one passage inside the transaction of a generation.
///
/// Unlike [`RecordStore::write_passage`], this never overwrites an existing
/// `iid`: within one epoch an iid designates one immutable passage
/// (`docs/02-architecture.md`, "Identifiants"), so reusing one is a bug and the
/// `INSERT` fails on the primary key, which rolls the whole generation back
/// (INV-03).
///
/// `compressor` is the batch compressor of the caller (ADR-0048): one instance
/// compresses every passage of the batch, never one per passage.
pub(crate) fn insert_passage(
    transaction: &Transaction<'_>,
    record: &PassageRecord,
    compressor: &mut TextCompressor,
) -> Result<(), CribleError> {
    let text = compressor.encode(&record.text)?;
    let fields = canonical_json(&record.fields)?;
    let dead_since_gen = record
        .dead_since_gen
        .map(|generation| to_sql_u64(generation.get(), "dead_since_gen"))
        .transpose()?;
    transaction
        .execute(
            "INSERT INTO passages (iid, doc_id, ord, text, passage_hash, fields,
                                   segment_id, created_generation, dead_since_gen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                i64::from(record.iid.get()),
                record.doc_id.as_str(),
                i64::from(record.ord),
                text,
                record.passage_hash.as_str(),
                fields,
                record.segment_id.as_str(),
                to_sql_u64(record.created_generation.get(), "created_generation")?,
                dead_since_gen,
            ],
        )
        .map_err(|error| database_error("record a passage in the commit transaction", &error))?;
    Ok(())
}

/// Marks one live passage as dead at `generation`.
///
/// Only a live passage can be tombstoned: an iid with no live row means the
/// caller and the reference state disagree, which is an internal error, not a
/// silent no-op.
pub(crate) fn tombstone_passage(
    transaction: &Transaction<'_>,
    iid: Iid,
    generation: Generation,
) -> Result<(), CribleError> {
    let changed = transaction
        .execute(
            "UPDATE passages SET dead_since_gen = ?2
             WHERE iid = ?1 AND dead_since_gen IS NULL",
            params![
                i64::from(iid.get()),
                to_sql_u64(generation.get(), "dead_since_gen")?,
            ],
        )
        .map_err(|error| database_error("tombstone a passage in the commit transaction", &error))?;
    if changed != 1 {
        return Err(CribleError::new(
            ErrorCode::Internal,
            format!(
                "no live passage has iid {}, so it cannot be tombstoned at generation {}",
                iid.get(),
                generation.get()
            ),
        ));
    }
    Ok(())
}

/// Moves `meta` to the generation the change publishes.
pub(crate) fn advance_meta(
    transaction: &Transaction<'_>,
    generation: Generation,
    next_iid: u32,
) -> Result<(), CribleError> {
    let changed = transaction
        .execute(
            "UPDATE meta SET generation = ?1, next_iid = ?2 WHERE id = 1",
            params![to_sql_u64(generation.get(), "generation")?, next_iid],
        )
        .map_err(|error| database_error("advance meta in the commit transaction", &error))?;
    if changed != 1 {
        return Err(CribleError::new(
            ErrorCode::Internal,
            "meta has no row, so the generation cannot advance",
        ));
    }
    Ok(())
}

/// Records, inside the transaction of a generation, that it created or killed a
/// passage (`ADR-0088`, decision 3).
///
/// The write is atomic with the commit point (ADR-0016): the lexical index of
/// the epoch is up to date for a generation when this marker is at most the
/// payload of its last tantivy commit, so a marker the commit did not write
/// would certify an index that missed a passage. The caller writes it exactly
/// when the generation creates a live passage or tombstones one.
pub(crate) fn mark_passage_change(
    transaction: &Transaction<'_>,
    generation: Generation,
) -> Result<(), CribleError> {
    let changed = transaction
        .execute(
            "UPDATE meta SET passage_change_generation = ?1 WHERE id = 1",
            params![to_sql_u64(generation.get(), "passage_change_generation")?],
        )
        .map_err(|error| {
            database_error(
                "record the passage change in the commit transaction",
                &error,
            )
        })?;
    if changed != 1 {
        return Err(CribleError::new(
            ErrorCode::Internal,
            "meta has no row, so the passage change cannot be recorded",
        ));
    }
    Ok(())
}

/// The marker an epoch whose `passage_change_generation` was never written must
/// carry, read from the rows `passages` holds.
///
/// The last generation that created a passage or made one die is the maximum of
/// `created_generation` and `dead_since_gen`: a compaction renumbers the
/// identifiers but keeps those two columns, so the marker stays conservative
/// after one. `0` when the epoch carries no passage (`ADR-0088`, decision 4).
pub(crate) fn passage_change_generation(
    connection: &Connection,
) -> Result<Generation, CribleError> {
    let (created, dead): (Option<i64>, Option<i64>) = connection
        .query_row(
            "SELECT max(created_generation), max(dead_since_gen) FROM passages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| database_error("read the passage generations", &error))?;
    let mut latest = Generation::new(0);
    for value in [created, dead].into_iter().flatten() {
        latest = latest.max(Generation::new(from_sql_u64(value, "passage generation")?));
    }
    Ok(latest)
}

/// DDL adding the marker to a database created before P5 (`ADR-0088`,
/// decision 4): a nullable column, so `format_version` stays 1.
const ADD_PASSAGE_CHANGE_GENERATION: &str =
    "ALTER TABLE meta ADD COLUMN passage_change_generation INTEGER";

/// True when the `meta` table of the database holds the marker column.
fn has_passage_change_generation(connection: &Connection) -> Result<bool, CribleError> {
    let count: i64 = connection
        .query_row(
            "SELECT count(*) FROM pragma_table_info('meta')
             WHERE name = 'passage_change_generation'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| database_error("inspect the meta schema", &error))?;
    Ok(count > 0)
}

/// Bounded pool of **read-only** connections on one `records.sqlite` file.
///
/// The connections are opened with `SQLITE_OPEN_READ_ONLY`: the pool can only
/// read, so no caller can slip a write past the `&mut self` exclusivity of
/// [`RecordStore`], the single writer of an index and the only holder of the
/// commit point (ADR-0016). Reading a WAL database read-only works because the
/// epoch directory is writable, so SQLite may create the `-shm` file.
///
/// Readers never block the writer and the writer never blocks readers, because
/// the database runs in WAL mode. A connection is opened on demand, up to the
/// capacity of the pool, and returned by the pool when the closure ends.
#[derive(Debug)]
pub struct ReadPool {
    path: PathBuf,
    capacity: usize,
    state: Mutex<PoolState>,
    available: Condvar,
}

/// Connections currently idle, plus the number checked out.
#[derive(Debug, Default)]
struct PoolState {
    idle: Vec<Connection>,
    busy: usize,
}

impl ReadPool {
    /// Creates a pool of at most `capacity` connections to the database at
    /// `path`. No connection is opened until the first read.
    pub fn new(path: &Path, capacity: usize) -> Result<Self, CribleError> {
        if capacity == 0 {
            return Err(CribleError::new(
                ErrorCode::InvalidRequest,
                "the read pool needs at least one connection",
            ));
        }
        Ok(Self {
            path: path.to_path_buf(),
            capacity,
            state: Mutex::new(PoolState::default()),
            available: Condvar::new(),
        })
    }

    /// Runs `read` on a pooled connection and gives the connection back to the
    /// pool afterwards, even when `read` fails.
    ///
    /// If `read` panics, the connection is dropped and its slot is released, so
    /// the pool stays usable; a later read opens a fresh connection.
    pub fn with_connection<T>(
        &self,
        read: impl FnOnce(&Connection) -> Result<T, CribleError>,
    ) -> Result<T, CribleError> {
        let connection = self.checkout()?;
        let mut lease = LeaseGuard {
            pool: self,
            checked_in: false,
        };
        let outcome = read(&connection);
        self.checkin(connection);
        lease.checked_in = true;
        outcome
    }

    /// Reads one passage by internal identifier, or `None` when it is unknown.
    ///
    /// This is the payload read of a search result: the text comes back
    /// decompressed and the fields parsed, exactly as [`RecordStore`] returns
    /// them, on a read-only connection so the search path can never write
    /// (INV-02). Dead passages are returned too, because the caller decides
    /// which ones its snapshot holds.
    pub fn read_passage(&self, iid: Iid) -> Result<Option<PassageRecord>, CribleError> {
        self.with_connection(|connection| passage_by_iid(connection, iid))
    }

    /// Reads the internal identifier of the passage `key`, or `None` when the
    /// reference state holds no such passage.
    ///
    /// This is the reverse of [`ReadPool::read_passage_key`], for a caller that
    /// designates a passage by its external key — `explain` does
    /// (`docs/05-api.md`, `docs/06-observabilite.md`) — and needs the internal
    /// identifier to reach the derived structures. An identifier read here never
    /// leaves the engine (INV-01).
    pub(crate) fn read_passage_iid(&self, key: &PassageKey) -> Result<Option<Iid>, CribleError> {
        self.with_connection(|connection| passage_iid_by_key(connection, key))
    }

    /// Reads one document by external identifier, or `None` when it is unknown.
    pub fn read_document(&self, doc_id: &str) -> Result<Option<DocumentRecord>, CribleError> {
        self.with_connection(|connection| document_by_id(connection, doc_id))
    }

    /// Reads at most `limit` documents written at `generation` or before, whose
    /// `doc_id` sorts after `after`, in ascending `doc_id` order.
    ///
    /// The order is the byte order of the UTF-8 `doc_id`, the `BINARY`
    /// collation of the primary key, so a page reads the primary-key index from
    /// the cursor on. A row written after `generation` describes a state the
    /// caller's snapshot does not see, and is skipped as `read_document`'s caller
    /// answers it `404` (ADR-0130, decision 6; ADR-0172).
    pub fn documents_after(
        &self,
        after: Option<&str>,
        limit: usize,
        generation: Generation,
    ) -> Result<Vec<DocumentRecord>, CribleError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let generation = to_sql_u64(generation.get(), "generation")?;
        self.with_connection(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT doc_id, doc_hash, fields, updated_generation
                     FROM documents
                     WHERE (?1 IS NULL OR doc_id > ?1) AND updated_generation <= ?2
                     ORDER BY doc_id
                     LIMIT ?3",
                )
                .map_err(|error| database_error("prepare the documents page query", &error))?;
            let rows = statement
                .query_map(params![after, generation, limit], document_row)
                .map_err(|error| database_error("query a page of documents", &error))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| database_error("read a page of documents", &error))?;
            rows.into_iter().map(document_from_row).collect()
        })
    }

    /// Reads the passages of one document, in `ord` order, dead ones included.
    ///
    /// The caller filters the dead passages against the generation of the
    /// snapshot it holds: the payload view of `GET /documents/{doc_id}` renders
    /// the live ones only (ADR-0107, decision 6).
    pub fn passages_of_document(&self, doc_id: &str) -> Result<Vec<PassageRecord>, CribleError> {
        self.with_connection(|connection| passages_of_document(connection, doc_id))
    }

    /// Reads the key of one passage by internal identifier, or `None` when it
    /// is unknown.
    ///
    /// Only `doc_id` and `ord` are read: the ranking of a search needs the key
    /// of a candidate before it knows whether the candidate survives, while the
    /// text and the fields stay unread until the payload step
    /// (`docs/03-recherche.md`, step 8).
    pub fn read_passage_key(&self, iid: Iid) -> Result<Option<PassageKey>, CribleError> {
        self.with_connection(|connection| passage_key_by_iid(connection, iid))
    }

    /// Reads the content digest of one passage by internal identifier, or
    /// `None` when it is unknown.
    ///
    /// Only `passage_hash` is read, so `dedup: content` compares its candidates
    /// without paying for the text and the fields of the payload step
    /// (`docs/04-donnees-et-ingestion.md`, `passage_hash`; `docs/03-recherche.md`,
    /// step 7 before step 8).
    pub fn read_passage_hash(&self, iid: Iid) -> Result<Option<String>, CribleError> {
        self.with_connection(|connection| passage_hash_by_iid(connection, iid))
    }

    /// Runs a trivial query on one pooled connection.
    ///
    /// [`ReadPool::new`] opens nothing, and SQLite does not validate the file
    /// header when a connection opens: a missing database, or a file that is
    /// not a SQLite database at all, would only fail at the first real read.
    /// A caller that wants the fault at its own start-up point calls this once.
    pub fn verify(&self) -> Result<(), CribleError> {
        self.with_connection(|connection| {
            connection
                .query_row("SELECT 1 FROM meta LIMIT 1", [], |row| row.get::<_, i64>(0))
                .map(|_| ())
                .map_err(|error| database_error("verify the records database", &error))
        })
    }

    /// Waits for a free connection, opening one when the pool is below its
    /// capacity.
    fn checkout(&self) -> Result<Connection, CribleError> {
        let mut state = self.lock_state();
        loop {
            if let Some(connection) = state.idle.pop() {
                state.busy += 1;
                return Ok(connection);
            }
            if state.busy < self.capacity {
                let connection = open_read_only(&self.path)?;
                state.busy += 1;
                return Ok(connection);
            }
            state = self
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Locks the pool state, recovering from a poisoned lock instead of
    /// panicking.
    fn lock_state(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts the connection back and wakes one waiting reader.
    fn checkin(&self, connection: Connection) {
        let mut state = self.lock_state();
        state.busy -= 1;
        state.idle.push(connection);
        drop(state);
        self.available.notify_one();
    }

    /// Releases the slot of a connection that was lost, so the pool stays
    /// usable after a panic inside a reader.
    fn abandon(&self) {
        let mut state = self.lock_state();
        state.busy -= 1;
        drop(state);
        self.available.notify_one();
    }
}

/// Releases the slot of a checked-out connection unless the reader returned it.
struct LeaseGuard<'a> {
    pool: &'a ReadPool,
    checked_in: bool,
}

impl Drop for LeaseGuard<'_> {
    fn drop(&mut self) {
        if !self.checked_in {
            self.pool.abandon();
        }
    }
}

/// Opens a database for reading and writing, without ever creating it.
fn open_writable(path: &Path) -> Result<Connection, CribleError> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| database_error("open the records database", &error))?;
    configure_busy_timeout(&connection)?;
    Ok(connection)
}

/// Opens a database for reading only. The pool never writes, so no caller can
/// bypass the single writer of the index.
pub(crate) fn open_read_only(path: &Path) -> Result<Connection, CribleError> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| database_error("open the records database for reading", &error))?;
    configure_busy_timeout(&connection)?;
    Ok(connection)
}

/// Opens a database for reading and writing, creating the file when missing.
fn open_or_create(path: &Path) -> Result<Connection, CribleError> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .map_err(|error| database_error("create the records database", &error))?;
    configure_busy_timeout(&connection)?;
    Ok(connection)
}

/// Wraps a SQLite failure, which is an internal error from the caller's point of
/// view.
///
/// The single exception is a lock contention: `SQLITE_BUSY` and its extended
/// codes (`SQLITE_BUSY_RECOVERY`, `SQLITE_BUSY_SNAPSHOT`, `SQLITE_BUSY_TIMEOUT`)
/// are transient, so they become `overloaded` — the client retries — instead of
/// a fake internal failure (ADR-0038). Every SQLite failure of this module goes
/// through here, so the mapping also covers connection opening and the write
/// transactions of the caller.
pub(crate) fn database_error(context: &str, error: &rusqlite::Error) -> CribleError {
    let code = match error.sqlite_error_code() {
        // `sqlite_error_code` masks the extended result code down to its
        // primary code, so every `SQLITE_BUSY_*` variant lands here.
        Some(rusqlite::ErrorCode::DatabaseBusy) => ErrorCode::Overloaded,
        _ => ErrorCode::Internal,
    };
    CribleError::new(code, format!("cannot {context}: {error}"))
}

/// True when `path` does not hold a database yet: missing file, or empty file
/// left by a failed creation.
fn is_new_database(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.len() == 0,
        Err(_) => true,
    }
}

/// Converts a counter to the signed integer SQLite stores.
fn to_sql_u64(value: u64, field: &str) -> Result<i64, CribleError> {
    i64::try_from(value).map_err(|_| {
        CribleError::new(
            ErrorCode::InvalidRequest,
            format!("{field} {value} does not fit in a SQLite integer"),
        )
    })
}

/// Converts a non-negative SQLite integer read back from disk.
fn from_sql_u64(value: i64, field: &str) -> Result<u64, CribleError> {
    u64::try_from(value).map_err(|_| {
        CribleError::new(
            ErrorCode::Internal,
            format!("stored {field} {value} is negative"),
        )
    })
}

/// Converts an integer read back from a `u32` column.
pub(crate) fn from_sql_u32(value: i64, field: &str) -> Result<u32, CribleError> {
    u32::try_from(value).map_err(|_| {
        CribleError::new(
            ErrorCode::Internal,
            format!("stored {field} {value} does not fit in u32"),
        )
    })
}

/// Serializes fields as canonical JSON: keys sorted at every level, no space
/// around separators (ADR-0019).
pub(crate) fn canonical_json(fields: &Value) -> Result<String, CribleError> {
    serde_json::to_string(&canonical_value(fields)).map_err(|error| {
        CribleError::new(
            ErrorCode::InvalidRequest,
            format!("cannot serialize fields as JSON: {error}"),
        )
    })
}

/// Serializes a structure as canonical JSON: keys sorted at every level, compact,
/// no space.
///
/// Reserved for structures, not for a value that is already decoded: it goes
/// through `serde_json::to_value`, which copies the whole document, so a caller
/// holding a [`Value`] calls [`canonical_json`] instead and pays no copy. The
/// sorting is explicit, so the bytes written on disk depend neither on the
/// declaration order of a structure nor on the map implementation of
/// `serde_json` (ADR-0019, ADR-0027).
pub(crate) fn serialize_canonical<T: serde::Serialize>(
    value: &T,
) -> Result<String, serde_json::Error> {
    let value = serde_json::to_value(value)?;
    serde_json::to_string(&canonical_value(&value))
}

/// Rebuilds `value` with the keys of every object in lexicographic order.
///
/// Arrays keep their order: it carries meaning. Sorting is explicit here so the
/// on-disk bytes do not depend on the key order of the input, nor on the map
/// implementation of `serde_json`.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<(&str, &Value)> = object
                .iter()
                .map(|(key, child)| (key.as_str(), child))
                .collect();
            entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
            let mut canonical = Map::new();
            for (key, child) in entries {
                canonical.insert(key.to_owned(), canonical_value(child));
            }
            Value::Object(canonical)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        scalar => scalar.clone(),
    }
}

/// Reusable zstd compressor for the `passages.text` frames (ADR-0048).
///
/// `zstd::stream::encode_all` builds a zstd context on every call, which costs
/// 34 to 45 µs per passage (MES-15, § 4: 67 to 90 ms for a 2 000-passage
/// attach). One compressor therefore serves a whole batch of written
/// passages, and is rebuilt only when a new batch starts.
///
/// Nothing else changes: the level stays [`TEXT_COMPRESSION_LEVEL`], the column
/// still holds one plain zstd frame, and [`decode_text`] keeps reading the
/// frames the previous method wrote.
pub(crate) struct TextCompressor {
    compressor: zstd::bulk::Compressor<'static>,
}

impl TextCompressor {
    /// Builds the compressor for one batch of written passages.
    pub(crate) fn new() -> Result<Self, CribleError> {
        let compressor = zstd::bulk::Compressor::new(TEXT_COMPRESSION_LEVEL).map_err(|error| {
            CribleError::new(
                ErrorCode::Internal,
                format!("cannot create the passage text compressor: {error}"),
            )
        })?;
        Ok(Self { compressor })
    }

    /// Compresses one passage text into a zstd frame.
    pub(crate) fn encode(&mut self, text: &str) -> Result<Vec<u8>, CribleError> {
        self.compressor.compress(text.as_bytes()).map_err(|error| {
            CribleError::new(
                ErrorCode::Internal,
                format!("cannot compress a passage text: {error}"),
            )
        })
    }
}

/// Decompresses a `passages.text` frame back to UTF-8.
fn decode_text(frame: &[u8]) -> Result<String, CribleError> {
    let bytes = zstd::stream::decode_all(frame).map_err(|error| {
        CribleError::new(
            ErrorCode::Internal,
            format!("cannot decompress a passage text: {error}"),
        )
    })?;
    String::from_utf8(bytes).map_err(|error| {
        CribleError::new(
            ErrorCode::Internal,
            format!("stored passage text is not UTF-8: {error}"),
        )
    })
}

/// Inserts or replaces one `documents` row.
///
/// Shared by the autocommit [`RecordStore::write_document`] and the commit
/// transaction of a generation, so both write the same bytes.
fn upsert_document(connection: &Connection, record: &DocumentRecord) -> Result<(), CribleError> {
    let fields = canonical_json(&record.fields)?;
    connection
        .execute(
            "INSERT INTO documents (doc_id, doc_hash, fields, updated_generation)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(doc_id) DO UPDATE SET
                 doc_hash = excluded.doc_hash,
                 fields = excluded.fields,
                 updated_generation = excluded.updated_generation",
            params![
                record.doc_id.as_str(),
                record.doc_hash.as_str(),
                fields,
                to_sql_u64(record.updated_generation.get(), "updated_generation")?,
            ],
        )
        .map_err(|error| database_error("write a document", &error))?;
    Ok(())
}

/// Reads one passage by internal identifier, the query "passages by iid".
///
/// Shared by the autocommit [`RecordStore::read_passage`] and the read-only
/// [`ReadPool::read_passage`], so both return the same record.
pub(crate) fn passage_by_iid(
    connection: &Connection,
    iid: Iid,
) -> Result<Option<PassageRecord>, CribleError> {
    let row = connection
        .query_row(
            "SELECT iid, doc_id, ord, text, passage_hash, fields, segment_id,
                    created_generation, dead_since_gen
             FROM passages WHERE iid = ?1",
            params![i64::from(iid.get())],
            passage_row,
        )
        .optional()
        .map_err(|error| database_error("read a passage", &error))?;
    row.map(passage_from_row).transpose()
}

/// Streams the text of the passages a generation created after `since`.
///
/// The catch-up of the restart of the lexical branch ("Reprise au démarrage",
/// `Gt < G`) indexes the encoder input of those passages (`docs/03`), which is
/// exactly the `passages.text` this reads and decompresses. Only the live
/// passages are reported: a passage created and tombstoned before the lexical
/// index reached it has nothing to index. The rows come in ascending `iid`
/// order, so two catch-ups of the same gap index the same documents in the same
/// order.
pub(crate) fn for_each_passage_created_after(
    connection: &Connection,
    since: Generation,
    mut visit: impl FnMut(Iid, &str) -> Result<(), CribleError>,
) -> Result<(), CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT iid, text FROM passages
             WHERE created_generation > ?1 AND dead_since_gen IS NULL ORDER BY iid",
        )
        .map_err(|error| database_error("prepare the created passages query", &error))?;
    let mut rows = statement
        .query(params![to_sql_u64(since.get(), "created_generation")?])
        .map_err(|error| database_error("query the created passages", &error))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| database_error("read a created passage row", &error))?
    {
        let (iid, text) = passage_text_row(row)?;
        visit(iid, &text)?;
    }
    Ok(())
}

/// Streams the text of every live passage of the reference state.
///
/// This is the full rebuild of the lexical branch: it reads the whole
/// `passages` table, so only the recovery of a lexical index that cannot be
/// caught up calls it, and `RECONSTRUIRE-LEXICAL` is the task that decides when a
/// rebuild is worth its cost.
pub(crate) fn for_each_live_passage(
    connection: &Connection,
    mut visit: impl FnMut(Iid, &str) -> Result<(), CribleError>,
) -> Result<(), CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT iid, text FROM passages
             WHERE dead_since_gen IS NULL ORDER BY iid",
        )
        .map_err(|error| database_error("prepare the live passages query", &error))?;
    let mut rows = statement
        .query([])
        .map_err(|error| database_error("query the live passages", &error))?;
    while let Some(row) = rows
        .next()
        .map_err(|error| database_error("read a live passage row", &error))?
    {
        let (iid, text) = passage_text_row(row)?;
        visit(iid, &text)?;
    }
    Ok(())
}

/// Reads one `(iid, text)` row of the passage text queries.
fn passage_text_row(row: &Row<'_>) -> Result<(Iid, String), CribleError> {
    let iid: i64 = row
        .get(0)
        .map_err(|error| database_error("read a passage iid", &error))?;
    let frame: Vec<u8> = row
        .get(1)
        .map_err(|error| database_error("read a passage text", &error))?;
    Ok((Iid::new(from_sql_u32(iid, "iid")?), decode_text(&frame)?))
}

/// Internal identifiers of the passages tombstoned after `since`.
///
/// The mirror of [`for_each_passage_created_after`]: the catch-up of the lexical
/// branch removes what died after `Gt`, whether the passage was already indexed
/// or not. The rows are read in `iid` order so a commit applies the deletions in
/// a stable order, which keeps two replays of the same state identical on disk;
/// the order is not significant for the result, since a deletion names one
/// document.
pub(crate) fn iids_dead_after(
    connection: &Connection,
    since: Generation,
) -> Result<Vec<Iid>, CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT iid FROM passages
             WHERE dead_since_gen > ?1 ORDER BY iid",
        )
        .map_err(|error| database_error("prepare the tombstoned iids query", &error))?;
    let rows = statement
        .query_map(params![to_sql_u64(since.get(), "generation")?], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|error| database_error("query the tombstoned iids", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read a tombstoned iid", &error))?;
    rows.into_iter()
        .map(|iid| from_sql_u32(iid, "iid").map(Iid::new))
        .collect()
}

/// Reads the key of one passage, the query "passage key by iid".
///
/// The two identity columns only: `read_passage` would also decompress the
/// text and parse the fields, which the ranking does not need.
pub(crate) fn passage_key_by_iid(
    connection: &Connection,
    iid: Iid,
) -> Result<Option<PassageKey>, CribleError> {
    let row = connection
        .query_row(
            "SELECT doc_id, ord FROM passages WHERE iid = ?1",
            params![i64::from(iid.get())],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|error| database_error("read a passage key", &error))?;
    let Some((doc_id, ord)) = row else {
        return Ok(None);
    };
    let ord = from_sql_u32(ord, "ord")?;
    let doc_id = DocId::new(doc_id).map_err(|_| {
        CribleError::new(
            ErrorCode::Internal,
            "a stored doc_id is not a valid external identifier",
        )
    })?;
    Ok(Some(PassageKey::new(doc_id, ord)))
}

/// Reads the internal identifier of one passage, the query "passage iid by key".
///
/// The key `doc_id#ord` designates one passage of a document (`docs/02:48`).
/// `rusqlite` reads the first row of the query and ignores the ones that follow,
/// so this query does not detect a duplicate: uniqueness is guaranteed upstream,
/// by the batch reader, which refuses a document whose `ord`s are not the
/// contiguous sequence of `docs/04:130` and whose `doc_id` is not unique in the
/// batch (`docs/04:207`; ADR-0039, ADR-0040).
pub(crate) fn passage_iid_by_key(
    connection: &Connection,
    key: &PassageKey,
) -> Result<Option<Iid>, CribleError> {
    let row = connection
        .query_row(
            "SELECT iid FROM passages WHERE doc_id = ?1 AND ord = ?2",
            params![key.doc_id().as_str(), i64::from(key.ord())],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| database_error("read a passage identifier", &error))?;
    row.map(|iid| from_sql_u32(iid, "iid").map(Iid::new))
        .transpose()
}

/// Reads the content digest of one passage, the query "passage hash by iid".
///
/// `dedup: content` compares this digest of its candidates before the payload
/// step, so the text and the fields stay unread (`docs/03-recherche.md`, step 7
/// runs before step 8; `docs/04-donnees-et-ingestion.md`, `passage_hash`).
pub(crate) fn passage_hash_by_iid(
    connection: &Connection,
    iid: Iid,
) -> Result<Option<String>, CribleError> {
    connection
        .query_row(
            "SELECT passage_hash FROM passages WHERE iid = ?1",
            params![i64::from(iid.get())],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| database_error("read a passage hash", &error))
}

/// Reads one document, the query "documents by id".
pub(crate) fn document_by_id(
    connection: &Connection,
    doc_id: &str,
) -> Result<Option<DocumentRecord>, CribleError> {
    let row = connection
        .query_row(
            "SELECT doc_id, doc_hash, fields, updated_generation
             FROM documents WHERE doc_id = ?1",
            params![doc_id],
            document_row,
        )
        .optional()
        .map_err(|error| database_error("read a document", &error))?;
    row.map(document_from_row).transpose()
}

/// True when the `documents` table holds a row of `doc_id`.
///
/// The read is bounded by the primary key of `documents`, which ADR-0066 allows
/// on the commit path: it tells a document the transaction creates from one it
/// rewrites, without counting the table. It costs one primary-key probe for each
/// document written through [`crate::generation`]'s `GenerationChange`; the attach
/// path pays none, since its report already counts the created documents.
pub(crate) fn document_exists(connection: &Connection, doc_id: &str) -> Result<bool, CribleError> {
    connection
        .query_row(
            "SELECT 1 FROM documents WHERE doc_id = ?1",
            params![doc_id],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(|error| database_error("read whether a document exists", &error))
}

/// Reads the passages of one document, in `ord` order, dead ones included.
pub(crate) fn passages_of_document(
    connection: &Connection,
    doc_id: &str,
) -> Result<Vec<PassageRecord>, CribleError> {
    let mut statement = connection
        .prepare(
            "SELECT iid, doc_id, ord, text, passage_hash, fields, segment_id,
                    created_generation, dead_since_gen
             FROM passages WHERE doc_id = ?1 ORDER BY ord",
        )
        .map_err(|error| database_error("prepare the passages query", &error))?;
    let rows = statement
        .query_map(params![doc_id], passage_row)
        .map_err(|error| database_error("query the passages of a document", &error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| database_error("read the passages of a document", &error))?;
    rows.into_iter().map(passage_from_row).collect()
}

/// Raw columns of a `documents` row.
type DocumentColumns = (String, String, String, i64);

/// Raw columns of a `passages` row.
type PassageColumns = (
    i64,
    String,
    i64,
    Vec<u8>,
    String,
    String,
    String,
    i64,
    Option<i64>,
);

fn document_row(row: &Row<'_>) -> rusqlite::Result<DocumentColumns> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn passage_row(row: &Row<'_>) -> rusqlite::Result<PassageColumns> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

fn document_from_row(row: DocumentColumns) -> Result<DocumentRecord, CribleError> {
    let (doc_id, doc_hash, fields, updated_generation) = row;
    Ok(DocumentRecord {
        doc_id,
        doc_hash,
        fields: parse_fields(&fields)?,
        updated_generation: Generation::new(from_sql_u64(
            updated_generation,
            "updated_generation",
        )?),
    })
}

fn passage_from_row(row: PassageColumns) -> Result<PassageRecord, CribleError> {
    let (iid, doc_id, ord, text, passage_hash, fields, segment_id, created, dead) = row;
    Ok(PassageRecord {
        iid: Iid::new(from_sql_u32(iid, "iid")?),
        doc_id,
        ord: from_sql_u32(ord, "ord")?,
        text: decode_text(&text)?,
        passage_hash,
        fields: parse_fields(&fields)?,
        segment_id,
        created_generation: Generation::new(from_sql_u64(created, "created_generation")?),
        dead_since_gen: dead
            .map(|generation| from_sql_u64(generation, "dead_since_gen").map(Generation::new))
            .transpose()?,
    })
}

/// Parses the canonical JSON stored in a `fields` column.
pub(crate) fn parse_fields(fields: &str) -> Result<Value, CribleError> {
    serde_json::from_str(fields).map_err(|error| {
        CribleError::new(
            ErrorCode::Internal,
            format!("stored fields are not valid JSON: {error}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds the SQLite failure carrying the result code `code`.
    fn sqlite_failure(code: i32) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
    }

    #[test]
    fn busy_errors_become_overloaded() {
        // The plain code plus the variants SQLite raises in WAL mode: a stale
        // snapshot and a WAL recovery, which ADR-0038 lists explicitly.
        for code in [
            rusqlite::ffi::SQLITE_BUSY,
            rusqlite::ffi::SQLITE_BUSY_SNAPSHOT,
            rusqlite::ffi::SQLITE_BUSY_RECOVERY,
        ] {
            let error = database_error("write a document", &sqlite_failure(code));
            assert_eq!(
                error.code(),
                ErrorCode::Overloaded,
                "SQLite code {code} is a lock contention, so it must be retryable"
            );
        }
    }

    #[test]
    fn other_sqlite_errors_stay_internal() {
        for code in [
            rusqlite::ffi::SQLITE_READONLY,
            rusqlite::ffi::SQLITE_READONLY_RECOVERY,
            rusqlite::ffi::SQLITE_CORRUPT,
            rusqlite::ffi::SQLITE_CONSTRAINT,
        ] {
            let error = database_error("write a document", &sqlite_failure(code));
            assert_eq!(
                error.code(),
                ErrorCode::Internal,
                "SQLite code {code} is not a lock contention"
            );
        }
    }

    /// Texts of every shape a passage can carry: empty, short, non-ASCII, and
    /// long enough to span several zstd blocks (ADR-0048).
    fn sample_texts() -> Vec<String> {
        vec![
            String::new(),
            "Le présent arrêté entre en vigueur le lendemain de sa publication.".to_owned(),
            "Article 1er — « le maire » ; élève, œuvre, naïf.".to_owned(),
            "Un texte de passage représentatif. ".repeat(8_000),
        ]
    }

    #[test]
    fn text_compressor_round_trips_empty_and_long_texts() {
        let mut compressor = TextCompressor::new().expect("the compressor is created");
        for text in sample_texts() {
            let frame = compressor
                .encode(&text)
                .expect("the passage text is compressed");
            assert_eq!(
                decode_text(&frame).expect("the frame decodes"),
                text,
                "a {} byte text must survive compression and decompression",
                text.len()
            );
        }
    }

    #[test]
    fn text_compressor_serves_a_whole_batch_of_passages() {
        // One compressor carries every passage of a batch (ADR-0048), so it must
        // not leak state from one text to the next, nor from one empty text to a
        // long one.
        let texts = sample_texts();
        let mut compressor = TextCompressor::new().expect("the compressor is created");
        let mut frames = Vec::new();
        for text in &texts {
            frames.push(compressor.encode(text).expect("the text is compressed"));
        }
        for (frame, text) in frames.iter().zip(&texts) {
            assert_eq!(decode_text(frame).expect("the frame decodes"), *text);
            assert_eq!(
                *frame,
                TextCompressor::new()
                    .expect("the reference compressor is created")
                    .encode(text)
                    .expect("the reference text is compressed"),
                "a compressor carries no state from one passage to the next (ADR-0048): \
                 the frame of a fresh compressor must be the same"
            );
        }
    }

    #[test]
    fn frames_written_by_encode_all_still_decode() {
        // Text already stored was compressed one context per passage with
        // `zstd::stream::encode_all`; no migration rewrites it (ADR-0048). The
        // criterion is decompression, never byte equality: a zstd header may
        // carry the content size.
        for text in sample_texts() {
            let legacy = zstd::stream::encode_all(text.as_bytes(), TEXT_COMPRESSION_LEVEL)
                .expect("the legacy frame is written");
            assert_eq!(
                decode_text(&legacy).expect("a legacy frame decodes"),
                text,
                "a frame of the previous method must keep decoding"
            );
        }
    }
}
