//! `promptfs bundle`: the bundle an SDK loads, built straight from Git with no server running.
//! This is the default way to ship prompts (D-044): CI writes the file, the app loads it and
//! renders in its own process, and a server is needed only for what a file cannot do.
//!
//! The bytes are the ones `GET /v1/bundle` will serve, because both call the core's
//! `build_bundle` with a closure that reads Git (D-037). Two builders would be two formats.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use git2::Repository;
use promptfs_core::{
    BundlePrompt, ControlCommit, DEPLOYMENTS_PATH, Deployments, GitRef, SourceAt, SourceReader,
    build_bundle,
};

use crate::cli::{self, INVALID, OK, USAGE, USAGE_ERROR};
use crate::git;

/// The control ref when none is given: where `deployments.yaml` is read (D-022).
const DEFAULT_CONTROL: &str = "heads/main";

struct Options {
    environment: String,
    repo: PathBuf,
    control: GitRef,
    out: Option<String>,
}

/// Runs `bundle` with `args` (after the subcommand). Exit codes: 0 written, 1 written but a
/// prompt is broken, or the repository cannot be read; 2 usage.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    let repo = match Repository::open(&options.repo) {
        Ok(repo) => repo,
        Err(e) => {
            let _ = writeln!(
                err,
                "error: {} is not a Git repository: {}",
                options.repo.display(),
                e.message()
            );
            return USAGE_ERROR;
        }
    };
    let bundle = match build(&repo, &options) {
        Ok(bundle) => bundle,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            return INVALID;
        }
    };

    let json = to_json(&bundle);
    let written = match options.out.as_deref() {
        None | Some("-") => out.write_all(json.as_bytes()),
        Some(path) => fs::write(path, &json),
    };
    if let Err(e) = written {
        let _ = writeln!(err, "error: cannot write the bundle: {e}");
        return USAGE_ERROR;
    }

    let broken: Vec<String> = bundle
        .prompts
        .iter()
        .filter_map(|(address, prompt)| match prompt {
            BundlePrompt::Broken { error } => Some(format!(
                "{address}: {}{}: {}",
                error.file,
                error.line.map(|l| format!(":{l}")).unwrap_or_default(),
                error.message
            )),
            BundlePrompt::Deployed(_) => None,
        })
        .collect();
    let _ = writeln!(
        err,
        "bundle {} for {}: {} prompt(s) from {}",
        bundle.version,
        bundle.env,
        bundle.prompts.len(),
        &bundle.from_commit[..bundle.from_commit.len().min(12)]
    );
    // A broken prompt still ships as an error entry, so the other prompts keep working (D-007);
    // the exit code is what stops a CI job from deploying it unnoticed.
    if broken.is_empty() {
        OK
    } else {
        let _ = writeln!(err, "{}", broken.join("\n"));
        INVALID
    }
}

/// The exact bytes `promptfs bundle` writes and `GET /v1/bundle` serves (D-037).
pub fn to_json(bundle: &promptfs_core::Bundle) -> String {
    serde_json::to_string_pretty(bundle).unwrap_or_default() + "\n"
}

/// Builds one bundle per declared environment at `control`. Used by `promptfs serve` so the
/// server and `promptfs bundle` never drift (D-037, D-052).
#[cfg(feature = "server")]
pub fn build_all(
    repo: &Repository,
    control: &GitRef,
) -> Result<Vec<promptfs_core::Bundle>, String> {
    let (parsed, sha, time) = read_deployments(repo, control)?;
    Ok(parsed
        .rulesets()
        .map(|ruleset| {
            let at = ControlCommit { sha: &sha, time };
            build_bundle(ruleset, at, GitReader { repo })
        })
        .collect())
}

fn build(repo: &Repository, options: &Options) -> Result<promptfs_core::Bundle, String> {
    let (parsed, sha, time) = read_deployments(repo, &options.control)?;
    let control = options.control.as_str();
    let ruleset = parsed
        .ruleset(&options.environment)
        .map_err(|e| format!("{DEPLOYMENTS_PATH} at {control}: {e}"))?;
    let at = ControlCommit { sha: &sha, time };
    Ok(build_bundle(ruleset, at, GitReader { repo }))
}

fn read_deployments(
    repo: &Repository,
    control: &GitRef,
) -> Result<(Deployments, String, i64), String> {
    let label = control.as_str();
    let commit = git::resolve_ref(repo, control).map_err(|e| e.to_string())?;
    let deployments =
        git::read_path(repo, &commit, label, DEPLOYMENTS_PATH).map_err(|e| e.to_string())?;
    let parsed = Deployments::parse(&deployments.source)
        .map_err(|e| format!("{DEPLOYMENTS_PATH} at {label}: {}", cli::chain(&e)))?;
    Ok((parsed, commit.id().to_string(), commit.time().seconds()))
}

/// The core's reads, served from the repository: a target through its ref, a concept at the
/// target's own commit.
struct GitReader<'r> {
    repo: &'r Repository,
}

impl SourceReader for GitReader<'_> {
    fn read(&mut self, target: &GitRef, path: &str) -> Result<SourceAt, String> {
        git::read_at(self.repo, target, path).map_err(|e| e.to_string())
    }

    fn read_at_commit(&mut self, commit: &str, path: &str) -> Result<String, String> {
        let found = git2::Oid::from_str(commit)
            .and_then(|oid| self.repo.find_commit(oid))
            .map_err(|e| format!("commit {commit}: {}", e.message()))?;
        git::read_path(self.repo, &found, commit, path)
            .map(|at| at.source)
            .map_err(|e| e.to_string())
    }
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let (mut environment, mut repo, mut control, mut out) = (None, None, None, None);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--env" => environment = Some(value("--env")?),
            "--repo" => repo = Some(PathBuf::from(value("--repo")?)),
            "--control" => control = Some(value("--control")?),
            "--out" => out = Some(value("--out")?),
            other => return Err(format!("bundle: unexpected argument {other}")),
        }
    }
    let control = control.unwrap_or_else(|| DEFAULT_CONTROL.to_string());
    Ok(Options {
        environment: environment.ok_or("bundle needs --env")?,
        repo: repo.unwrap_or_else(|| PathBuf::from(".")),
        control: GitRef::parse(&control).map_err(|e| format!("--control: {e}"))?,
        out,
    })
}

#[cfg(test)]
mod tests;
