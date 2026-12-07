//! PromptFS server.
//!
//! Owns everything the core is not allowed to touch: `git2` bare-repo reads, the
//! `tokio` runtime, the `axum` REST surface, the `moka` cache, webhooks and SSE. It
//! reads bytes out of Git and hands them to `promptfs-core`, which does the rendering.
//!
//! The same binary also hosts the subcommands that need no server: `check` and `render`
//! (D-036) and `eval` (D-041) today, `promptfs pull` later, which is an HTTP *client* of
//! another instance rather than a second server (D-015).
//!
//! Phase 1 gives it a `POST /v1/prompts/render` endpoint over a bare fixture repo;
//! nothing is wired up yet.

mod cli;
mod eval;
pub mod rollout;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        println!("promptfs-server: no routes yet — see docs/phase-1.md tasks 7 and 8.");
        println!("Offline subcommands: promptfs-server --help");
        return;
    }
    let code = cli::run(
        &args,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    );
    std::process::exit(code);
}
