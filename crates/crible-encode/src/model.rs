// SPDX-License-Identifier: Apache-2.0

//! Loading of an ONNX encoder and encoding of texts with it.
//!
//! The model directory is the one of `docs/04-donnees-et-ingestion.md`: a
//! `model.json` describing the model, an fp32 ONNX graph, an optional INT8 one,
//! and a tokenizer. The graph returns the last hidden state; Crible applies the
//! prompt, the CLS pooling and the L2 normalization itself, as the export does
//! not.
//!
//! A [`Model`] holds **one** precision. The registry of [`crate::ModelRegistry`]
//! keys sessions by `(fingerprint, precision)`, because the INT8 file is outside
//! the fingerprint and both graphs of one model must stay distinct (ADR-0051).
//!
//! ONNX Runtime is loaded dynamically (`ort` with the `load-dynamic` feature):
//! the library is named by `ORT_DYLIB_PATH`, never linked at build time.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crible_core::error::{CribleError, ErrorCode};
use crible_core::model::{ModelConfig, ModelKind, Prompts};
use ort::session::Session;
use rayon::prelude::*;
use tokenizers::Tokenizer;

/// Side of the model a text belongs to, which picks the prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// A search query, encoded with the `query` prompt.
    Query,
    /// A document passage, encoded with the `document` prompt.
    Document,
}

/// Precision of an ONNX graph of the model.
///
/// Queries use [`Precision::Fp32`] by default
/// ([`crate::DEFAULT_QUERY_PRECISION`], ADR-0052), and the acceptance check and
/// the online document encoding also use [`Precision::Fp32`]
/// (`docs/04-donnees-et-ingestion.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Precision {
    /// Dynamically quantized graph, kept for comparisons, fallback and
    /// diagnosis (ADR-0052).
    Int8,
    /// Reference graph, the default for queries, the acceptance check and
    /// online documents.
    Fp32,
}

/// A vector produced by an encoder, and whether its input was truncated.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedText {
    /// Pooled and, when the configuration asks for it, normalized vector.
    pub vector: Vec<f32>,
    /// Whether the token count exceeded the limit and the tail was dropped.
    pub truncated: bool,
}

/// An ONNX encoder loaded from a model directory, for one precision.
///
/// The registry keys the cached instance by `(fingerprint, precision)`: the same
/// directory loaded twice, or two directories describing the same model, share
/// one encoder per precision through [`crate::ModelRegistry`] (ADR-0051).
pub struct Model {
    config: ModelConfig,
    precision: Precision,
    tokenizer: Tokenizer,
    /// Id that fills the right of a short text in a batch; the attention mask
    /// hides it, so any id would do, and the tokenizer's own is the natural one.
    pad_id: i64,
    /// Most texts in one batch of [`Model::encode_documents`]: the fixed size
    /// of the batch dimension of the graph, or [`MAX_BATCH_TEXTS`] when it is
    /// dynamic (see [`batch_limit`]).
    max_batch_texts: usize,
    session: Mutex<Session>,
}

impl Model {
    /// Loads the fp32 graph of the model directory `directory`.
    ///
    /// The `fp32` and `tokenizer` files declared by `model.json` are hashed and
    /// compared to the declared digests before anything else, so a modified
    /// file is refused before ONNX Runtime runs it.
    ///
    /// # Errors
    ///
    /// - [`ErrorCode::InvalidRequest`] when `model.json` is malformed, a
    ///   declared file is missing or does not match its hash, or the
    ///   configuration asks for an encoder this module cannot build.
    /// - [`ErrorCode::Internal`] for an I/O failure or an ONNX Runtime failure.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, CribleError> {
        Self::load_precision(directory, Precision::Fp32)
    }

    /// Loads the graph of `precision` from the model directory `directory`.
    ///
    /// The graph file of the requested precision and the tokenizer are hashed
    /// and compared to the declared digests before ONNX Runtime opens a session,
    /// so a modified INT8 file is refused exactly as a modified fp32 one
    /// (ADR-0051).
    ///
    /// # Errors
    ///
    /// - [`ErrorCode::InvalidRequest`] when `model.json` is malformed, a
    ///   declared file is missing or does not match its hash, the INT8 graph is
    ///   requested but `model.json` declares none, or the configuration asks for
    ///   an encoder this module cannot build.
    /// - [`ErrorCode::Internal`] for an I/O failure or an ONNX Runtime failure.
    pub fn load_precision(
        directory: impl AsRef<Path>,
        precision: Precision,
    ) -> Result<Self, CribleError> {
        let directory = directory.as_ref();
        let config = read_config(directory)?;
        Self::load_with_config(directory, config, precision)
    }

    pub(crate) fn load_with_config(
        directory: &Path,
        config: ModelConfig,
        precision: Precision,
    ) -> Result<Self, CribleError> {
        if config.kind != crible_core::model::ModelKind::Onnx {
            return Err(invalid(format!(
                "model '{}' is external: it has no encoder to load",
                config.name
            )));
        }
        if config.pooling.as_deref() != Some("cls") {
            return Err(invalid(format!(
                "model '{}' uses pooling {:?}; only cls is supported",
                config.name, config.pooling
            )));
        }
        let files = config.files.as_ref().ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no files; an onnx model needs them",
                config.name
            ))
        })?;
        let (graph_path, graph_hash) = match precision {
            Precision::Fp32 => (directory.join(&files.fp32.path), files.fp32.blake3.as_str()),
            Precision::Int8 => {
                let int8 = files.int8.as_ref().ok_or_else(|| {
                    invalid(format!(
                        "model '{}' declares no int8 file; model.json must list one under \
                         files.int8 to load the INT8 graph",
                        config.name
                    ))
                })?;
                (directory.join(&int8.path), int8.blake3.as_str())
            }
        };
        verify_hash(&graph_path, graph_hash)?;
        let tokenizer_path = directory.join(&files.tokenizer.path);
        verify_hash(&tokenizer_path, &files.tokenizer.blake3)?;
        let tokenizer = read_tokenizer(&tokenizer_path)?;

        // The session runs on the device of the process (ADR-0163, decision 1).
        let session = crate::device::new_session(&graph_path)?;
        let max_batch_texts = batch_limit(&session);

        let pad_id = tokenizer
            .get_padding()
            .map_or(0, |padding| i64::from(padding.pad_id));

        Ok(Self {
            config,
            precision,
            tokenizer,
            pad_id,
            max_batch_texts,
            session: Mutex::new(session),
        })
    }

    /// Configuration the model was loaded from.
    #[must_use]
    pub fn config(&self) -> &ModelConfig {
        &self.config
    }

    /// Precision of the loaded graph.
    #[must_use]
    pub fn precision(&self) -> Precision {
        self.precision
    }

    /// Fingerprint of the configuration (ADR-0028).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.config.fingerprint()
    }

    /// Number of components of an encoded vector.
    #[must_use]
    pub fn dims(&self) -> u32 {
        self.config.dims
    }

    /// Encodes `text` without a token limit and returns the pooled, normalized
    /// vector.
    ///
    /// Documents use this form: a passage that exceeds `max_tokens` must be
    /// refused by the import check, never truncated silently (INV-11).
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails, and
    /// [`ErrorCode::Internal`] when ONNX Runtime fails or returns a shape the
    /// configuration does not describe.
    pub fn encode(&self, side: Side, text: &str) -> Result<Vec<f32>, CribleError> {
        self.encode_with_limit(side, text, None)
            .map(|encoded| encoded.vector)
    }

    /// Encodes `text`, truncating it to `max_tokens` tokens when given.
    ///
    /// The prompt of `side` and the special tokens are part of the count: the
    /// tokenizer loaded by [`Model::load`] has no truncation, so this method is
    /// the only limit (ADR-0051). An input longer than `max_tokens` keeps its
    /// first `max_tokens - 1` ids and its last id, then reports
    /// `truncated: true`; the caller decides whether that is acceptable. The
    /// last id is kept because a post-processed tokenizer ends the encoding with
    /// its final special token (`</s>` for mDenseOn), which the exported graph
    /// expects; a tokenizer without post-processing keeps its last content
    /// token instead, as the fixture does.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails or `max_tokens`
    /// is zero, and [`ErrorCode::Internal`] when ONNX Runtime fails or returns a
    /// shape the configuration does not describe.
    pub fn encode_with_limit(
        &self,
        side: Side,
        text: &str,
        max_tokens: Option<u32>,
    ) -> Result<EncodedText, CribleError> {
        let prompts = self.config.prompts.as_ref().ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no prompts; an onnx model needs them",
                self.config.name
            ))
        })?;
        let prompt = match side {
            Side::Query => &prompts.query,
            Side::Document => &prompts.document,
        };
        let (mut ids, mut mask) = tokenize(&self.tokenizer, side, prompt, text)?;
        let truncated = match max_tokens {
            Some(limit) => truncate(&mut ids, &mut mask, limit)?,
            None => false,
        };
        let length = ids.len();
        if length == 0 {
            return Err(invalid("the tokenizer produced an empty input"));
        }
        let ids: Vec<i64> = ids.into_iter().map(i64::from).collect();
        let mask: Vec<i64> = mask.into_iter().map(i64::from).collect();
        let hidden = self.run(ids, mask, 1, length)?;
        let vector = self.pool(&hidden, 0, length)?;
        Ok(EncodedText { vector, truncated })
    }

    /// Encodes the passages `texts` of the document side, in batches, and
    /// returns their vectors in the order of `texts`.
    ///
    /// The texts are sorted by token length, cut into batches of at most
    /// [`MAX_BATCH_TEXTS`] texts and [`MAX_BATCH_TOKENS`] padded tokens
    /// (ADR-0166, decision 1), or of one text for a graph whose batch
    /// dimension is fixed to 1, padded on the right to the longest text of their
    /// batch with the attention mask that hides the padding, and pooled on row
    /// 0, which the right padding never moves (ADR-0163, decision 2). As
    /// [`Model::encode`], nothing is truncated (INV-11).
    ///
    /// # Errors
    ///
    /// The errors of [`Model::encode`].
    pub fn encode_documents(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>, CribleError> {
        let prompts = self.config.prompts.as_ref().ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no prompts; an onnx model needs them",
                self.config.name
            ))
        })?;
        let mut inputs = Vec::with_capacity(texts.len());
        for text in texts {
            let (ids, mask) = tokenize(&self.tokenizer, Side::Document, &prompts.document, text)?;
            if ids.is_empty() {
                return Err(invalid("the tokenizer produced an empty input"));
            }
            inputs.push((ids, mask));
        }
        let lengths: Vec<usize> = inputs.iter().map(|(ids, _)| ids.len()).collect();
        let mut vectors: Vec<Option<Vec<f32>>> = vec![None; texts.len()];
        for batch in batches(&lengths, self.max_batch_texts) {
            let length = batch
                .iter()
                .map(|&position| lengths[position])
                .max()
                .unwrap_or(0);
            let count = batch.len();
            let mut ids = Vec::with_capacity(count * length);
            let mut mask = Vec::with_capacity(count * length);
            for &position in &batch {
                let (text_ids, text_mask) = &inputs[position];
                ids.extend(text_ids.iter().map(|&id| i64::from(id)));
                mask.extend(text_mask.iter().map(|&bit| i64::from(bit)));
                let padding = length - text_ids.len();
                ids.extend(std::iter::repeat_n(self.pad_id, padding));
                mask.extend(std::iter::repeat_n(0_i64, padding));
            }
            let hidden = self.run(ids, mask, count, length)?;
            for (row, &position) in batch.iter().enumerate() {
                vectors[position] = Some(self.pool(&hidden, row, length)?);
            }
        }
        vectors
            .into_iter()
            .map(|vector| {
                vector.ok_or_else(|| internal("a passage was left out of every encoding batch"))
            })
            .collect()
    }

    /// Runs the graph on `batch` sequences of `length` tokens and returns the
    /// flat `last_hidden_state`, checked against `[batch, length, dims]`.
    fn run(
        &self,
        ids: Vec<i64>,
        mask: Vec<i64>,
        batch: usize,
        length: usize,
    ) -> Result<Vec<f32>, CribleError> {
        let shape = vec![
            i64::try_from(batch)
                .map_err(|_| internal(format!("a batch of {batch} texts exceeds an i64")))?,
            i64::try_from(length).map_err(|_| {
                internal(format!(
                    "an input of {length} tokens exceeds the i64 shape of ONNX Runtime"
                ))
            })?,
        ];
        let mut session = self.session.lock().map_err(|_| {
            internal(format!(
                "the encoder session of model '{}' is poisoned",
                self.config.name
            ))
        })?;
        let outputs = session
            .run(ort::inputs![
                "input_ids" => ort::value::Tensor::from_array((shape.clone(), ids))
                    .map_err(|error| internal(format!("cannot build input_ids: {error}")))?,
                "attention_mask" => ort::value::Tensor::from_array((shape, mask))
                    .map_err(|error| internal(format!("cannot build attention_mask: {error}")))?,
            ])
            .map_err(|error| internal(format!("ONNX Runtime failed to encode: {error}")))?;
        let output = outputs.get("last_hidden_state").ok_or_else(|| {
            internal(format!(
                "model '{}' output 'last_hidden_state' is missing",
                self.config.name
            ))
        })?;
        let (shape, hidden) = output
            .try_extract_tensor::<f32>()
            .map_err(|error| internal(format!("cannot read 'last_hidden_state': {error}")))?;
        let expected = [batch as i64, length as i64, i64::from(self.config.dims)];
        if shape.iter().copied().collect::<Vec<i64>>() != expected {
            return Err(internal(format!(
                "model '{}' returned {:?}, expected {expected:?}",
                self.config.name, shape
            )));
        }
        Ok(hidden.to_vec())
    }

    /// CLS pooling of sequence `row` of a flat `[batch, length, dims]` output:
    /// its first token, normalized when the configuration asks for it.
    fn pool(&self, hidden: &[f32], row: usize, length: usize) -> Result<Vec<f32>, CribleError> {
        let dims = self.config.dims as usize;
        let start = row * length * dims;
        let mut vector = hidden
            .get(start..start + dims)
            .ok_or_else(|| {
                internal(format!(
                    "model '{}' returned no row {row} to pool",
                    self.config.name
                ))
            })?
            .to_vec();
        if self.config.normalize {
            let norm = vector
                .iter()
                .map(|component| f64::from(*component) * f64::from(*component))
                .sum::<f64>()
                .sqrt();
            if norm == 0.0 {
                return Err(internal(format!(
                    "model '{}' returned a zero vector, which cannot be normalized",
                    self.config.name
                )));
            }
            let norm = norm as f32;
            for component in &mut vector {
                *component /= norm;
            }
        }
        Ok(vector)
    }
}

impl std::fmt::Debug for Model {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Model")
            .field("name", &self.config.name)
            .field("dims", &self.config.dims)
            .field("precision", &self.precision)
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

/// Tokenizer of one model, used to count the tokens of a text.
///
/// Control 8 of `docs/04-donnees-et-ingestion.md` counts the tokens of every
/// passage at attach, prompt included, and refuses the batch when one exceeds
/// `max_tokens` (**INV-11**). The count needs the tokenizer only: loading ONNX
/// Runtime is neither necessary nor wanted there, so [`TokenCounter`] reads
/// `model.json`, verifies the declared blake3 of `tokenizer.json`, removes the
/// truncation declared by that file, and counts the ids.
///
/// The truncation is cleared exactly as [`Model::load_precision`] does: a
/// `truncation` in `tokenizer.json` describes the Hugging Face revision, never
/// the check, so it must not hide an over-long passage.
#[derive(Debug)]
pub struct TokenCounter {
    prompts: Prompts,
    max_tokens: u32,
    tokenizer: Tokenizer,
}

impl TokenCounter {
    /// Loads the tokenizer of the `onnx` model directory `directory`.
    ///
    /// The tokenizer file is hashed and compared to the digest declared by
    /// `model.json` before it is read, as when a full [`Model`] is loaded.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when `model.json` is malformed, the model
    /// is `external` (it has no tokenizer, so it is out of control 8), the
    /// tokenizer is missing or does not match its declared hash, or the
    /// tokenizer cannot be read.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, CribleError> {
        let directory = directory.as_ref();
        let config = read_config(directory)?;
        Self::load_with_config(directory, &config)
    }

    /// Loads the tokenizer of the `onnx` model of `directory`, whose
    /// configuration the caller already read.
    ///
    /// A command that also needs the [`ModelConfig`] for other controls (the
    /// CLI attach needs it for `max_tokens`) reads `model.json` once and calls
    /// this constructor, instead of calling [`Self::load`] next to its own
    /// read. The tokenizer file is hashed and compared to the declared digest
    /// exactly as [`Self::load`] does.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::load`].
    pub fn load_with_config(
        directory: impl AsRef<Path>,
        config: &ModelConfig,
    ) -> Result<Self, CribleError> {
        let directory = directory.as_ref();
        if config.kind != ModelKind::Onnx {
            return Err(invalid(format!(
                "model '{}' is external: it has no tokenizer to count the passage lengths",
                config.name
            )));
        }
        let files = config.files.as_ref().ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no files; an onnx model needs them",
                config.name
            ))
        })?;
        let prompts = config.prompts.as_ref().ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no prompts; an onnx model needs them",
                config.name
            ))
        })?;
        let max_tokens = config.max_tokens.ok_or_else(|| {
            invalid(format!(
                "model '{}' declares no max_tokens; an onnx model needs it",
                config.name
            ))
        })?;
        let tokenizer_path = directory.join(&files.tokenizer.path);
        verify_hash(&tokenizer_path, &files.tokenizer.blake3)?;
        Ok(Self {
            prompts: prompts.clone(),
            max_tokens,
            tokenizer: read_tokenizer(&tokenizer_path)?,
        })
    }

    /// `max_tokens` declared by `model.json`.
    ///
    /// `ModelConfig::validate` requires it for an `onnx` model, so the value is
    /// always present here.
    #[must_use]
    pub fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    /// Number of tokens of one document passage: the prompt, the text and the
    /// special tokens, with no truncation.
    ///
    /// The online lot of ADR-0055 checks one passage at a time and needs this
    /// single-passage form; a batch goes through [`Self::count_documents`].
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails.
    pub fn count_document(&self, text: &str) -> Result<usize, CribleError> {
        self.count(Side::Document, text)
    }

    /// Number of tokens of one input of `side`: the prompt, the text and the
    /// special tokens, with no truncation.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails.
    fn count(&self, side: Side, text: &str) -> Result<usize, CribleError> {
        let prompt = match side {
            Side::Query => &self.prompts.query,
            Side::Document => &self.prompts.document,
        };
        let (ids, _) = tokenize(&self.tokenizer, side, prompt, text)?;
        Ok(ids.len())
    }

    /// Number of tokens of several document passages, in the same order as
    /// `texts`.
    ///
    /// The passages are counted in parallel on the **global** rayon pool
    /// (`par_iter`), not on the `ScanPool` of
    /// `docs/07-stack-et-deploiement.md`: that pool belongs to the search path.
    /// The result keeps the order of the slice, so the caller can name the
    /// offending passages in the order of the batch rows.
    ///
    /// Calling this from a tokio worker (the P6 server) would block that worker
    /// and compete with request handling: the route must run the attach on a
    /// blocking thread, and the pool question is to be settled in P6.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails on one text.
    pub fn count_documents(&self, texts: &[&str]) -> Result<Vec<usize>, CribleError> {
        texts
            .par_iter()
            .map(|text| self.count(Side::Document, text))
            .collect()
    }
}

/// Most texts in one batch of [`Model::encode_documents`] (ADR-0163, decision 2).
pub const MAX_BATCH_TEXTS: usize = 32;

/// Most padded tokens in one batch of [`Model::encode_documents`]: texts times
/// the length of the longest (ADR-0166, decision 1). On the GB10, a batch of
/// 4 x 8 192 tokens failed with `cudaErrorIllegalAddress`, and 2 x 8 192 still
/// passed; a text of 8 192 tokens, the `max_tokens` of mDenseOn, so leaves with
/// at most one other.
pub const MAX_BATCH_TOKENS: usize = 16_384;

/// Most texts one call of the graph of `session` accepts.
///
/// A graph exported with a dynamic batch dimension (`-1` in its declared shape,
/// as mDenseOn) takes [`MAX_BATCH_TEXTS`]. A graph whose `input_ids` declares a
/// fixed batch size takes that size, at most [`MAX_BATCH_TEXTS`]: a model that
/// 1.1.0 encoded one text at a time, with a batch dimension of 1, keeps working
/// (ADR-0143, decision 1).
fn batch_limit(session: &Session) -> usize {
    session
        .inputs()
        .iter()
        .find(|input| input.name() == "input_ids")
        .and_then(|input| input.dtype().tensor_shape())
        .and_then(|shape| shape.first().copied())
        .and_then(|size| usize::try_from(size).ok())
        .filter(|&size| size > 0)
        .map_or(MAX_BATCH_TEXTS, |size| size.min(MAX_BATCH_TEXTS))
}

/// Cuts the positions of `lengths` into the batches of
/// [`Model::encode_documents`].
///
/// The positions are sorted by decreasing length, ties in their original
/// order, so a batch pads its texts to a close length. A batch closes when one
/// more text would exceed `max_texts` (at most [`MAX_BATCH_TEXTS`]) or
/// [`MAX_BATCH_TOKENS`] once padded; a single text is always a batch, whatever
/// its length.
pub(crate) fn batches(lengths: &[usize], max_texts: usize) -> Vec<Vec<usize>> {
    let max_texts = max_texts.clamp(1, MAX_BATCH_TEXTS);
    let mut order: Vec<usize> = (0..lengths.len()).collect();
    order.sort_by(|left, right| lengths[*right].cmp(&lengths[*left]));
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut longest = 0;
    for position in order {
        let length = lengths[position];
        let padded = longest.max(length).saturating_mul(current.len() + 1);
        if !current.is_empty() && (current.len() >= max_texts || padded > MAX_BATCH_TOKENS) {
            batches.push(std::mem::take(&mut current));
            longest = 0;
        }
        longest = longest.max(length);
        current.push(position);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Counts the ids of `prompt` followed by `text`, with the special tokens.
///
/// The truncation of the tokenizer was cleared at load, so the ids are the whole
/// input; the prompt and the special tokens are part of them, which is what
/// control 8 of `docs/04` counts.
fn tokenize(
    tokenizer: &Tokenizer,
    side: Side,
    prompt: &str,
    text: &str,
) -> Result<(Vec<u32>, Vec<u32>), CribleError> {
    let input = format!("{prompt}{text}");
    let encoding = tokenizer.encode(input.as_str(), true).map_err(|error| {
        invalid(format!(
            "cannot tokenize an input of side {side:?}: {error}"
        ))
    })?;
    Ok((
        encoding.get_ids().to_vec(),
        encoding.get_attention_mask().to_vec(),
    ))
}

/// Reads `path` as a tokenizer and clears the truncation it declares.
///
/// `tokenizer.json` carries the 8192-token truncation limit of the Hugging Face
/// revision. Crible never truncates silently (INV-11): the limit is removed
/// here, so an over-long input reaches the caller instead of losing its tail.
/// Queries are truncated explicitly by [`Model::encode_with_limit`], with a
/// `truncated` flag (ADR-0051); documents are checked by
/// `CONTROLER-LONGUEURS`.
fn read_tokenizer(path: &Path) -> Result<Tokenizer, CribleError> {
    let mut tokenizer = Tokenizer::from_file(path).map_err(|error| {
        invalid(format!(
            "cannot read the tokenizer {}: {error}",
            path.display()
        ))
    })?;
    tokenizer.with_truncation(None).map_err(|error| {
        invalid(format!(
            "cannot clear the truncation of the tokenizer {}: {error}",
            path.display()
        ))
    })?;
    Ok(tokenizer)
}

/// Truncates `ids` and `mask` to `limit` tokens, reporting whether they were
/// longer.
///
/// Truncation keeps the first `limit - 1` tokens and the **last** one: a
/// post-processed tokenizer ends its encoding with a special token, and dropping
/// it would feed the graph an input it never saw during the export. The prompt
/// and the special tokens are already in `ids`, so they count towards `limit`
/// (ADR-0051).
fn truncate(ids: &mut Vec<u32>, mask: &mut Vec<u32>, limit: u32) -> Result<bool, CribleError> {
    if limit == 0 {
        return Err(invalid(
            "max_tokens is zero; an input cannot be encoded with no token",
        ));
    }
    let limit = limit as usize;
    let truncated = ids.len() > limit;
    if truncated {
        let last_id = ids.pop().unwrap_or_default();
        let last_mask = mask.pop().unwrap_or_default();
        ids.truncate(limit.saturating_sub(1));
        ids.push(last_id);
        mask.truncate(limit.saturating_sub(1));
        mask.push(last_mask);
    }
    Ok(truncated)
}

/// Reads and parses `<directory>/model.json`.
///
/// The configuration loader of the server will need it; until then the registry
/// and the query encoder are its only callers, inside this crate.
pub(crate) fn read_config(directory: &Path) -> Result<ModelConfig, CribleError> {
    let path = model_json_path(directory);
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            invalid(format!(
                "{} is missing; a model directory holds model.json",
                path.display()
            ))
        } else {
            internal(format!("cannot read {}: {error}", path.display()))
        }
    })?;
    ModelConfig::from_json_str(&raw)
}

/// Path of `model.json` in `directory`, for error messages.
pub(crate) fn model_json_path(directory: &Path) -> PathBuf {
    directory.join("model.json")
}

/// Checks the blake3 digest of `path` against `declared` without holding it in
/// memory.
pub(crate) fn verify_hash(path: &Path, declared: &str) -> Result<(), CribleError> {
    let mut file = std::fs::File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            invalid(format!(
                "{} is missing; model.json declares it",
                path.display()
            ))
        } else {
            internal(format!("cannot open {}: {error}", path.display()))
        }
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| internal(format!("cannot read {}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let computed = hasher.finalize().to_hex().to_string();
    if computed != declared {
        return Err(invalid(format!(
            "{} does not match its declared hash: model.json declares {declared}, the file \
             hashes to {computed}",
            path.display()
        )));
    }
    Ok(())
}

/// Process-wide ONNX Runtime environment, built once from `ORT_DYLIB_PATH`.
///
/// ONNX Runtime only accepts one environment per process, so two models share
/// this one. The mutex serializes the first creation; a second caller uses the
/// environment the first one built.
pub(crate) fn environment() -> Result<&'static ort::environment::Environment, CribleError> {
    static ENVIRONMENT: OnceLock<ort::environment::Environment> = OnceLock::new();
    static INIT: Mutex<()> = Mutex::new(());
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(environment);
    }
    let _guard = INIT
        .lock()
        .map_err(|_| internal("the ONNX Runtime environment initializer is poisoned"))?;
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(environment);
    }
    let path = dylib_path()?;
    let builder = ort::init_from(&path).map_err(|error| {
        internal(format!(
            "cannot load ONNX Runtime from {}: {error}",
            path.display()
        ))
    })?;
    // Second barrier of ADR-0128 (decision 3): the binary sets
    // `ORT_DISABLE_TELEMETRY` before any thread, and that variable is the
    // proof. This call is not one, since `ort` issues it after `CreateEnv`;
    // it keeps a loading path that bypasses `main` from sending usage data.
    let environment = builder.with_telemetry(false).build().map_err(|error| {
        internal(format!(
            "cannot build the ONNX Runtime environment from {}: {error}",
            path.display()
        ))
    })?;
    let _ = ENVIRONMENT.set(environment);
    ENVIRONMENT
        .get()
        .ok_or_else(|| internal("the ONNX Runtime environment disappeared after it was built"))
}

/// Reads `ORT_DYLIB_PATH` and checks that it names a file.
fn dylib_path() -> Result<PathBuf, CribleError> {
    let raw = std::env::var("ORT_DYLIB_PATH").map_err(|_| {
        internal(
            "ORT_DYLIB_PATH is not set; it must name the ONNX Runtime dynamic library (see \
             tools/README.md)",
        )
    })?;
    if raw.is_empty() {
        return Err(internal(
            "ORT_DYLIB_PATH is empty; it must name the ONNX Runtime dynamic library (see \
             tools/README.md)",
        ));
    }
    let path = PathBuf::from(raw);
    if !path.is_file() {
        return Err(internal(format!(
            "ORT_DYLIB_PATH names {}, which is not a file",
            path.display()
        )));
    }
    Ok(path)
}

fn invalid(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::InvalidRequest, message)
}

fn internal(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::Internal, message)
}

#[cfg(test)]
mod tests {
    use super::{MAX_BATCH_TEXTS, MAX_BATCH_TOKENS, batches, truncate};

    #[test]
    fn batches_keep_every_position_once() {
        let lengths: Vec<usize> = (0..100).map(|position| (position * 37) % 900 + 1).collect();
        let cut = batches(&lengths, MAX_BATCH_TEXTS);
        let mut seen: Vec<usize> = cut.iter().flatten().copied().collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..100).collect::<Vec<_>>());
        for batch in &cut {
            let longest = batch
                .iter()
                .map(|&position| lengths[position])
                .max()
                .unwrap_or(0);
            assert!(batch.len() <= MAX_BATCH_TEXTS);
            assert!(batch.len() == 1 || batch.len() * longest <= MAX_BATCH_TOKENS);
        }
    }

    #[test]
    fn batches_sort_by_decreasing_length() {
        let cut = batches(&[3, 10, 7, 10], MAX_BATCH_TEXTS);
        assert_eq!(cut, vec![vec![1, 3, 2, 0]]);
    }

    #[test]
    fn batches_bound_the_padded_tokens() {
        // ADR-0166, decision 1: a text of 8 192 tokens leaves with at most one
        // other, and a longer one alone.
        assert_eq!(
            batches(&[8_192, 8_192, 8_192], MAX_BATCH_TEXTS),
            vec![vec![0, 1], vec![2]]
        );
        assert_eq!(
            batches(&[20_000, 5], MAX_BATCH_TEXTS),
            vec![vec![0], vec![1]]
        );
        assert_eq!(batches(&[512; 33], MAX_BATCH_TEXTS).len(), 2);
        assert_eq!(
            batches(&[1_024; 20], MAX_BATCH_TEXTS),
            vec![(0..16).collect::<Vec<_>>(), (16..20).collect()]
        );
        assert!(batches(&[], MAX_BATCH_TEXTS).is_empty());
    }

    #[test]
    fn batches_follow_a_fixed_batch_dimension() {
        // A graph whose batch dimension is fixed to 1 gets one text per call,
        // in the same decreasing order; a fixed size above the bound is capped.
        assert_eq!(batches(&[3, 10, 7], 1), vec![vec![1], vec![2], vec![0]]);
        assert_eq!(
            batches(&[5; 10], 4)
                .iter()
                .map(Vec::len)
                .collect::<Vec<_>>(),
            [4, 4, 2]
        );
        assert_eq!(batches(&[5; 40], 64).len(), 2);
        assert_eq!(batches(&[5; 3], 0).len(), 3);
    }

    #[test]
    fn truncates_ids_and_mask_at_the_limit() {
        let mut ids = vec![101_u32, 1, 2, 3, 4, 102];
        let mut mask = vec![1_u32; 6];
        assert!(
            truncate(&mut ids, &mut mask, 4).expect("a positive limit truncates"),
            "six ids exceed a limit of four"
        );
        assert_eq!(
            ids,
            vec![101, 1, 2, 102],
            "the first ids and the final special token are kept"
        );
        assert_eq!(mask.len(), 4, "the mask follows the ids");
    }

    #[test]
    fn reports_no_truncation_at_or_below_the_limit() {
        let mut ids = vec![101_u32, 1, 102];
        let mut mask = vec![1_u32; 3];
        assert!(
            !truncate(&mut ids, &mut mask, 3).expect("a positive limit is accepted"),
            "three ids fit a limit of three"
        );
        assert_eq!(ids.len(), 3, "an input at the limit is untouched");
    }

    #[test]
    fn refuses_a_zero_limit() {
        let mut ids = vec![101_u32];
        let mut mask = vec![1_u32];
        let error = truncate(&mut ids, &mut mask, 0).expect_err("a zero limit is refused");
        assert!(error.message().contains("max_tokens is zero"));
    }
}
