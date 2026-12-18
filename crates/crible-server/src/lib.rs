// SPDX-License-Identifier: Apache-2.0

//! HTTP server for the Crible engine.
//!
//! References: `docs/05-api.md` (conventions), `docs/06-observabilite.md`
//! ("Santé et logs"), `docs/07-stack-et-deploiement.md` ("Configuration de
//! l'instance", "Docker"), and ADR-0096 to ADR-0099.
//!
//! This crate carries the skeleton of the server: the instance configuration
//! with its `CRIBLE_*` overrides ([`config`]), the startup that loads the
//! models and opens the indexes for writing with their recovery ([`state`]),
//! the probes and the request identifier ([`http`]), the API keys and their
//! roles ([`auth`]), the JSON journal ([`logging`]) and the lifecycle with its
//! bounded drainage ([`lifecycle`]).
//!
//! The `/v1` routes, the general error conversion and the write jobs arrive
//! with the tasks that create them; this crate only provides the state, the
//! router they mount on and the middleware they wrap their routes with.

pub mod analytics;
pub mod auth;
// Test barriers of the `failpoints` build only: they hold a job at a precise
// point while a test reads the instance (ADR-0107, decisions 5 and 6).
#[cfg(feature = "failpoints")]
mod barriers;
// The attach of a write job, holding it at the test barriers when they are
// armed (ADR-0113, decision 3).
mod attach_job;
mod batch_digests;
mod batches;
pub mod config;
mod debug;
// The debug journal: the bounded queue of its writer and the payload of a
// recorded request (ADR-0121, ADR-0122).
pub mod debug_journal;
mod documents;
mod error;
// The facets route of ADR-0154: the frequent values and the two counts of a
// filtered pool.
mod facets;
pub mod http;
mod indexes;
pub mod jobs;
pub mod lifecycle;
pub mod limits;
pub mod logging;
mod maintenance;
// The `memory` journal line: the memory of the process and of its cgroup v2,
// under Linux only (ADR-0151, `docs/06-observabilite.md`).
mod memory;
// The warning of the startup when the data root is shared from the host: a
// memory map there is slow (`docs/07`, "Docker", volumes).
mod mounts;
// The OpenAPI specification, generated from the annotations of the routes and
// served by `GET /openapi.json` and `GET /docs` (ADR-0015, ADR-0111).
pub mod openapi;
mod rerank;
mod search;
mod search_multi;
pub mod state;
// The in-memory journal sink of the unit tests, shared by the test modules of
// `trim` and of `jobs`; a test build only.
#[cfg(test)]
mod test_sink;
// The trim of the allocator at the end of a job and its `trim` line, under
// Linux glibc only (ADR-0160).
mod trim;
// Test double of the query encoder, `failpoints` build only: it proves that a
// multi-index request encodes once (ADR-0110, decision 11).
#[cfg(feature = "failpoints")]
mod test_encoding;

pub use auth::{Auth, Client, guard};
pub use config::Config;
pub use debug::{TIMING_KEYS, round_ms};
pub use http::{REQUEST_ID_HEADER, RequestId, accepted, build_router};
pub use lifecycle::{Phase, Shutdown, StopReason, run_server, serve, serve_blocking, serve_bound};
pub use logging::{DEFAULT_FILTER, effective_filter, init_logging, log_subscriber};
pub use state::{AppState, IndexHandle, Loaded};
