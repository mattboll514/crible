// SPDX-License-Identifier: Apache-2.0

// Test helpers may panic; `allow-panic-in-tests` covers `#[test]` functions
// only, and the checks of this file are helpers.
#![allow(clippy::expect_used, clippy::panic)]

//! `GET /v1/indexes/{index}/documents`, the paginated list of the documents
//! (ADR-0130, decision 6; ADR-0172), and the `404` of a method a path does not
//! serve, the same for every key (ADR-0172).
//!
//! | Test | Acceptance criterion |
//! |---|---|
//! | `the_list_pages_the_documents_by_doc_id` | `doc_id` ascending, exclusive cursor, `limit`, no text, no passage, no internal id |
//! | `a_removed_document_leaves_the_list` | the list follows the published generation |
//! | `the_parameters_are_checked_before_any_read` | unknown parameter, `limit` outside 1 to 1 000, unknown index |
//! | `every_role_reads_the_list` | role `read`, included by `write` and `admin` |
//! | `a_method_a_path_does_not_serve_is_the_same_404_for_every_key` | ticket 04 of the client project: no `403` for a route that does not exist |
//!
//! ```text
//! cargo test -p crible-server --test routes_documents_list
//! ```

mod common;

use axum::Router;
use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use common::{
    ADMIN_SECRET, DOC_ID, INDEX, READ_SECRET, WRITE_SECRET, assert_no_iid_key, base64_vector,
    deletion_batch, instance_with_alpha, post_documents, send,
};

/// An online batch of one passage per document, for each `(doc_id, numero)`.
fn batch_of(batch_id: &str, documents: &[(&str, &str)]) -> Value {
    let documents: Vec<Value> = documents
        .iter()
        .map(|(doc_id, numero)| {
            json!({
                "doc_id": doc_id,
                "fields": { "numero": numero },
                "passages": [{
                    "text": format!("texte inventé du document {doc_id}"),
                    "fields": { "texte": "contrat" },
                    "vector": base64_vector([0.6, 0.8, 0.0, 0.0])
                }]
            })
        })
        .collect();
    json!({ "batch_id": batch_id, "mode": "upsert", "documents": documents })
}

/// Applies `body` and checks that its job succeeded.
async fn apply(router: &Router, body: Value) {
    let (status, answer) = post_documents(router, body).await;
    assert_eq!(status, StatusCode::OK, "the batch is applied: {answer}");
    assert_eq!(answer["state"], "succeeded", "{answer}");
}

/// Lists the documents with `query` and the `read` key.
async fn list(router: &Router, query: &str) -> (StatusCode, Value) {
    let path = format!("/v1/indexes/{INDEX}/documents{query}");
    send(router, Method::GET, &path, READ_SECRET, None).await
}

/// The `doc_id`s of a `200` page.
fn ids(page: &Value) -> Vec<String> {
    page["documents"]
        .as_array()
        .unwrap_or_else(|| panic!("a page carries `documents`: {page}"))
        .iter()
        .map(|entry| entry["doc_id"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn the_list_pages_the_documents_by_doc_id() {
    let (_instance, _state, router) = instance_with_alpha().await;
    apply(
        &router,
        batch_of(
            "batch-list",
            &[("DOC-3", "3"), (DOC_ID, "1"), ("DOC-2", "2")],
        ),
    )
    .await;

    let (status, page) = list(&router, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(ids(&page), [DOC_ID, "DOC-2", "DOC-3"], "`doc_id` ascending");
    let object = page.as_object().expect("the body is an object");
    assert_eq!(object.len(), 1, "one key, the plural name: {page}");
    for entry in page["documents"].as_array().expect("a list") {
        let keys: Vec<&str> = entry
            .as_object()
            .expect("an entry is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["doc_hash", "doc_id", "fields"], "{entry}");
        assert!(
            entry["doc_hash"]
                .as_str()
                .is_some_and(|hash| !hash.is_empty())
        );
    }
    assert_eq!(page["documents"][1]["fields"], json!({ "numero": "2" }));
    assert!(
        !page.to_string().contains("texte inventé"),
        "no text in the list: {page}"
    );
    assert_no_iid_key("the list of the documents", &page);

    let (_, first) = list(&router, "?limit=2").await;
    assert_eq!(ids(&first), [DOC_ID, "DOC-2"]);
    let (_, second) = list(&router, "?limit=2&after=DOC-2").await;
    assert_eq!(
        ids(&second),
        ["DOC-3"],
        "the cursor is exclusive, the page is short"
    );
    let (_, end) = list(&router, "?after=DOC-3").await;
    assert!(ids(&end).is_empty(), "past the last document: {end}");
}

#[tokio::test]
async fn a_removed_document_leaves_the_list() {
    let (_instance, _state, router) = instance_with_alpha().await;
    apply(
        &router,
        batch_of("batch-two", &[(DOC_ID, "1"), ("DOC-2", "2")]),
    )
    .await;
    apply(&router, deletion_batch("batch-removal")).await;
    let (status, page) = list(&router, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(ids(&page), ["DOC-2"], "the removed document is gone");
}

#[tokio::test]
async fn the_parameters_are_checked_before_any_read() {
    let (_instance, _state, router) = instance_with_alpha().await;
    for query in [
        "?limit=0",
        "?limit=1001",
        "?limit=ten",
        "?cursor=DOC-1",
        "?text=true",
    ] {
        let (status, answer) = list(&router, query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {answer}");
        assert_eq!(
            answer["error"]["code"], "invalid_request",
            "{query}: {answer}"
        );
    }
    let (status, _) = list(&router, "?limit=1000").await;
    assert_eq!(status, StatusCode::OK, "1 000 is the longest page");
    let (status, answer) = send(
        &router,
        Method::GET,
        "/v1/indexes/missing/documents",
        READ_SECRET,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(answer["error"]["code"], "unknown_index", "{answer}");
}

#[tokio::test]
async fn every_role_reads_the_list() {
    let (_instance, _state, router) = instance_with_alpha().await;
    let path = format!("/v1/indexes/{INDEX}/documents");
    for secret in [READ_SECRET, WRITE_SECRET, ADMIN_SECRET] {
        let (status, page) = send(&router, Method::GET, &path, secret, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(ids(&page).is_empty(), "an empty index lists nothing");
    }
    let (status, answer) = send(&router, Method::GET, &path, "not-a-key", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
}

/// The 1.2.0 answered `403` to a `read` key on a method its path did not serve
/// (`GET .../documents`, `GET .../compact`), and `404` to the other keys: the
/// role was asked before the method. Every key now gets the same `404`.
#[tokio::test]
async fn a_method_a_path_does_not_serve_is_the_same_404_for_every_key() {
    let (_instance, _state, router) = instance_with_alpha().await;
    let cases = [
        (Method::GET, format!("/v1/indexes/{INDEX}/batches")),
        (Method::DELETE, format!("/v1/indexes/{INDEX}/documents")),
        (Method::GET, format!("/v1/indexes/{INDEX}/compact")),
        (Method::PUT, format!("/v1/indexes/{INDEX}")),
        (Method::DELETE, "/v1/jobs".to_owned()),
        (Method::POST, "/v1/stats".to_owned()),
    ];
    for (method, path) in cases {
        for secret in [READ_SECRET, WRITE_SECRET, ADMIN_SECRET] {
            let (status, answer) = send(&router, method.clone(), &path, secret, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {answer}");
            assert_eq!(answer["error"]["code"], "not_found", "{answer}");
        }
    }
    // A served method keeps its role.
    let (status, answer) = send(
        &router,
        Method::POST,
        &format!("/v1/indexes/{INDEX}/compact"),
        READ_SECRET,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
}
