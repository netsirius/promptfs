//! # promptfs-core
//!
//! Everything that turns a prompt *file* into the string sent to a model, and nothing else.
//! The server, the `pyo3` wheel and the wasm Studio preview link this same code, which is what
//! makes "what Studio shows is what your app sends" structural instead of tested.
//!
//! Consequences, all load-bearing (`AGENTS.md`, invariants 3, 6 and 8):
//!
//! - **No I/O.** Reading a bundle, a snapshot or a Git blob belongs to the caller.
//! - **No async runtime, no blocking.** Every function here is synchronous and pure.
//! - **No `git2`.** ~3 MB plus a system dependency inside a wheel, for code that never opens a
//!   repository.
//! - **The minijinja `Environment` is built here, once**, autoescape explicitly off.

pub mod bundle;
pub mod compile;
pub mod deployments;
pub mod error;
pub mod include;
pub mod knowledge;
pub mod message;
pub mod meta;
pub mod parse;
pub mod route;
pub mod telemetry;

#[cfg(test)]
mod fixtures;

pub use bundle::{
    BUNDLE_FORMAT, Bundle, BundlePrompt, BundleRule, BundleTarget, ControlCommit, LoadedBundle,
    Resolved, SourceAt, SourceReader, build_bundle, prompt_path,
};
pub use compile::{CompiledPrompt, Dependency};
pub use deployments::{DEPLOYMENTS_PATH, Deployments, DeploymentsError, ResolveError, Ruleset};
pub use error::PromptError;
pub use include::{PARTIALS_ROOT, partial_path};
pub use knowledge::{DependencyProblem, KNOWLEDGE_ROOT, Tier, concept_path};
pub use message::{Message, Role};
pub use meta::PromptMeta;
pub use parse::split_frontmatter;
pub use route::{
    Condition, Deployment, GitRef, RouteAttributes, RouteError, RoutingKey, Rule, Target,
};
