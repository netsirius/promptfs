//! # promptfs-server
//!
//! Owns everything the core is not allowed to touch: `git2` bare-repo reads, the `tokio`
//! runtime, the `axum` REST surface, the `moka` cache, webhooks and SSE. It reads bytes out
//! of Git and hands them to `promptfs-core`, which does the rendering.
//!
//! A library as well as a binary so the render handler (task 8) and tests reach the same
//! modules the binary does.

pub mod error;
pub mod git;

#[cfg(test)]
mod fixtures;

pub use error::ServerError;
