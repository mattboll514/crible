// SPDX-License-Identifier: Apache-2.0

//! The content of the online batches an index applied since the startup
//! (ADR-0171).
//!
//! The conflict of a `batch_id` is decided on the manifest of the batch, which
//! a job writes after the encoding (ADR-0107, decision 3). The submission has
//! no manifest, but it has the content of the request: the writer of an index
//! keeps the digest of the `documents` and `deletions` of every online batch it
//! applied, so the next submission of the same `batch_id` with another content
//! is refused at once, with `409 batch_conflict`. The memory is bounded and
//! never written to disk: after a restart, or past the bound, the conflict is
//! found by the job, as in 1.2.0.

use std::collections::{HashMap, VecDeque};

use crible_core::error::{CribleError, ErrorCode};
use crible_store::online::OnlineDocument;
use serde_json::json;
use sha2::{Digest, Sha256};

/// Online batches whose content an index remembers, the most recent ones
/// (ADR-0171, decision 4).
pub(crate) const RETAINED_BATCHES: usize = 4_096;

/// SHA-256 of the content of an online batch.
pub(crate) type ContentDigest = [u8; 32];

/// The SHA-256 of the canonical JSON of `documents` and `deletions`
/// (ADR-0171, decision 1).
///
/// The `batch_id` and the `mode` are left out: the same content under the
/// same `batch_id` is a replay. The JSON is canonical because the bodies are
/// typed and their free objects are ordered maps: two requests that differ only
/// by the order of their keys have the same digest.
pub(crate) fn content_digest(
    documents: &[OnlineDocument],
    deletions: &[String],
) -> Result<ContentDigest, CribleError> {
    let bytes = serde_json::to_vec(&json!({ "documents": documents, "deletions": deletions }))
        .map_err(|error| {
            CribleError::new(
                ErrorCode::Internal,
                format!("cannot serialise the content of an online batch: {error}"),
            )
        })?;
    Ok(Sha256::digest(&bytes).into())
}

/// The digests of the online batches an index applied, the oldest forgotten
/// first.
#[derive(Debug)]
pub(crate) struct BatchDigests {
    capacity: usize,
    order: VecDeque<String>,
    digests: HashMap<String, ContentDigest>,
}

impl Default for BatchDigests {
    fn default() -> Self {
        Self::with_capacity(RETAINED_BATCHES)
    }
}

impl BatchDigests {
    /// Remembers at most `capacity` batches.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::new(),
            digests: HashMap::new(),
        }
    }

    /// Records that `batch_id` was applied with `digest`.
    ///
    /// A replay keeps the place of the first application; past the capacity,
    /// the oldest batch is forgotten.
    pub(crate) fn remember(&mut self, batch_id: &str, digest: ContentDigest) {
        if self.digests.insert(batch_id.to_owned(), digest).is_some() {
            return;
        }
        self.order.push_back(batch_id.to_owned());
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.digests.remove(&oldest);
            }
        }
    }

    /// True when `batch_id` was applied with another content than `digest`.
    pub(crate) fn conflicts(&self, batch_id: &str, digest: &ContentDigest) -> bool {
        self.digests
            .get(batch_id)
            .is_some_and(|applied| applied != digest)
    }
}

/// The `409 batch_conflict` of a submission (ADR-0171, decision 2).
pub(crate) fn conflict(batch_id: &str) -> CribleError {
    CribleError::new(
        ErrorCode::BatchConflict,
        format!(
            "batch '{batch_id}' was already applied by this instance with another content; \
             replaying an applied batch_id requires the same documents and deletions"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{BatchDigests, content_digest};
    use crible_store::online::OnlineDocument;
    use serde_json::json;

    fn documents(value: serde_json::Value) -> Vec<OnlineDocument> {
        serde_json::from_value(value).expect("the documents are valid")
    }

    #[test]
    fn the_digest_ignores_the_order_of_the_keys_and_sees_the_content() {
        let first = documents(json!([{
            "doc_id": "D", "fields": { "a": 1, "b": 2 }, "passages": [{ "text": "t" }]
        }]));
        let reordered = documents(json!([{
            "passages": [{ "text": "t" }], "fields": { "b": 2, "a": 1 }, "doc_id": "D"
        }]));
        let other = documents(json!([{
            "doc_id": "D", "fields": { "a": 1, "b": 3 }, "passages": [{ "text": "t" }]
        }]));
        let digest = |documents: &[OnlineDocument], deletions: &[String]| {
            content_digest(documents, deletions).expect("the digest is computed")
        };
        assert_eq!(digest(&first, &[]), digest(&reordered, &[]));
        assert_ne!(digest(&first, &[]), digest(&other, &[]));
        assert_ne!(digest(&first, &[]), digest(&first, &["E".to_owned()]));
    }

    #[test]
    fn a_batch_conflicts_only_with_another_content_and_is_forgotten_past_the_capacity() {
        let mut digests = BatchDigests::with_capacity(2);
        digests.remember("a", [1; 32]);
        assert!(digests.conflicts("a", &[2; 32]), "another content");
        assert!(
            !digests.conflicts("a", &[1; 32]),
            "the same content replays"
        );
        assert!(!digests.conflicts("unknown", &[2; 32]), "an unknown batch");
        digests.remember("a", [1; 32]);
        digests.remember("b", [1; 32]);
        digests.remember("c", [1; 32]);
        assert!(
            !digests.conflicts("a", &[2; 32]),
            "the oldest is forgotten past the capacity"
        );
        assert!(digests.conflicts("b", &[2; 32]));
        assert!(digests.conflicts("c", &[2; 32]));
    }
}
