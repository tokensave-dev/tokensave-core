//! # tokensave-core
//!
//! The code intelligence engine behind [TokenSave](https://github.com/aovestdipaperino/tokensave):
//! tree-sitter extraction for 50+ languages, cross-file reference resolution,
//! a libSQL code graph, incremental sync, graph algorithms and AI-ready
//! context assembly. It has no dependency on the `tokensave` CLI, the MCP
//! server or any agent integration; those consume this crate.
//!
//! ## Entry points
//!
//! - [`tokensave::TokenSave`]: the engine handle for one project (open/init,
//!   index, sync, search, graph queries, context). Its query methods take
//!   `&self`; hold one handle per project and share it (by reference or
//!   `Arc`) across concurrent requests.
//! - [`config`]: project configuration (`.tokensave/config.json`) and state
//!   directory layout; [`user_config`]: machine settings (`~/.tokensave`).
//! - [`db`], [`graph`], [`context`], [`resolution`], [`extraction`]: the
//!   layers underneath, public for advanced consumers.
//! - [`host`]: host identity. Call [`host::set_version`] once at startup.
//! - [`branch`], [`worktree`]: multi-branch indexes and worktree detection.
//!
//! ## Stability
//!
//! The API mirrors the modules extracted from the CLI and is not yet stable.
//! See `docs/API.md` for the supported surface.

#![deny(clippy::all)]
#![warn(clippy::pedantic)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::missing_errors_doc)]
#![allow(clippy::missing_panics_doc)]
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_sign_loss)]
#![allow(clippy::cast_precision_loss)]
#![allow(clippy::cast_possible_wrap)]
#![allow(clippy::too_many_lines)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::struct_excessive_bools)]
#![allow(clippy::similar_names)]
#![allow(clippy::wildcard_imports)]

pub mod blame_engine;
pub mod branch;
pub mod branch_meta;
pub mod cancel;
pub mod config;
pub mod context;
pub mod cpu;
pub mod db;
pub mod db_integrity;
#[doc(hidden)]
pub mod debug_log;
pub mod derive_table;
pub mod diagnose;
pub mod diagnostics;
pub mod docs;
pub mod dotnet;
pub mod edge_audit;
pub mod errors;
pub mod extraction;
pub mod extraction_worker;
pub mod global_benchmark;
pub mod go_import;
pub mod graph;
pub mod grep_annotate;
pub mod hardware;
pub mod host;
pub mod integrity;
pub mod issues;
pub mod language_detection;
pub mod memory;
pub mod memstats;
pub mod profile;
pub mod project_manifest;
pub mod quality_diff;
pub mod redundancy;
pub mod resolution;
pub mod runtime_telemetry;
pub mod search_fallback;
pub mod servers;
pub mod state_dir;
pub mod sync;
pub mod text;
pub mod tokensave;
pub mod types;
pub mod user_config;
pub mod verify;
pub mod worktree;

/// Experimental Graphify file interchange.
pub mod graphify;
/// Open Knowledge Format (OKF) bundle validation and export (#858).
pub mod okf;
/// Experimental, read-only SCIP index comparison (#1100).
pub mod scip;
