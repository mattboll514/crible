// SPDX-License-Identifier: Apache-2.0

//! Reranker of the CUDA image: LightOn-rerank PW exported to ONNX (ADR-0164).
//!
//! The model is a causal decoder (Qwen3.5) that judges one `(query, passage)`
//! pair at a time. Its graph, exported by `tools/export_reranker.py` without the
//! output head, returns the final hidden states; the score of a pair is the dot
//! product of the hidden state of its last real token with the vector
//! `W[Yes] - W[No]` the export writes beside the graph. That is the difference
//! of the two logits the model card reads, without computing the 248 320 others.
//!
//! - The prompt is the chat template of the model card, rendered by the export
//!   into three fixed strings around the query and the passage: Crible
//!   interprets no Jinja template (ADR-0164, decision 3).
//! - The query is cut to [`MAX_QUERY_TOKENS`] tokens and the passage to
//!   [`MAX_PASSAGE_TOKENS`], never the prompt (ADR-0164, decision 5). Both
//!   cuts are reported, and a longer passage may be judged on windows, its
//!   best window giving its score (ADR-0168).
//! - Sequences are padded on the right: the model is causal, so the padding
//!   after the last real token changes none of the states read.
//! - Batches have a fixed set of shapes, all played once at load (ADR-0166):
//!   on the GB10, the first run of a new shape costs 0.5 to 2.8 s, and a batch
//!   above 8 192 tokens left every later shape change slow.
//! - The reranker runs on CUDA only: [`Reranker::load`] refuses the CPU
//!   device (ADR-0164, decision 5).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crible_core::error::{CribleError, ErrorCode};
use half::f16;
use ort::session::{RunOptions, Session};
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};
use serde::Deserialize;
use tokenizers::Tokenizer;

use crate::device::{Device, current_device, new_session};

/// Longest query segment, in tokens (ADR-0164, decision 5).
pub const MAX_QUERY_TOKENS: usize = 128;

/// Longest passage segment, in tokens (ADR-0164, decision 5).
pub const MAX_PASSAGE_TOKENS: usize = 512;

/// Step of the padded lengths: a sequence is padded to the next multiple of
/// it (ADR-0166, decision 2).
pub const LENGTH_STEP: usize = 128;

/// Longest padded sequence. The prompt of LightOn-rerank PW is about 70
/// tokens, so a query of 128 and a passage of 512 stay under it; the load
/// checks it for the prompt of the directory (ADR-0166, decision 2).
pub const MAX_LENGTH: usize = 768;

/// Sizes a batch may have; an incomplete batch is completed with copies of its
/// last row, whose scores are dropped (ADR-0166, decision 2).
pub const BATCH_SIZES: [usize; 5] = [1, 2, 4, 8, 16];

/// Most padded tokens in one batch (ADR-0166, decision 2).
pub const MAX_BATCH_TOKENS: usize = 8_192;

/// Offset between two windows of a long passage, in tokens: 128 tokens of
/// overlap between windows of [`MAX_PASSAGE_TOKENS`] (ADR-0168, decision 3).
pub const WINDOW_STEP: usize = 384;

/// Most windows of one passage (ADR-0168, decision 3): 1 664 tokens.
pub const MAX_WINDOWS: usize = 4;

/// Version of the `model.json` of a reranker directory this module reads.
const FORMAT_VERSION: u32 = 1;

/// The `model.json` of a reranker directory, as `tools/export_reranker.py`
/// writes it (ADR-0164, decision 4).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RerankerConfig {
    /// Version of this layout.
    pub format_version: u32,
    /// Always `reranker`.
    pub kind: String,
    /// Name of the model, the directory name by convention.
    pub name: String,
    /// Hugging Face identifier of the source model.
    pub hf_id: String,
    /// Revision of the source model.
    pub revision: String,
    /// Files of the directory, each with its blake3.
    pub files: RerankerFiles,
    /// The prompt, rendered into fixed strings.
    pub template: Template,
    /// Id of the padding token.
    pub pad_token_id: u32,
    /// Sizes of the symbolic dimensions of the state inputs other than the
    /// batch and the past length, such as `kv_cache_dim`.
    pub dimensions: std::collections::BTreeMap<String, i64>,
    /// Versions and options of the export, for the record.
    pub export: serde_json::Value,
}

/// Files of a reranker directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RerankerFiles {
    /// The ONNX graph.
    pub graph: DeclaredFile,
    /// The external data of the graph, its weights.
    pub graph_data: DeclaredFile,
    /// The tokenizer.
    pub tokenizer: DeclaredFile,
    /// `W[Yes] - W[No]`, fp32 little-endian.
    pub score_vector: DeclaredFile,
}

/// One file of a reranker directory and its digest.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredFile {
    /// Path relative to the directory.
    pub path: String,
    /// `blake3` of the content, in hexadecimal.
    pub blake3: String,
}

/// The prompt around the query and the passage: `prefix`, then a space and
/// the query, then `middle`, then a space and the passage, then `suffix`.
///
/// The spaces belong to the segments, so the tokens of each piece are the
/// tokens the whole string has: the pre-tokenizer of Qwen attaches a space to
/// the word that follows it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    /// Everything before the query.
    pub prefix: String,
    /// Everything between the query and the passage.
    pub middle: String,
    /// Everything after the passage, up to the answer of the model.
    pub suffix: String,
}

/// The tokens of the prompt, and the tokenizer of the segments.
pub struct Prompt {
    tokenizer: Tokenizer,
    prefix: Vec<u32>,
    middle: Vec<u32>,
    suffix: Vec<u32>,
}

impl Prompt {
    /// Reads the prompt of the reranker directory `directory`, without its
    /// graph: the tokenizer, checked against its digest, and the template.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when `model.json` is malformed, or the
    /// tokenizer is missing, does not match its digest or cannot be read.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, CribleError> {
        let directory = directory.as_ref();
        let config = read_config(directory)?;
        let tokenizer = directory.join(&config.files.tokenizer.path);
        crate::model::verify_hash(&tokenizer, &config.files.tokenizer.blake3)?;
        Self::new(&tokenizer, &config.template)
    }

    /// Reads the tokenizer and tokenizes the three fixed strings.
    fn new(tokenizer_path: &Path, template: &Template) -> Result<Self, CribleError> {
        let mut tokenizer = Tokenizer::from_file(tokenizer_path).map_err(|error| {
            invalid(format!(
                "cannot read the tokenizer {}: {error}",
                tokenizer_path.display()
            ))
        })?;
        tokenizer.with_truncation(None).map_err(|error| {
            invalid(format!(
                "cannot clear the truncation of the tokenizer {}: {error}",
                tokenizer_path.display()
            ))
        })?;
        tokenizer.with_padding(None);
        let prefix = ids(&tokenizer, &template.prefix)?;
        let middle = ids(&tokenizer, &template.middle)?;
        let suffix = ids(&tokenizer, &template.suffix)?;
        let longest =
            prefix.len() + middle.len() + suffix.len() + MAX_QUERY_TOKENS + MAX_PASSAGE_TOKENS;
        if longest > MAX_LENGTH {
            return Err(invalid(format!(
                "the prompt of the reranker is {} tokens: with a query of {MAX_QUERY_TOKENS} and \
                 a passage of {MAX_PASSAGE_TOKENS}, a sequence of {longest} would exceed the \
                 {MAX_LENGTH} tokens of the warmed shapes (ADR-0166)",
                prefix.len() + middle.len() + suffix.len()
            )));
        }
        Ok(Self {
            tokenizer,
            prefix,
            middle,
            suffix,
        })
    }

    /// Tokens of one pair: the prompt, the query cut to [`MAX_QUERY_TOKENS`]
    /// and the passage cut to [`MAX_PASSAGE_TOKENS`].
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails.
    pub fn tokens(&self, query: &str, passage: &str) -> Result<Vec<u32>, CribleError> {
        let query = self.query(query)?;
        let passage = ids(&self.tokenizer, &format!(" {passage}"))?;
        let end = passage.len().min(MAX_PASSAGE_TOKENS);
        Ok(self.sequence(&query.tokens, &passage[..end]))
    }

    /// The tokens of the query segment, cut to [`MAX_QUERY_TOKENS`], and
    /// whether the cut dropped its end (ADR-0168, decision 2).
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails.
    pub fn query(&self, query: &str) -> Result<QuerySegment, CribleError> {
        let mut tokens = ids(&self.tokenizer, &format!(" {query}"))?;
        let truncated = tokens.len() > MAX_QUERY_TOKENS;
        tokens.truncate(MAX_QUERY_TOKENS);
        Ok(QuerySegment { tokens, truncated })
    }

    /// The sequences that judge `passage` against `query`: one, the passage
    /// cut to [`MAX_PASSAGE_TOKENS`], or with `windows` one per window of
    /// [`windows`]. `truncated` tells whether no sequence reads the end of the
    /// passage (ADR-0168, decisions 1 and 3).
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails.
    pub fn passage(
        &self,
        query: &QuerySegment,
        passage: &str,
        use_windows: bool,
    ) -> Result<PassageSequences, CribleError> {
        let passage = ids(&self.tokenizer, &format!(" {passage}"))?;
        let (ranges, truncated) = windows(passage.len(), use_windows);
        let sequences = ranges
            .into_iter()
            .map(|range| self.sequence(&query.tokens, &passage[range]))
            .collect();
        Ok(PassageSequences {
            sequences,
            truncated,
        })
    }

    /// The prompt around a query segment and a passage segment.
    fn sequence(&self, query: &[u32], passage: &[u32]) -> Vec<u32> {
        let mut tokens = Vec::with_capacity(
            self.prefix.len() + query.len() + self.middle.len() + passage.len() + self.suffix.len(),
        );
        tokens.extend_from_slice(&self.prefix);
        tokens.extend_from_slice(query);
        tokens.extend_from_slice(&self.middle);
        tokens.extend_from_slice(passage);
        tokens.extend_from_slice(&self.suffix);
        tokens
    }
}

/// The query segment of a reranked request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuerySegment {
    /// Its tokens, at most [`MAX_QUERY_TOKENS`].
    pub tokens: Vec<u32>,
    /// Whether the query had more tokens, so its end was not read.
    pub truncated: bool,
}

/// The sequences that judge one passage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassageSequences {
    /// One sequence per window, at least one.
    pub sequences: Vec<Vec<u32>>,
    /// Whether no sequence reads the end of the passage.
    pub truncated: bool,
}

/// The windows of a passage of `tokens` tokens (ADR-0168, decision 3), and
/// whether they leave its end unread.
///
/// Without `use_windows`, or for a passage of at most [`MAX_PASSAGE_TOKENS`],
/// there is one window, from the start. Otherwise the windows are
/// [`MAX_PASSAGE_TOKENS`] long and start every [`WINDOW_STEP`] tokens, up to
/// the one that reaches the end, and at most [`MAX_WINDOWS`].
#[must_use]
pub fn windows(tokens: usize, use_windows: bool) -> (Vec<std::ops::Range<usize>>, bool) {
    if tokens <= MAX_PASSAGE_TOKENS || !use_windows {
        let first = 0..tokens.min(MAX_PASSAGE_TOKENS);
        return (vec![first], tokens > MAX_PASSAGE_TOKENS);
    }
    let mut ranges = Vec::new();
    let mut start = 0;
    while ranges.len() < MAX_WINDOWS {
        let end = (start + MAX_PASSAGE_TOKENS).min(tokens);
        ranges.push(start..end);
        if end == tokens {
            return (ranges, false);
        }
        start += WINDOW_STEP;
    }
    (ranges, true)
}

/// What the reranker says of a list of passages.
#[derive(Debug, Clone, PartialEq)]
pub struct Judgement {
    /// Score of each passage, in the order of the passages; with windows, the
    /// best score of its windows.
    pub scores: Vec<f32>,
    /// Whether the end of each passage was left unread.
    pub passages_truncated: Vec<bool>,
    /// Whether the end of the query was left unread.
    pub query_truncated: bool,
}

/// Tokens of `text`, without the special tokens of the post-processor: the
/// prompt carries its own.
fn ids(tokenizer: &Tokenizer, text: &str) -> Result<Vec<u32>, CribleError> {
    tokenizer
        .encode(text, false)
        .map(|encoding| encoding.get_ids().to_vec())
        .map_err(|error| invalid(format!("cannot tokenize a reranker input: {error}")))
}

/// One input of the graph that carries a state of the cache, fed with zeros:
/// every batch is a single prefill pass (ADR-0164, decision 5).
#[derive(Debug, Clone)]
struct StateInput {
    name: String,
    element: TensorElementType,
    /// Dimensions, `None` for the batch dimension; the dimension of the past
    /// sequence is 0.
    dims: Vec<Option<i64>>,
}

/// A batch shape: `batch` sequences of `length` tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchShape {
    /// Rows of the batch, one of [`BATCH_SIZES`].
    pub batch: usize,
    /// Padded length, a multiple of [`LENGTH_STEP`] up to [`MAX_LENGTH`].
    pub length: usize,
}

/// The reranker: its configuration, its prompt, its score vector and its
/// session.
pub struct Reranker {
    config: RerankerConfig,
    prompt: Prompt,
    score_vector: Vec<f32>,
    states: Vec<StateInput>,
    session: Mutex<Session>,
}

impl Reranker {
    /// Loads the reranker directory `directory` on the CUDA device.
    ///
    /// Every declared file is hashed and compared to its digest before ONNX
    /// Runtime reads it, as for an encoder.
    ///
    /// # Errors
    ///
    /// - [`ErrorCode::InvalidRequest`] when the device of the process is not
    ///   CUDA, when `model.json` is malformed or of another kind, when a file
    ///   is missing or does not match its digest, or when the graph does not
    ///   have the inputs and the output this module feeds and reads;
    /// - [`ErrorCode::Internal`] for an I/O or ONNX Runtime failure.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, CribleError> {
        let directory = directory.as_ref();
        if current_device() != Device::Cuda {
            return Err(invalid(
                "the reranker runs on CUDA only: it needs [encoder].device = \"cuda\" and the \
                 CUDA image (ADR-0164)",
            ));
        }
        let config = read_config(directory)?;
        let files = &config.files;
        let graph = directory.join(&files.graph.path);
        for file in [
            &files.graph,
            &files.graph_data,
            &files.tokenizer,
            &files.score_vector,
        ] {
            crate::model::verify_hash(&directory.join(&file.path), &file.blake3)?;
        }
        let prompt = Prompt::new(&directory.join(&files.tokenizer.path), &config.template)?;
        let score_vector = read_score_vector(&directory.join(&files.score_vector.path))?;
        let session = new_session(&graph)?;
        let states = state_inputs(&session, &config)?;
        Ok(Self {
            config,
            prompt,
            score_vector,
            states,
            session: Mutex::new(session),
        })
    }

    /// Configuration the reranker was loaded from.
    #[must_use]
    pub fn config(&self) -> &RerankerConfig {
        &self.config
    }

    /// The prompt, to tokenize a pair as [`Reranker::score`] does.
    #[must_use]
    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    /// Scores each passage of `passages` against `query`, in the order of
    /// `passages`. A higher score is a more relevant passage.
    ///
    /// # Errors
    ///
    /// [`ErrorCode::InvalidRequest`] when the tokenizer fails, and
    /// [`ErrorCode::Internal`] when ONNX Runtime fails or returns a shape the
    /// graph does not describe.
    pub fn score(&self, query: &str, passages: &[&str]) -> Result<Vec<f32>, CribleError> {
        self.judge(query, passages, false)
            .map(|judgement| judgement.scores)
    }

    /// Scores each passage of `passages` against `query`, and reports the
    /// cuts (ADR-0168). With `use_windows`, a passage longer than
    /// [`MAX_PASSAGE_TOKENS`] is judged on its [`windows`] and takes the best
    /// score of them.
    ///
    /// # Errors
    ///
    /// The errors of [`Reranker::score`].
    pub fn judge(
        &self,
        query: &str,
        passages: &[&str],
        use_windows: bool,
    ) -> Result<Judgement, CribleError> {
        let query = self.prompt.query(query)?;
        let mut sequences: Vec<Vec<u32>> = Vec::with_capacity(passages.len());
        let mut owners: Vec<usize> = Vec::with_capacity(passages.len());
        let mut passages_truncated = Vec::with_capacity(passages.len());
        for (owner, passage) in passages.iter().enumerate() {
            let judged = self.prompt.passage(&query, passage, use_windows)?;
            passages_truncated.push(judged.truncated);
            owners.extend(std::iter::repeat_n(owner, judged.sequences.len()));
            sequences.extend(judged.sequences);
        }
        let lengths: Vec<usize> = sequences.iter().map(Vec::len).collect();
        let mut scores = vec![f32::NEG_INFINITY; passages.len()];
        for (rows, shape) in plan(&lengths)? {
            let batch: Vec<&[u32]> = rows
                .iter()
                .map(|&position| sequences[position].as_slice())
                .collect();
            let computed = self.run(&batch, shape)?;
            for (&position, score) in rows.iter().zip(computed) {
                let best = &mut scores[owners[position]];
                *best = best.max(score);
            }
        }
        Ok(Judgement {
            scores,
            passages_truncated,
            query_truncated: query.truncated,
        })
    }

    /// Plays every shape of [`warm_shapes`] once, so no request pays the first
    /// run of a shape (ADR-0166, decision 2). Returns its duration.
    ///
    /// # Errors
    ///
    /// The errors of [`Reranker::score`].
    pub fn warm_up(&self) -> Result<Duration, CribleError> {
        let started = Instant::now();
        let filler = self.prompt.tokens("warm up", "warm up")?;
        for shape in warm_shapes() {
            let rows: Vec<&[u32]> = vec![filler.as_slice(); shape.batch];
            self.run(&rows, shape)?;
        }
        Ok(started.elapsed())
    }

    /// Runs one batch of `shape` and returns the scores of its real rows,
    /// the first `sequences.len()`; the remaining rows of `shape.batch` repeat
    /// the last sequence and their scores are dropped.
    fn run(&self, sequences: &[&[u32]], shape: BatchShape) -> Result<Vec<f32>, CribleError> {
        let BatchShape { batch, length } = shape;
        let real = sequences.len();
        let last_row = sequences
            .last()
            .ok_or_else(|| internal("a reranker batch holds no sequence"))?;
        if real > batch || sequences.iter().any(|sequence| sequence.len() > length) {
            return Err(internal(format!(
                "a reranker batch of {real} sequences does not fit the shape {batch} x {length}"
            )));
        }
        let pad = i64::from(self.config.pad_token_id);
        let mut input_ids = Vec::with_capacity(batch * length);
        let mut mask = Vec::with_capacity(batch * length);
        let mut last = Vec::with_capacity(real);
        for row in 0..batch {
            let sequence = sequences.get(row).copied().unwrap_or(last_row);
            input_ids.extend(sequence.iter().map(|&id| i64::from(id)));
            input_ids.extend(std::iter::repeat_n(pad, length - sequence.len()));
            mask.extend(std::iter::repeat_n(1_i64, sequence.len()));
            mask.extend(std::iter::repeat_n(0_i64, length - sequence.len()));
            if row < real {
                last.push(sequence.len().saturating_sub(1));
            }
        }
        // mRoPE: the three rows of `position_ids` are the plain positions for
        // a text-only input.
        let positions: Vec<i64> = (0..3 * batch).flat_map(|_| 0..to_i64(length)).collect();

        let batch_i64 = to_i64(batch);
        let length_i64 = to_i64(length);
        let mut inputs: Vec<(String, DynValue)> = vec![
            (
                "input_ids".to_owned(),
                tensor_i64(vec![batch_i64, length_i64], input_ids)?,
            ),
            (
                "attention_mask".to_owned(),
                tensor_i64(vec![batch_i64, length_i64], mask)?,
            ),
            (
                "position_ids".to_owned(),
                tensor_i64(vec![3, batch_i64, length_i64], positions)?,
            ),
        ];
        for state in &self.states {
            inputs.push((state.name.clone(), zeros(state, batch_i64)?));
        }

        let options = RunOptions::new()
            .map_err(|error| internal(format!("cannot create the run options: {error}")))?
            .with_outputs(ort::session::OutputSelector::no_default().with("hidden_states"));
        let mut session = self.session.lock().map_err(|_| {
            internal(format!(
                "the reranker session of model '{}' is poisoned",
                self.config.name
            ))
        })?;
        let outputs = session
            .run_with_options(inputs, &options)
            .map_err(|error| internal(format!("ONNX Runtime failed to rerank: {error}")))?;
        let output = outputs
            .get("hidden_states")
            .ok_or_else(|| internal("the reranker output 'hidden_states' is missing"))?;
        let (dims, hidden) = output
            .try_extract_tensor::<f16>()
            .map_err(|error| internal(format!("cannot read 'hidden_states': {error}")))?;
        let width = self.score_vector.len();
        let expected = [batch_i64, length_i64, to_i64(width)];
        if dims.iter().copied().collect::<Vec<i64>>() != expected {
            return Err(internal(format!(
                "the reranker returned {:?}, expected {expected:?}",
                &**dims
            )));
        }
        Ok(last
            .iter()
            .enumerate()
            .map(|(row, &position)| {
                let start = (row * length + position) * width;
                hidden[start..start + width]
                    .iter()
                    .zip(&self.score_vector)
                    .map(|(value, weight)| value.to_f32() * weight)
                    .sum()
            })
            .collect())
    }
}

impl std::fmt::Debug for Reranker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Reranker")
            .field("name", &self.config.name)
            .field("hf_id", &self.config.hf_id)
            .field("revision", &self.config.revision)
            .finish_non_exhaustive()
    }
}

/// Padded length of a sequence of `tokens`: the next multiple of
/// [`LENGTH_STEP`], at least one step; `None` above [`MAX_LENGTH`].
#[must_use]
pub fn bucket(tokens: usize) -> Option<usize> {
    let length = tokens.max(1).div_ceil(LENGTH_STEP) * LENGTH_STEP;
    (length <= MAX_LENGTH).then_some(length)
}

/// Largest batch size of [`BATCH_SIZES`] whose padded tokens at `length` stay
/// within [`MAX_BATCH_TOKENS`].
fn largest_batch(length: usize) -> usize {
    BATCH_SIZES
        .iter()
        .copied()
        .filter(|size| size * length <= MAX_BATCH_TOKENS)
        .max()
        .unwrap_or(1)
}

/// Cuts the sequences of `lengths` into batches of the warmed shapes.
///
/// The sequences are sorted by decreasing length, ties in their order. Each
/// batch takes the longest remaining sequence, pads to its bucket, and takes as
/// many sequences as the largest batch allowed at that length; its size is the
/// smallest of [`BATCH_SIZES`] that holds them.
///
/// # Errors
///
/// [`ErrorCode::Internal`] for a sequence longer than [`MAX_LENGTH`], which the
/// truncation and the check of the prompt at load make impossible.
pub fn plan(lengths: &[usize]) -> Result<Vec<(Vec<usize>, BatchShape)>, CribleError> {
    let mut order: Vec<usize> = (0..lengths.len()).collect();
    order.sort_by(|left, right| lengths[*right].cmp(&lengths[*left]));
    let mut batches = Vec::new();
    let mut start = 0;
    while start < order.len() {
        let longest = lengths[order[start]];
        let length = bucket(longest).ok_or_else(|| {
            internal(format!(
                "a reranker sequence of {longest} tokens exceeds the {MAX_LENGTH} tokens of the \
                 warmed shapes"
            ))
        })?;
        let take = largest_batch(length).min(order.len() - start);
        let batch = BATCH_SIZES
            .iter()
            .copied()
            .find(|size| *size >= take)
            .unwrap_or(take);
        batches.push((
            order[start..start + take].to_vec(),
            BatchShape { batch, length },
        ));
        start += take;
    }
    Ok(batches)
}

/// Every shape [`plan`] can produce: the lengths from [`LENGTH_STEP`] to
/// [`MAX_LENGTH`], times the sizes of [`BATCH_SIZES`] within
/// [`MAX_BATCH_TOKENS`] (28 shapes with the values of ADR-0166).
#[must_use]
pub fn warm_shapes() -> Vec<BatchShape> {
    let mut shapes = Vec::new();
    for length in (LENGTH_STEP..=MAX_LENGTH).step_by(LENGTH_STEP) {
        for batch in BATCH_SIZES {
            if batch * length <= MAX_BATCH_TOKENS {
                shapes.push(BatchShape { batch, length });
            }
        }
    }
    shapes
}

/// Reads and checks `<directory>/model.json` of a reranker.
///
/// # Errors
///
/// [`ErrorCode::InvalidRequest`] when the file is missing, malformed, of
/// another kind or of another format version.
pub fn read_config(directory: &Path) -> Result<RerankerConfig, CribleError> {
    let path = directory.join("model.json");
    let raw = fs::read_to_string(&path).map_err(|error| {
        invalid(format!(
            "cannot read the reranker configuration {}: {error}",
            path.display()
        ))
    })?;
    let config: RerankerConfig = serde_json::from_str(&raw).map_err(|error| {
        invalid(format!(
            "invalid reranker configuration {}: {error}",
            path.display()
        ))
    })?;
    if config.kind != "reranker" {
        return Err(invalid(format!(
            "{} is of kind '{}', not 'reranker'",
            path.display(),
            config.kind
        )));
    }
    if config.format_version != FORMAT_VERSION {
        return Err(invalid(format!(
            "{} is of format version {}, this binary reads version {FORMAT_VERSION}",
            path.display(),
            config.format_version
        )));
    }
    Ok(config)
}

/// Reads the score vector, fp32 little-endian.
fn read_score_vector(path: &PathBuf) -> Result<Vec<f32>, CribleError> {
    let bytes = fs::read(path).map_err(|error| {
        internal(format!(
            "cannot read the score vector {}: {error}",
            path.display()
        ))
    })?;
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err(invalid(format!(
            "the score vector {} is {} bytes, not a non-empty list of fp32",
            path.display(),
            bytes.len()
        )));
    }
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect())
}

/// The state inputs of the graph, every input but the three of the text.
fn state_inputs(
    session: &Session,
    config: &RerankerConfig,
) -> Result<Vec<StateInput>, CribleError> {
    let name = config.name.as_str();
    let mut found = [false; 3];
    let mut states = Vec::new();
    for input in session.inputs() {
        match input.name() {
            "input_ids" => found[0] = true,
            "attention_mask" => found[1] = true,
            "position_ids" => found[2] = true,
            other => {
                let ValueType::Tensor {
                    ty,
                    shape,
                    dimension_symbols,
                } = input.dtype()
                else {
                    return Err(invalid(format!(
                        "input '{other}' of the reranker '{name}' is not a tensor"
                    )));
                };
                let dims = shape
                    .iter()
                    .zip(dimension_symbols.iter())
                    .map(|(&size, symbol)| match symbol.as_str() {
                        "batch_size" => Ok(None),
                        "past_sequence_length" => Ok(Some(0)),
                        _ if size >= 0 => Ok(Some(size)),
                        symbol if config.dimensions.contains_key(symbol) => {
                            Ok(config.dimensions.get(symbol).copied())
                        }
                        _ => Err(invalid(format!(
                            "input '{other}' of the reranker '{name}' has the unknown dynamic \
                             dimension '{symbol}'"
                        ))),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if !matches!(ty, TensorElementType::Float16 | TensorElementType::Float32) {
                    return Err(invalid(format!(
                        "input '{other}' of the reranker '{name}' is {ty:?}, expected a float state"
                    )));
                }
                states.push(StateInput {
                    name: other.to_owned(),
                    element: *ty,
                    dims,
                });
            }
        }
    }
    if found.contains(&false) {
        return Err(invalid(format!(
            "the graph of the reranker '{name}' lacks input_ids, attention_mask or position_ids"
        )));
    }
    if !session
        .outputs()
        .iter()
        .any(|output| output.name() == "hidden_states")
    {
        return Err(invalid(format!(
            "the graph of the reranker '{name}' has no output 'hidden_states'"
        )));
    }
    Ok(states)
}

/// A zero tensor for `state`, at `batch` rows.
fn zeros(state: &StateInput, batch: i64) -> Result<DynValue, CribleError> {
    let shape: Vec<i64> = state.dims.iter().map(|dim| dim.unwrap_or(batch)).collect();
    let count = shape
        .iter()
        .map(|&dim| usize::try_from(dim).unwrap_or(0))
        .product::<usize>();
    let value = match state.element {
        TensorElementType::Float16 => {
            Tensor::from_array((shape, vec![f16::ZERO; count])).map(Tensor::into_dyn)
        }
        _ => Tensor::from_array((shape, vec![0.0_f32; count])).map(Tensor::into_dyn),
    };
    value.map_err(|error| internal(format!("cannot build the state '{}': {error}", state.name)))
}

fn tensor_i64(shape: Vec<i64>, values: Vec<i64>) -> Result<DynValue, CribleError> {
    Tensor::from_array((shape, values))
        .map(Tensor::into_dyn)
        .map_err(|error| internal(format!("cannot build a reranker input: {error}")))
}

fn to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn invalid(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::InvalidRequest, message)
}

fn internal(message: impl Into<String>) -> CribleError {
    CribleError::new(ErrorCode::Internal, message)
}

#[cfg(test)]
mod tests {
    use super::{
        BatchShape, MAX_BATCH_TOKENS, MAX_PASSAGE_TOKENS, MAX_WINDOWS, WINDOW_STEP, bucket, plan,
        warm_shapes, windows,
    };
    use std::ops::Range;

    /// One window, spelled without the single-range `vec!` that clippy
    /// reads as a mistyped `vec![0; n]`.
    fn one(range: Range<usize>) -> Vec<Range<usize>> {
        std::iter::once(range).collect()
    }

    #[test]
    fn a_short_passage_has_one_window_and_is_not_truncated() {
        assert_eq!(windows(10, false), (one(0..10), false));
        assert_eq!(windows(10, true), (one(0..10), false));
        assert_eq!(
            windows(MAX_PASSAGE_TOKENS, true),
            (one(0..MAX_PASSAGE_TOKENS), false)
        );
    }

    #[test]
    fn without_windows_a_long_passage_is_cut_and_reported() {
        // ADR-0168, decision 1: the 1.2.0 cut, now reported.
        assert_eq!(
            windows(MAX_PASSAGE_TOKENS + 1, false),
            (one(0..MAX_PASSAGE_TOKENS), true)
        );
    }

    #[test]
    fn windows_overlap_and_reach_the_end() {
        // ADR-0168, decision 3: 512 tokens, every 384, up to the end.
        assert_eq!(windows(600, true), (vec![0..512, 384..600], false));
        assert_eq!(windows(896, true), (vec![0..512, 384..896], false));
        assert_eq!(
            windows(897, true),
            (vec![0..512, 384..896, 768..897], false)
        );
        let longest = WINDOW_STEP * (MAX_WINDOWS - 1) + MAX_PASSAGE_TOKENS;
        let (ranges, truncated) = windows(longest, true);
        assert_eq!(ranges.len(), MAX_WINDOWS);
        assert!(!truncated, "4 windows read 1 664 tokens to the end");
        let (ranges, truncated) = windows(longest + 1, true);
        assert_eq!(ranges.len(), MAX_WINDOWS, "never more than 4 windows");
        assert!(truncated, "the end beyond the fourth window is unread");
        for range in &ranges {
            assert!(range.len() <= MAX_PASSAGE_TOKENS);
        }
    }

    #[test]
    fn lengths_round_up_to_the_step() {
        assert_eq!(bucket(0), Some(128));
        assert_eq!(bucket(1), Some(128));
        assert_eq!(bucket(128), Some(128));
        assert_eq!(bucket(129), Some(256));
        assert_eq!(bucket(768), Some(768));
        assert_eq!(bucket(769), None);
    }

    #[test]
    fn the_warmed_shapes_are_the_28_of_adr_0166() {
        let shapes = warm_shapes();
        assert_eq!(shapes.len(), 28);
        assert!(
            shapes
                .iter()
                .all(|shape| shape.batch * shape.length <= MAX_BATCH_TOKENS)
        );
        assert!(shapes.contains(&BatchShape {
            batch: 16,
            length: 512
        }));
        assert!(!shapes.contains(&BatchShape {
            batch: 16,
            length: 640
        }));
        assert!(shapes.contains(&BatchShape {
            batch: 8,
            length: 768
        }));
    }

    #[test]
    fn every_planned_shape_is_warmed_and_every_sequence_scored_once() {
        let shapes = warm_shapes();
        let lengths: Vec<usize> = (0..100).map(|index| (index * 53) % 760 + 5).collect();
        let batches = plan(&lengths).expect("the lengths fit");
        let mut seen: Vec<usize> = batches.iter().flat_map(|(rows, _)| rows.clone()).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..100).collect::<Vec<_>>());
        for (rows, shape) in &batches {
            assert!(shapes.contains(shape), "{shape:?} is warmed");
            assert!(rows.len() <= shape.batch);
            assert!(rows.iter().all(|&row| lengths[row] <= shape.length));
        }
    }

    #[test]
    fn a_short_list_pads_to_the_next_batch_size() {
        let batches = plan(&[300, 200, 100]).expect("the lengths fit");
        assert_eq!(
            batches,
            vec![(
                vec![0, 1, 2],
                BatchShape {
                    batch: 4,
                    length: 384
                }
            )]
        );
        let batches = plan(&[700; 9]).expect("the lengths fit");
        assert_eq!(batches.len(), 2);
        assert_eq!(
            batches[0].1,
            BatchShape {
                batch: 8,
                length: 768
            }
        );
        assert_eq!(
            batches[1].1,
            BatchShape {
                batch: 1,
                length: 768
            }
        );
        assert!(plan(&[]).expect("an empty list plans").is_empty());
        assert!(plan(&[769]).is_err());
    }
}
