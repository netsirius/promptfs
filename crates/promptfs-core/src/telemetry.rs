//! The names of the attributes PromptFS puts on the caller's spans. Contract from the first
//! wheel: dashboards and alerts are built on them, so a rename breaks every one (D-038).
//!
//! `promptfs.*` is a namespace of our own because the OpenTelemetry GenAI conventions define no
//! prompt-version attribute. Render variables, rendered text and the routing key never get a
//! name here (invariant 2).

/// The prompt address, `<namespace>/<name>`.
pub const PROMPT: &str = "promptfs.prompt";
/// The environment the bundle was built for.
pub const ENVIRONMENT: &str = "promptfs.environment";
/// The ref the router picked, `tags/v1.2.0`.
pub const REF: &str = "promptfs.ref";
/// The commit that ref resolved to when the bundle was built.
pub const COMMIT: &str = "promptfs.commit";
/// The prompt file's Git blob id: equal across refs exactly when the file is.
pub const SOURCE_OID: &str = "promptfs.source_oid";
/// The bundle version that served the render.
pub const BUNDLE: &str = "promptfs.bundle";
/// The experiment a render belongs to, when the deployment names one.
pub const EXPERIMENT: &str = "promptfs.experiment";
