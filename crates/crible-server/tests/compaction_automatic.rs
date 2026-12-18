// SPDX-License-Identifier: Apache-2.0

// Test helpers may panic; `allow-panic-in-tests` covers `#[test]` functions
// only, and the checks of this file are helpers.
#![allow(clippy::expect_used, clippy::panic)]

//! Automatic compaction (`docs/02-architecture.md`, compaction; ticket 01 of
//! the client project for 1.2.1): a write job that leaves the dead ratio at or above
//! `compaction.dead_ratio` queues a `compact` job itself.
//!
//! | Test | Acceptance criterion |
//! |---|---|
//! | `a_write_that_reaches_the_threshold_queues_a_compaction` | `compact` job queued, 0 dead passage and 1 segment after it |
//! | `a_write_below_the_threshold_queues_nothing` | no `compact` job under the threshold |
//! | `a_threshold_above_one_turns_the_automatic_compaction_off` | `dead_ratio` > 1 is never reached |
//!
//! ```text
//! cargo test -p crible-server --test compaction_automatic
//! ```

mod common;

use std::sync::Arc;

use axum::Router;
use axum::http::{Method, StatusCode};
use crible_server::AppState;
use serde_json::{Value, json};

use common::{
    ADMIN_SECRET, INDEX, READ_SECRET, WRITE_SECRET, base64_vector, instance_with_alpha,
    online_batch, post_documents, send, terminal_job,
};

/// The `compact` jobs of the index, newest first.
async fn compact_jobs(router: &Router) -> Vec<Value> {
    let path = format!("/v1/jobs?index={INDEX}");
    let (status, body) = send(router, Method::GET, &path, WRITE_SECRET, None).await;
    assert_eq!(status, StatusCode::OK, "the jobs are listed: {body}");
    body["jobs"]
        .as_array()
        .expect("the list carries jobs")
        .iter()
        .filter(|job| job["kind"] == "compact")
        .cloned()
        .collect()
}

/// The published state of the index.
async fn index_state(router: &Router) -> Value {
    let path = format!("/v1/indexes/{INDEX}");
    let (status, body) = send(router, Method::GET, &path, READ_SECRET, None).await;
    assert_eq!(status, StatusCode::OK, "the index is readable: {body}");
    body["state"].clone()
}

/// Applies an online batch and asserts that its job succeeded.
async fn applied(router: &Router, state: &Arc<AppState>, body: Value) {
    let (status, accepted) = post_documents(router, body).await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let job = terminal_job(router, state, &accepted).await;
    assert_eq!(job["state"], "succeeded", "{job}");
}

/// A batch of `documents` new documents of one passage each.
fn new_documents(batch_id: &str, documents: usize) -> Value {
    let documents: Vec<Value> = (0..documents)
        .map(|number| {
            json!({
                "doc_id": format!("OTHER-{number}"),
                "fields": { "numero": format!("{number}") },
                "passages": [{
                    "text": format!("un texte inventé numéro {number}"),
                    "fields": { "texte": "autre" },
                    "vector": base64_vector([0.0, 0.6, 0.8, 0.0])
                }]
            })
        })
        .collect();
    json!({ "batch_id": batch_id, "mode": "upsert", "documents": documents })
}

/// Waits for the compaction the writer queued and returns its terminal body.
async fn queued_compaction(router: &Router, state: &Arc<AppState>) -> Value {
    let jobs = compact_jobs(router).await;
    assert_eq!(jobs.len(), 1, "exactly one compaction is queued: {jobs:?}");
    terminal_job(router, state, &jobs[0]).await
}

#[tokio::test]
async fn a_write_that_reaches_the_threshold_queues_a_compaction() {
    let (_instance, state, router) = instance_with_alpha().await;
    applied(
        &router,
        &state,
        online_batch("batch-first", "une première version", "1"),
    )
    .await;
    assert!(
        compact_jobs(&router).await.is_empty(),
        "no dead passage yet"
    );

    // The same document again, with another text: its first passage dies,
    // 1 dead out of 2, above the 0.1 of the fixture.
    applied(
        &router,
        &state,
        online_batch("batch-second", "une seconde version", "1"),
    )
    .await;
    let compaction = queued_compaction(&router, &state).await;
    assert_eq!(compaction["state"], "succeeded", "{compaction}");
    assert_eq!(
        compaction["result"]["report"]["removed_passages"], 1,
        "{compaction}"
    );

    let index = index_state(&router).await;
    assert_eq!(index["dead_passages"], 0, "{index}");
    assert_eq!(index["live_passages"], 1, "{index}");
    assert_eq!(index["segments"], 1, "{index}");

    // The compaction queued no other one.
    assert_eq!(compact_jobs(&router).await.len(), 1);
}

#[tokio::test]
async fn a_write_below_the_threshold_queues_nothing() {
    let (_instance, state, router) = instance_with_alpha().await;
    applied(&router, &state, new_documents("batch-many", 20)).await;
    applied(
        &router,
        &state,
        online_batch("batch-first", "une première version", "1"),
    )
    .await;
    // 1 dead out of 22: 0.045, under the 0.1 of the fixture.
    applied(
        &router,
        &state,
        online_batch("batch-second", "une seconde version", "1"),
    )
    .await;
    let index = index_state(&router).await;
    assert_eq!(index["dead_passages"], 1, "{index}");
    assert!(compact_jobs(&router).await.is_empty());
}

#[tokio::test]
async fn a_threshold_above_one_turns_the_automatic_compaction_off() {
    let (_instance, state, router) = instance_with_alpha().await;
    let path = format!("/v1/indexes/{INDEX}?wait=true");
    let (status, patched) = send(
        &router,
        Method::PATCH,
        &path,
        ADMIN_SECRET,
        Some(json!({ "compaction": { "dead_ratio": 2.0 } })),
    )
    .await;
    assert!(status.is_success(), "{patched}");
    terminal_job(&router, &state, &patched).await;

    applied(
        &router,
        &state,
        online_batch("batch-first", "une première version", "1"),
    )
    .await;
    applied(
        &router,
        &state,
        online_batch("batch-second", "une seconde version", "1"),
    )
    .await;
    let index = index_state(&router).await;
    assert_eq!(index["dead_passages"], 1, "{index}");
    assert!(compact_jobs(&router).await.is_empty());
}
