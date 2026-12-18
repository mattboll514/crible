// SPDX-License-Identifier: Apache-2.0

// Test helpers may panic; `allow-panic-in-tests` covers `#[test]` functions
// only, and the checks of this file are helpers.
#![allow(clippy::expect_used, clippy::panic)]

//! The conflict of a batch applied before the startup is found by the job, as
//! in 1.2.0: the submission only remembers the batches of its own process
//! (ADR-0171, decision 3).
//!
//! Each phase runs in a runtime of its own, dropped before the next one opens
//! the same data root, as `live_bytes` and `inv_04_delete_job_after_restart`
//! do: the writer task holds the store until its runtime goes away.
//!
//! ```text
//! cargo test -p crible-server --test batch_conflict_after_restart
//! ```

mod common;

use axum::http::{Method, StatusCode};
use crible_server::http::build_router;
use serde_json::Value;

use common::{ADMIN_SECRET, Instance, index_config, online_batch, post_documents, send};

/// Runs `phase` in a runtime of its own on the data root of `instance`.
fn in_a_fresh_process<F, T>(instance: &Instance, phase: F) -> T
where
    F: FnOnce(axum::Router) -> std::pin::Pin<Box<dyn std::future::Future<Output = T>>>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime is creatable");
    let router = {
        let _entered = runtime.enter();
        build_router(instance.state())
    };
    let value = runtime.block_on(phase(router));
    drop(runtime);
    value
}

#[test]
fn a_conflict_with_a_batch_of_a_previous_process_is_carried_by_the_job() {
    let instance = Instance::new();
    in_a_fresh_process(&instance, |router| {
        Box::pin(async move {
            let (status, body) = send(
                &router,
                Method::POST,
                "/v1/indexes",
                ADMIN_SECRET,
                Some(index_config()),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
            let (status, job) =
                post_documents(&router, online_batch("batch-restart", "premier texte", "1")).await;
            assert_eq!(status, StatusCode::OK, "{job}");
            assert_eq!(job["state"], "succeeded", "{job}");
        })
    });

    let job: Value = in_a_fresh_process(&instance, |router| {
        Box::pin(async move {
            let (status, job) =
                post_documents(&router, online_batch("batch-restart", "autre texte", "2")).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "the new process does not remember the content, so the route queues it: {job}"
            );
            job
        })
    });
    assert_eq!(job["state"], "failed", "{job}");
    assert_eq!(job["error"]["code"], "batch_conflict", "{job}");
}
