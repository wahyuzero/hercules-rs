#![forbid(unsafe_code)]
//! Safe-Rust port of the deterministic core of `test-zeus-ai/testzeus-hercules` (`v1.0.1`).
//!
//! Ported from TestZeus Hercules (Copyright (C) TestZeus Inc.) and adapted for
//! 100% safe Rust (2026-11). Licensed under GNU AGPL-3.0-only (see `LICENSE`).
//!
//! Covers pure configuration, sanitization, URL/SSRF guards, JSONPath,
//! intelligence, healing, reporting, and orchestrator modules without
//! `unsafe` code.

pub mod config;
pub mod core;
pub mod healing;
pub mod intelligence;
pub mod prompts;
pub mod utils;
pub mod orchestrator;
pub mod reporting;
pub mod cli_scripts;
