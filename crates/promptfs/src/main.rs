//! `promptfs`: the one binary PromptFS ships. See D-044.
//!
//! Every subcommand but `serve` works with no server running — Git is the store, and the
//! bundle file `promptfs bundle` writes is what an SDK loads. `serve` is the optional server
//! (REST and MCP for clients with no SDK, live reload over webhook and SSE, the Alertmanager
//! webhook), behind the `server` feature so a CLI-only build links no HTTP stack.
//!
//! Owns everything the core is not allowed to touch: `git2` reads, and later the `tokio`
//! runtime, `axum`, the `moka` cache, webhooks and SSE. It reads bytes out of Git and hands
//! them to `promptfs-core`, which does the rendering.

mod bundle;
mod cli;
mod diff;
mod eval;
#[cfg(test)]
mod fixture_tests;
mod git;
mod import;
pub mod rollout;
#[cfg(feature = "server")]
mod serve;
#[cfg(test)]
mod test_repo;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = cli::run(
        &args,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    );
    std::process::exit(code);
}
