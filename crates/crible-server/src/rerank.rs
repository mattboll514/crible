// SPDX-License-Identifier: Apache-2.0

//! The `rerank` member of the two search routes (ADR-0165).
//!
//! A reranked search is a post-processing of the answer: the route runs the
//! requested search with `rerank.candidates` in place of `k`, the reranker
//! scores the stored text of every result, and the route keeps the first `k`
//! units in the order of those scores.
//!
//! - A **unit** is what `k` counts: a passage, or under `group_by` a document
//!   with its rendered passages. A document takes the best score of its
//!   passages, and its passages stay together, in the order of their scores.
//! - Ties keep the order of the search: the sorts are stable.
//! - `score` and `score_type` keep the score of the search; the reranker's
//!   score is the `rerank_score` member, and `rank_before_rerank` in
//!   `debug.per_result` is the rank of the unit in the search, from 1.
//!
//! The reordering is pure, so the semantics are tested without a GPU; only
//! [`score`] calls the reranker.

use std::sync::Arc;

use crible_core::error::CribleError;
use crible_encode::Reranker;
use crible_encode::rerank::Judgement;
use crible_search::pipeline::RankedHit;

use crate::error;

/// Largest `rerank.candidates` (ADR-0165, decision 1).
pub(crate) const MAX_CANDIDATES: usize = 200;

/// The `rerank` member of a request, parsed: `candidates`, and `windows`
/// (ADR-0165, decision 1; ADR-0168, decision 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RerankRequest {
    pub(crate) candidates: usize,
    pub(crate) windows: bool,
}

/// A reranked request, validated: the reranker, the text it judges, the
/// number of candidates the search returns to it, and whether long passages
/// are judged on windows.
#[derive(Clone)]
pub(crate) struct RerankPlan {
    pub(crate) reranker: Arc<Reranker>,
    pub(crate) query: String,
    pub(crate) candidates: usize,
    pub(crate) windows: bool,
}

impl RerankPlan {
    /// Validates the `rerank` of a request against the reranker of the
    /// instance (ADR-0165, decision 5).
    pub(crate) fn check(
        request: Option<RerankRequest>,
        reranker: Option<Arc<Reranker>>,
        query: Option<&str>,
        k: usize,
    ) -> Result<Option<Self>, CribleError> {
        let windows = request.is_some_and(|request| request.windows);
        let candidates = request.map(|request| request.candidates);
        let Some(candidates) = validate(candidates, reranker.is_some(), query, k)? else {
            return Ok(None);
        };
        match (reranker, query) {
            (Some(reranker), Some(query)) => Ok(Some(Self {
                reranker,
                query: query.to_owned(),
                candidates,
                windows,
            })),
            _ => Err(error::internal(
                "a validated rerank lost its reranker or its query",
            )),
        }
    }
}

/// The refusals of `rerank`, in the order of ADR-0165, decision 5: the
/// reranker of the instance, the query, then `N >= k`.
fn validate(
    candidates: Option<usize>,
    available: bool,
    query: Option<&str>,
    k: usize,
) -> Result<Option<usize>, CribleError> {
    let Some(candidates) = candidates else {
        return Ok(None);
    };
    if !available {
        return Err(error::reranker_unavailable());
    }
    if query.is_none() {
        return Err(error::rerank_needs_query());
    }
    if candidates < k {
        return Err(error::rerank_candidates_below_k(candidates, k));
    }
    Ok(Some(candidates))
}

/// The new order of the entries of an answer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Reordered {
    /// Positions of the entries in the input, in their new order; the units
    /// after the first `k` are dropped.
    pub(crate) order: Vec<usize>,
    /// Score of the reranker of each kept entry, aligned with `order`.
    pub(crate) scores: Vec<f32>,
    /// Rank of the unit of each kept entry in the search, from 1, aligned
    /// with `order`.
    pub(crate) ranks_before: Vec<u32>,
    /// Whether the reranker left the end of each kept entry unread, aligned
    /// with `order` (ADR-0168, decision 1).
    pub(crate) truncated: Vec<bool>,
    /// Whether the reranker left the end of the query unread (ADR-0168,
    /// decision 2).
    pub(crate) query_truncated: bool,
}

/// Cuts the entries into units: one per entry, or, `by_document`, one per run
/// of consecutive entries of the same `unit_keys`, which is how the pipeline
/// and the fusion between indexes write a document's passages.
pub(crate) fn units(unit_keys: &[String], by_document: bool) -> Vec<Vec<usize>> {
    let mut units: Vec<Vec<usize>> = Vec::new();
    for (position, key) in unit_keys.iter().enumerate() {
        match units.last_mut() {
            Some(unit) if by_document && unit_keys[unit[0]] == *key => unit.push(position),
            _ => units.push(vec![position]),
        }
    }
    units
}

/// Judges the texts against the query of `plan`: one score and one cut per
/// text, and the cut of the query (ADR-0168).
pub(crate) fn score(plan: &RerankPlan, texts: &[&str]) -> Result<Judgement, CribleError> {
    let judgement = plan.reranker.judge(&plan.query, texts, plan.windows)?;
    if judgement.scores.len() != texts.len() || judgement.passages_truncated.len() != texts.len() {
        return Err(error::internal(format!(
            "the reranker returned {} scores for {} passages",
            judgement.scores.len(),
            texts.len()
        )));
    }
    Ok(judgement)
}

/// Reorders the units by the judgement of their entries, as [`reorder`], and
/// carries the cuts of the kept entries and of the query.
pub(crate) fn reorder_judged(judgement: &Judgement, units: &[Vec<usize>], k: usize) -> Reordered {
    let mut reordered = reorder(&judgement.scores, units, k);
    reordered.truncated = reordered
        .order
        .iter()
        .map(|&entry| {
            judgement
                .passages_truncated
                .get(entry)
                .copied()
                .unwrap_or(false)
        })
        .collect();
    reordered.query_truncated = judgement.query_truncated;
    reordered
}

/// Reorders the units by the scores of their entries and keeps the first `k`.
///
/// `scores[i]` is the score of entry `i`. A unit takes the best score of its
/// entries, and its entries are sorted by score; both sorts are stable, so a
/// tie keeps the order of the search.
pub(crate) fn reorder(scores: &[f32], units: &[Vec<usize>], k: usize) -> Reordered {
    let mut ranked: Vec<(usize, f32, Vec<usize>)> = units
        .iter()
        .enumerate()
        .map(|(rank, entries)| {
            let mut entries = entries.clone();
            entries.sort_by(|left, right| scores[*right].total_cmp(&scores[*left]));
            let best = entries
                .first()
                .map_or(f32::NEG_INFINITY, |&entry| scores[entry]);
            (rank, best, entries)
        })
        .collect();
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));
    ranked.truncate(k);
    let mut reordered = Reordered {
        order: Vec::new(),
        scores: Vec::new(),
        ranks_before: Vec::new(),
        truncated: Vec::new(),
        query_truncated: false,
    };
    for (rank, _, entries) in ranked {
        let rank = u32::try_from(rank + 1).unwrap_or(u32::MAX);
        for entry in entries {
            reordered.order.push(entry);
            reordered.scores.push(scores[entry]);
            reordered.ranks_before.push(rank);
        }
    }
    reordered
}

/// Moves the items of `items` into the order of `reordered`, dropping the
/// others.
pub(crate) fn apply<T>(items: Vec<T>, reordered: &Reordered) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    reordered
        .order
        .iter()
        .filter_map(|&position| slots.get_mut(position).and_then(Option::take))
        .collect()
}

/// Reranks the final list of one index in place and keeps the first `k`
/// units; the passages of a document are consecutive in that list.
pub(crate) fn rerank_hits(
    plan: &RerankPlan,
    hits: &mut Vec<RankedHit>,
    by_document: bool,
    k: usize,
) -> Result<Reordered, CribleError> {
    let texts: Vec<&str> = hits.iter().map(|hit| hit.hit.text.as_str()).collect();
    let judgement = score(plan, &texts)?;
    let keys: Vec<String> = hits.iter().map(|hit| hit.hit.doc_id.clone()).collect();
    let reordered = reorder_judged(&judgement, &units(&keys, by_document), k);
    *hits = apply(std::mem::take(hits), &reordered);
    Ok(reordered)
}

/// Adds `rerank_score` and `rerank_truncated` to each rendered result, in
/// the order of `reordered` (ADR-0165, decision 4; ADR-0168, decision 1).
pub(crate) fn annotate(results: &mut [serde_json::Value], reordered: &Reordered) {
    for (position, result) in results.iter_mut().enumerate() {
        let (Some(object), Some(score)) = (result.as_object_mut(), reordered.scores.get(position))
        else {
            continue;
        };
        object.insert(
            "rerank_score".to_owned(),
            serde_json::json!(f64::from(*score)),
        );
        object.insert(
            "rerank_truncated".to_owned(),
            serde_json::json!(reordered.truncated.get(position).copied().unwrap_or(false)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{Reordered, annotate, apply, reorder, reorder_judged, units, validate};
    use crible_core::error::ErrorReason;
    use crible_encode::rerank::Judgement;

    #[test]
    fn the_refusals_come_in_the_order_of_the_adr() {
        assert_eq!(validate(None, false, None, 10).ok(), Some(None));
        let reason = |result: Result<Option<usize>, crible_core::error::CribleError>| {
            result
                .err()
                .and_then(|failure| failure.reason().zip(failure.path().map(str::to_owned)))
        };
        assert_eq!(
            reason(validate(Some(5), false, None, 10)),
            Some((ErrorReason::RerankerUnavailable, "$.rerank".to_owned()))
        );
        assert_eq!(
            reason(validate(Some(50), true, None, 10)),
            Some((ErrorReason::RerankNeedsQuery, "$.query".to_owned()))
        );
        assert_eq!(
            reason(validate(Some(5), true, Some("q"), 10)),
            Some((
                ErrorReason::RerankCandidatesBelowK,
                "$.rerank.candidates".to_owned()
            ))
        );
        assert_eq!(validate(Some(10), true, Some("q"), 10).ok(), Some(Some(10)));
    }

    fn keys(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn passages_are_their_own_units_without_group_by() {
        let cut = units(&keys(&["a", "a", "b"]), false);
        assert_eq!(cut, vec![vec![0], vec![1], vec![2]]);
        let cut = units(&keys(&["a", "a", "b", "a"]), true);
        assert_eq!(cut, vec![vec![0, 1], vec![2], vec![3]]);
    }

    #[test]
    fn passages_follow_their_scores_and_k_truncates() {
        let reordered = reorder(&[0.1, 0.9, 0.5], &[vec![0], vec![1], vec![2]], 2);
        assert_eq!(
            reordered,
            Reordered {
                order: vec![1, 2],
                scores: vec![0.9, 0.5],
                ranks_before: vec![2, 3],
                truncated: Vec::new(),
                query_truncated: false,
            }
        );
    }

    #[test]
    fn a_document_takes_its_best_passage_and_keeps_them_together() {
        // Document A (entries 0, 1) and document B (entry 2): A's second
        // passage is the best of all, so A leads with it.
        let reordered = reorder(&[0.2, 3.0, 1.0], &[vec![0, 1], vec![2]], 2);
        assert_eq!(reordered.order, vec![1, 0, 2]);
        assert_eq!(reordered.ranks_before, vec![1, 1, 2]);
    }

    #[test]
    fn ties_keep_the_order_of_the_search() {
        let reordered = reorder(&[1.0, 1.0, 1.0], &[vec![0], vec![1], vec![2]], 3);
        assert_eq!(reordered.order, vec![0, 1, 2]);
    }

    #[test]
    fn the_cuts_follow_the_kept_entries() {
        // ADR-0168: the cut of each entry follows it into the new order, and
        // the cut of the query is carried once.
        let judgement = Judgement {
            scores: vec![0.1, 0.9, 0.5],
            passages_truncated: vec![false, true, false],
            query_truncated: true,
        };
        let reordered = reorder_judged(&judgement, &[vec![0], vec![1], vec![2]], 2);
        assert_eq!(reordered.order, vec![1, 2]);
        assert_eq!(reordered.truncated, vec![true, false]);
        assert!(reordered.query_truncated);

        let mut results = vec![
            serde_json::json!({"id": "b"}),
            serde_json::json!({"id": "c"}),
        ];
        annotate(&mut results, &reordered);
        assert_eq!(results[0]["rerank_truncated"], true);
        assert_eq!(results[1]["rerank_truncated"], false);
        assert_eq!(
            results[0]["rerank_score"],
            serde_json::json!(f64::from(0.9_f32))
        );
    }

    #[test]
    fn apply_moves_the_items_into_the_new_order() {
        let reordered = reorder(&[0.1, 0.9, 0.5], &[vec![0], vec![1], vec![2]], 2);
        assert_eq!(apply(vec!["a", "b", "c"], &reordered), vec!["b", "c"]);
    }
}
