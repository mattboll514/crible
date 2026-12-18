// SPDX-License-Identifier: Apache-2.0

// Test helpers may panic; `allow-panic-in-tests` covers `#[test]` functions only.
#![allow(clippy::panic)]

//! Fidelity of the reranker (`RERANKER-ONNX`, ADR-0164, decision 6).
//!
//! `tools/export_reranker.py --pairs` writes `parity.json` beside the exported
//! graph: for each `(query, passage)` pair, the tokens Crible must produce and
//! the score of the reference, `transformers` in fp32 on the CPU. Two checks:
//!
//! - the tokens of [`Prompt::tokens`] are those of the export, pair by pair; it
//!   needs the directory only;
//! - the scores of [`Reranker::score`] on the GPU follow the reference: a
//!   Spearman correlation of at least 0.99 and the same top-1 for every query.
//!   It needs the CUDA image (the `cuda` feature, ONNX Runtime, the plugin and
//!   a GPU).
//!
//! The directory is `data/models/lighton-rerank-pw-0.8b`, or the one named by
//! `CRIBLE_TEST_RERANKER`. Neither CI nor a Mac has it, so both tests are
//! ignored. The published export (`mattboll/lighton-rerank-pw-0.8b-onnx`) does
//! not carry `parity.json`, whose pairs come from the pilot project: the CI job that
//! runs the ignored tests skips the token test by name (ADR-0164, complement of
//! 2026-12-16).

use std::path::PathBuf;

use crible_encode::rerank::Prompt;

fn directory() -> PathBuf {
    let directory = std::env::var_os("CRIBLE_TEST_RERANKER").map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../data/models/lighton-rerank-pw-0.8b")
        },
        PathBuf::from,
    );
    assert!(
        directory.join("parity.json").is_file(),
        "{} has no parity.json; export the reranker with tools/export_reranker.py --pairs",
        directory.display()
    );
    directory
}

struct Pair {
    qid: String,
    query: String,
    passage: String,
    tokens: Vec<u32>,
    #[cfg_attr(not(feature = "cuda"), allow(dead_code))]
    reference: f64,
}

fn pairs() -> Vec<Pair> {
    let raw = std::fs::read_to_string(directory().join("parity.json"))
        .unwrap_or_else(|error| panic!("parity.json is readable: {error}"));
    let parity: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or_else(|error| panic!("parity.json parses: {error}"));
    parity["pairs"]
        .as_array()
        .unwrap_or_else(|| panic!("parity.json holds a list of pairs"))
        .iter()
        .map(|pair| Pair {
            qid: pair["qid"].as_str().unwrap_or_default().to_owned(),
            query: pair["query"].as_str().unwrap_or_default().to_owned(),
            passage: pair["passage"].as_str().unwrap_or_default().to_owned(),
            tokens: pair["tokens"]
                .as_array()
                .unwrap_or_else(|| panic!("each pair has its tokens"))
                .iter()
                .map(|token| u32::try_from(token.as_u64().unwrap_or(u64::MAX)).unwrap_or(u32::MAX))
                .collect(),
            reference: pair["reference_score"].as_f64().unwrap_or(f64::NAN),
        })
        .collect()
}

/// Ranks of `values`, ties at their mean rank.
#[cfg(feature = "cuda")]
fn ranks(values: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..values.len()).collect();
    order.sort_by(|left, right| values[*left].total_cmp(&values[*right]));
    let mut ranks = vec![0.0; values.len()];
    let mut start = 0;
    while start < order.len() {
        let mut end = start;
        while end + 1 < order.len() && values[order[end + 1]] == values[order[start]] {
            end += 1;
        }
        let rank = (start + end) as f64 / 2.0;
        for position in &order[start..=end] {
            ranks[*position] = rank;
        }
        start = end + 1;
    }
    ranks
}

#[cfg(feature = "cuda")]
fn spearman(left: &[f64], right: &[f64]) -> f64 {
    let (left, right) = (ranks(left), ranks(right));
    let count = left.len() as f64;
    let mean = (count - 1.0) / 2.0;
    let covariance: f64 = left
        .iter()
        .zip(&right)
        .map(|(a, b)| (a - mean) * (b - mean))
        .sum();
    let left_spread: f64 = left.iter().map(|a| (a - mean).powi(2)).sum();
    let right_spread: f64 = right.iter().map(|b| (b - mean).powi(2)).sum();
    covariance / (left_spread * right_spread).sqrt()
}

#[test]
#[ignore = "needs an exported reranker with its parity.json; see the module documentation"]
fn the_prompt_produces_the_tokens_of_the_export() {
    let prompt = Prompt::load(directory()).expect("the prompt loads");
    let pairs = pairs();
    assert!(pairs.len() >= 50, "ADR-0164 asks for at least 50 pairs");
    for pair in &pairs {
        let tokens = prompt
            .tokens(&pair.query, &pair.passage)
            .expect("the pair is tokenized");
        assert_eq!(
            tokens, pair.tokens,
            "tokens of a pair of query {}",
            pair.qid
        );
    }
}

#[cfg(feature = "cuda")]
#[test]
#[ignore = "needs the CUDA image, a GPU and an exported reranker; see the module documentation"]
fn the_scores_on_the_gpu_follow_the_reference() {
    use std::collections::BTreeMap;

    use crible_encode::device::DEFAULT_CUDA_MEMORY_KEPT_MIB;
    use crible_encode::{Device, Reranker, select_device};

    select_device(Device::Cuda, DEFAULT_CUDA_MEMORY_KEPT_MIB)
        .expect("the CUDA device is available");
    let reranker = Reranker::load(directory()).expect("the reranker loads");
    let warm = reranker.warm_up().expect("the shapes are warmed");
    eprintln!("warm-up: {warm:?}");
    let pairs = pairs();
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, pair) in pairs.iter().enumerate() {
        groups.entry(pair.qid.as_str()).or_default().push(index);
    }
    let mut scores = vec![f64::NAN; pairs.len()];
    for (qid, rows) in &groups {
        let passages: Vec<&str> = rows
            .iter()
            .map(|&row| pairs[row].passage.as_str())
            .collect();
        let computed = reranker
            .score(&pairs[rows[0]].query, &passages)
            .unwrap_or_else(|error| panic!("query {qid} is reranked: {}", error.message()));
        for (&row, score) in rows.iter().zip(computed) {
            scores[row] = f64::from(score);
        }
    }
    let reference: Vec<f64> = pairs.iter().map(|pair| pair.reference).collect();
    let correlation = spearman(&reference, &scores);
    let worst = reference
        .iter()
        .zip(&scores)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    eprintln!("spearman {correlation:.5}, max abs diff {worst:.4}");
    assert!(correlation >= 0.99, "spearman {correlation} is below 0.99");
    for (qid, rows) in &groups {
        let best = |values: &[f64]| {
            rows.iter()
                .copied()
                .max_by(|left, right| values[*left].total_cmp(&values[*right]))
        };
        assert_eq!(best(&reference), best(&scores), "top-1 of query {qid}");
    }
}
