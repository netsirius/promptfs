//! The offline subcommands: what an author runs on a working tree before pushing, and what CI
//! runs on every pull request. They read files from disk and hand the bytes to the core, so
//! `check` accepts exactly what the server will compile and `render` prints exactly what an
//! SDK will send. See D-036.
//!
//! None needs a running server: PromptFS works without one by default (D-044).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use promptfs_core::{CompiledPrompt, DEPLOYMENTS_PATH, Deployments, GitRef, PromptError};

use crate::rollout::git::GitStore;
use crate::rollout::github::{GitHub, PullRequestDraft, PullRequestError, PullRequests};
use crate::rollout::{self, ApplyMode, Edit, Executor, Operation, Request, Rollout, Scope, Store};

/// The directory every prompt lives under, and the suffix that marks a file as one (§4).
pub(crate) const PROMPTS_DIR: &str = "prompts";
pub(crate) const PROMPT_SUFFIX: &str = ".prompt.md";

pub const USAGE: &str = "\
usage: promptfs <command>

Git is the store and no server is needed: `bundle` writes the file an SDK
loads, and every command but `serve` runs offline against a checkout.

  promptfs check [DIR]
      Compile every prompts/**/*.prompt.md under DIR (default: .) and parse
      .promptfs/deployments.yaml if present. Exits 1 if anything fails.

  promptfs render FILE [--vars-file PATH|-] [--messages]
      Render one prompt file. Variables are a JSON object read from PATH, or
      from stdin with `-`; none means {}. --messages prints the chat messages
      as a JSON array instead of the body.

  promptfs eval [DIR|FILE] [--junit PATH] [--json PATH] [--live]
                       [--filter TEXT] [--show-output]
      Run the test cases in every prompts/**/*.eval.yaml under DIR (default: .),
      or in one FILE, against the sibling .prompt.md. Offline by default: cases
      check the rendered prompt. --live also runs cases whose provider is a
      command, and llm-rubric assertions through the grader command. --junit
      writes JUnit XML, --json a CTRF report (`-` is stdout). --show-output puts
      the output under test into failure reports. Exits 1 if any case fails.

  promptfs bundle --env ENV [--repo DIR] [--control REF] [--out PATH|-]
      Build the bundle for ENV from the repository at DIR (default: .), bare
      or not: deployments.yaml read at REF (default: heads/main), every active
      target's prompt read at its own ref. Writes JSON to PATH or stdout. The
      SDKs load this file and render in-process. Exits 1 if a prompt is broken;
      it still ships as an error entry.

  promptfs diff BASE HEAD [--markdown PATH|-] [--max-lines N]
      Compare two checkouts of the same repository, the base of a pull request
      and its head, as a Markdown review: prompts added, removed and changed,
      settings that changed, each eval case's verdict on both sides and the
      head render of its vars diffed against the base render. A BASE without
      prompts/ counts as empty. Exits 1 if a head prompt does not compile or a
      case that passed on the base fails on the head.

  promptfs import dotprompt|prompty|langfuse FILE... [--namespace NS]
                  [--out DIR] [--force]
      Convert prompts written for dotprompt (.prompt), Prompty (.prompty) or
      exported from Langfuse (JSON) into prompts/<NS>/<name>.prompt.md under
      DIR (default: .). Every result is compiled before it is written; what
      cannot be converted faithfully is refused by name and line. Prompty
      samples become an .eval.yaml beside the prompt.

  promptfs serve [--repo DIR] [--control REF] [--port N]
      Serve POST /v1/prompts/render and GET /v1/bundle on 127.0.0.1:PORT
      (default 8080), from bundles built at startup for every environment in
      .promptfs/deployments.yaml at REF. Restart to pick up new commits; live
      reload is not built yet.

  promptfs rollback PROMPT --env ENV [--ref REF] [OPTIONS]
      Set the canary's weight to 0 in .promptfs/deployments.yaml: the target
      named by --ref, or every target but the first (the stable one).

  promptfs promote PROMPT --env ENV [--ref REF] [--weight N] [OPTIONS]
      With --weight, move the canary to N and give the difference to the
      stable target. Without it, make the canary the stable target.

  Options for rollback and promote:
      --mode commit|pull_request  override rollout.apply for this prompt
                                  (default: what the file declares, else
                                  pull_request)
      --repo DIR                  repository (default: .)
      --branch NAME               control branch (default: main)
      --remote NAME               remote to fetch and push (default: origin
                                  if it exists; --no-remote stays local)
      --dry-run                   print the rewritten file, write nothing
      A push reads its token from PROMPTFS_GIT_TOKEN or GITHUB_TOKEN; a pull
      request on GitHub uses GITHUB_TOKEN and GITHUB_API_URL.
";

/// Exit codes: 0 everything passed, 1 a prompt or the deployments file is invalid, 2 the
/// command itself was wrong (unknown flag, unreadable file).
pub const OK: i32 = 0;
pub const INVALID: i32 = 1;
pub const USAGE_ERROR: i32 = 2;

/// Runs one subcommand. `args` excludes the binary name. The streams are parameters so the
/// tests can drive the real code path.
pub fn run(args: &[String], stdin: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let result = match args.first().map(String::as_str) {
        Some("check") => check(&args[1..], out),
        Some("render") => render(&args[1..], stdin, out),
        Some(action @ ("rollback" | "promote")) => rollout_command(action, &args[1..], out),
        Some("eval") => return crate::eval::run(&args[1..], out, err),
        Some("bundle") => return crate::bundle::run(&args[1..], out, err),
        Some("diff") => return crate::diff::run(&args[1..], out, err),
        Some("import") => return crate::import::run(&args[1..], out, err),
        Some("serve") => return serve(&args[1..], err),
        None | Some("-h" | "--help" | "help") => {
            let _ = out.write_all(USAGE.as_bytes());
            return OK;
        }
        _ => Err(Failure::Usage(String::new())),
    };
    match result {
        Ok(code) => code,
        Err(Failure::Usage(message)) => {
            if !message.is_empty() {
                let _ = writeln!(err, "error: {message}");
            }
            let _ = err.write_all(USAGE.as_bytes());
            USAGE_ERROR
        }
        Err(Failure::Invalid(message)) => {
            let _ = writeln!(err, "{message}");
            INVALID
        }
    }
}

enum Failure {
    Usage(String),
    Invalid(String),
}

impl From<io::Error> for Failure {
    fn from(cause: io::Error) -> Self {
        Self::Usage(cause.to_string())
    }
}

// ── serve ───────────────────────────────────────────────────────────────────────────────

/// The server is optional (D-044): a build without the `server` feature says so rather than
/// pretending the subcommand does not exist.
#[cfg(feature = "server")]
fn serve(args: &[String], err: &mut dyn Write) -> i32 {
    crate::serve::run(args, err)
}

#[cfg(not(feature = "server"))]
fn serve(args: &[String], err: &mut dyn Write) -> i32 {
    let _ = args;
    let _ = writeln!(
        err,
        "promptfs serve: this build has no server; rebuild with the `server` feature"
    );
    USAGE_ERROR
}

// ── check ───────────────────────────────────────────────────────────────────────────────

fn check(args: &[String], out: &mut dyn Write) -> Result<i32, Failure> {
    let root = match args {
        [] => PathBuf::from("."),
        [dir] if !dir.starts_with('-') => PathBuf::from(dir),
        _ => return Err(Failure::Usage("check takes at most one directory".into())),
    };
    let prompts = root.join(PROMPTS_DIR);
    if !prompts.is_dir() {
        return Err(Failure::Usage(format!(
            "{} has no {PROMPTS_DIR}/ directory",
            root.display()
        )));
    }

    let mut files = Vec::new();
    collect_files(&prompts, PROMPT_SUFFIX, &mut files)?;
    files.sort();

    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    // Address → the address that supersedes it (D-040).
    let mut superseded = BTreeMap::new();
    let addresses: BTreeSet<String> = files
        .iter()
        .filter_map(|file| address_of(&repo_path(&root, file)))
        .collect();
    for file in &files {
        let path = repo_path(&root, file);
        match read_utf8(file) {
            Ok(source) => match compile_in(&root, &path, &source) {
                Ok(prompt) => {
                    if let (Some(address), Some(successor)) =
                        (address_of(&path), prompt.meta().superseded_by.clone())
                    {
                        if !addresses.contains(&successor) {
                            problems.push(format!(
                                "prompt file {path}: superseded_by names {successor}, which has no prompt file"
                            ));
                        }
                        superseded.insert(address, successor);
                    }
                }
                Err(error) => problems.push(chain(&error)),
            },
            Err(message) => problems.push(format!("prompt file {path}: {message}")),
        }
    }

    let deployments = root.join(DEPLOYMENTS_PATH);
    let mut checked_deployments = false;
    if deployments.is_file() {
        checked_deployments = true;
        match read_utf8(&deployments) {
            Ok(source) => match Deployments::parse(&source) {
                Ok(deployments) => {
                    if let Err(error) = rollout::check_modes(&source) {
                        problems.push(error.to_string());
                    }
                    for ruleset in deployments.rulesets() {
                        let mut deployed: Vec<_> =
                            ruleset.deployments().map(|(address, _)| address).collect();
                        deployed.sort_unstable();
                        for address in deployed {
                            if let Some(successor) = superseded.get(address) {
                                warnings.push(format!(
                                    "warning: {address} is superseded by {successor} but still deployed in {}",
                                    ruleset.environment()
                                ));
                            }
                        }
                    }
                }
                Err(error) => problems.push(chain(&error)),
            },
            Err(message) => problems.push(format!("{DEPLOYMENTS_PATH}: {message}")),
        }
    }

    for warning in &warnings {
        writeln!(out, "{warning}")?;
    }
    if problems.is_empty() {
        let mut summary = format!("ok: {} prompt(s)", files.len());
        if checked_deployments {
            summary.push_str(&format!(", {DEPLOYMENTS_PATH}"));
        }
        writeln!(out, "{summary}")?;
        Ok(OK)
    } else {
        Err(Failure::Invalid(problems.join("\n")))
    }
}

/// Every file below `dir` whose name ends in `suffix`. Symlinks are not followed: a link can
/// leave the repository or loop, and Git stores a link as a link, not as the file it points at.
pub(crate) fn collect_files(dir: &Path, suffix: &str, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            collect_files(&path, suffix, files)?;
        } else if kind.is_file()
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(suffix))
        {
            files.push(path);
        }
    }
    Ok(())
}

/// `prompts/support/classifier.prompt.md` → `support/classifier`.
fn address_of(path: &str) -> Option<String> {
    path.strip_prefix("prompts/")?
        .strip_suffix(PROMPT_SUFFIX)
        .map(str::to_string)
}

/// The path the server would name this file by: relative to the repository root, with `/`.
pub(crate) fn repo_path(root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Compiles a prompt from a working tree, reading the concepts (D-049) and partials (D-050) it
/// names from the same tree, under `root`.
pub(crate) fn compile_in(
    root: &Path,
    path: &str,
    source: &str,
) -> Result<CompiledPrompt, PromptError> {
    CompiledPrompt::compile_with(path, source, |needed| {
        let file = needed.path();
        read_utf8(&root.join(&file)).map_err(|cause| format!("{file}: {cause}"))
    })
}

/// The repository a prompt file sits in: the parent of its `prompts/` directory, or the file's
/// own directory when it is not under one.
pub(crate) fn root_of(file: &Path) -> PathBuf {
    let absolute = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    absolute
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == PROMPTS_DIR))
        .and_then(Path::parent)
        .or_else(|| absolute.parent())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

pub(crate) fn read_utf8(file: &Path) -> Result<String, String> {
    let bytes = fs::read(file).map_err(|cause| cause.to_string())?;
    String::from_utf8(bytes).map_err(|_| "is not valid UTF-8".to_string())
}

/// The error and every cause under it, on one line. The causes here are serde's and
/// minijinja's compile errors: they describe the file, never render variables, because
/// nothing is rendered.
pub(crate) fn chain(error: &dyn std::error::Error) -> String {
    let mut line = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        let _ = write!(line, ": {next}");
        cause = next.source();
    }
    line
}

// ── render ──────────────────────────────────────────────────────────────────────────────

fn render(args: &[String], stdin: &mut dyn Read, out: &mut dyn Write) -> Result<i32, Failure> {
    let mut file = None;
    let mut vars_file = None;
    let mut messages = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--messages" => messages = true,
            "--vars-file" => {
                let path = rest
                    .next()
                    .ok_or_else(|| Failure::Usage("--vars-file needs a path or -".into()))?;
                vars_file = Some(path.clone());
            }
            flag if flag.starts_with("--") => {
                return Err(Failure::Usage(format!("unknown flag {flag}")));
            }
            path if file.is_none() => file = Some(path.to_string()),
            _ => return Err(Failure::Usage("render takes one prompt file".into())),
        }
    }
    let file = file.ok_or_else(|| Failure::Usage("render needs a prompt file".into()))?;

    // Variables come from a file or stdin, never from an argument: an argument lands in shell
    // history and in `ps`, and render variables are caller data (invariant 2).
    let variables: serde_json::Value = match vars_file.as_deref() {
        None => serde_json::Value::Object(Default::default()),
        Some(path) => {
            let mut text = String::new();
            if path == "-" {
                stdin.read_to_string(&mut text)?;
            } else {
                text = fs::read_to_string(path)?;
            }
            // serde_json's message names a line and column, never the value it choked on.
            serde_json::from_str(&text)
                .map_err(|cause| Failure::Usage(format!("variables are not valid JSON: {cause}")))?
        }
    };
    if !variables.is_object() {
        return Err(Failure::Usage("variables must be a JSON object".into()));
    }

    let path = file.replace('\\', "/");
    let source = read_utf8(Path::new(&file))
        .map_err(|message| Failure::Usage(format!("{path}: {message}")))?;
    let prompt = compile_in(&root_of(Path::new(&file)), &path, &source)
        .map_err(|e| Failure::Invalid(chain(&e)))?;

    if messages {
        let rendered = prompt
            .render_messages(&variables)
            .map_err(|e| Failure::Invalid(e.to_string()))?;
        let list: Vec<_> = rendered
            .iter()
            .map(|m| serde_json::json!({ "role": m.role.as_str(), "content": m.content }))
            .collect();
        let json = serde_json::to_string_pretty(&list).map_err(io::Error::other)?;
        writeln!(out, "{json}")?;
    } else {
        // The render error's Display names the file and never the variables; its source is
        // minijinja's, built without the `debug` feature (D-018). Only Display is printed.
        let body = prompt
            .render(&variables)
            .map_err(|e| Failure::Invalid(e.to_string()))?;
        out.write_all(body.as_bytes())?;
    }
    Ok(OK)
}

// ── rollback · promote ─────────────────────────────────────────────────────────────────

fn rollout_command(action: &str, args: &[String], out: &mut dyn Write) -> Result<i32, Failure> {
    let mut prompt = None;
    let (mut environment, mut canary, mut weight, mut mode) = (None, None, None, None);
    let (mut repo, mut branch) = (PathBuf::from("."), String::from("main"));
    let (mut remote, mut no_remote, mut dry_run) = (None, false, false);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| Failure::Usage(format!("{flag} needs a value")))
        };
        match arg.as_str() {
            "--env" => environment = Some(value("--env")?),
            "--ref" => {
                let git_ref = value("--ref")?;
                canary = Some(GitRef::parse(&git_ref).map_err(|e| Failure::Usage(e.to_string()))?);
            }
            "--weight" if action == "promote" => {
                let n = value("--weight")?;
                weight =
                    Some(n.parse().map_err(|_| {
                        Failure::Usage(format!("--weight {n} is not a whole number"))
                    })?);
            }
            "--mode" => {
                let m = value("--mode")?;
                mode = Some(ApplyMode::parse(&m).ok_or_else(|| {
                    Failure::Usage(format!("--mode {m}: expected commit or pull_request"))
                })?);
            }
            "--repo" => repo = PathBuf::from(value("--repo")?),
            "--branch" => branch = value("--branch")?.trim_start_matches("heads/").to_string(),
            "--remote" => remote = Some(value("--remote")?),
            "--no-remote" => no_remote = true,
            "--dry-run" => dry_run = true,
            flag if flag.starts_with("--") => {
                return Err(Failure::Usage(format!("unknown flag {flag}")));
            }
            name if prompt.is_none() => prompt = Some(name.to_string()),
            _ => return Err(Failure::Usage(format!("{action} takes one prompt"))),
        }
    }
    let prompt = prompt.ok_or_else(|| Failure::Usage(format!("{action} needs a prompt")))?;
    let environment = environment.ok_or_else(|| Failure::Usage(format!("{action} needs --env")))?;
    let operation = match action {
        "rollback" => Operation::Rollback { canary },
        _ => Operation::Promote { canary, weight },
    };
    let request = Request {
        scope: Scope {
            prompt,
            environment,
        },
        operation,
        mode,
        reason: None,
    };

    let remote = if no_remote {
        None
    } else {
        remote.or_else(|| default_remote(&repo))
    };
    let pull_requests = remote.as_deref().map(|name| provider(&repo, name));
    let store = GitStore {
        repo,
        branch,
        remote,
        pull_requests,
    };

    if dry_run {
        let snapshot = store.read().map_err(|e| Failure::Invalid(e.to_string()))?;
        match rollout::edit::apply(&snapshot.source, &request.scope, &request.operation) {
            Ok(Edit::Changed { source, summary }) => {
                writeln!(out, "# {summary}")?;
                out.write_all(source.as_bytes())?;
            }
            Ok(Edit::Unchanged { summary }) => writeln!(out, "{summary} (nothing to change)")?,
            Err(e) => return Err(Failure::Invalid(e.to_string())),
        }
        return Ok(OK);
    }
    let outcome = Rollout { store }
        .execute(&request)
        .map_err(|e| Failure::Invalid(e.to_string()))?;
    writeln!(out, "{outcome}")?;
    Ok(OK)
}

/// `origin` when the repository has it: what a CI checkout and a fresh clone both call it.
fn default_remote(repo: &Path) -> Option<String> {
    let repository = git2::Repository::open(repo).ok()?;
    repository
        .find_remote("origin")
        .ok()
        .map(|_| "origin".to_string())
}

/// The provider for the remote's host. Built lazily into an error so that `--mode commit` works
/// without a GitHub token.
fn provider(repo: &Path, remote: &str) -> Box<dyn PullRequests> {
    let url = git2::Repository::open(repo).ok().and_then(|r| {
        r.find_remote(remote)
            .ok()
            .and_then(|r| r.url().ok().map(String::from))
    });
    match url.as_deref().map(GitHub::from_remote_url) {
        Some(Ok(github)) => Box::new(github),
        Some(Err(e)) => Box::new(Unavailable(e.to_string())),
        None => Box::new(Unavailable(format!("remote {remote} has no URL"))),
    }
}

struct Unavailable(String);

impl PullRequests for Unavailable {
    fn open(&self, _: &PullRequestDraft) -> Result<String, PullRequestError> {
        Err(PullRequestError::Http(self.0.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A render variable: caller data.
    const SECRET: &str = "CARD-4111-1111-1111";

    const CLASSIFIER: &str = "---
name: classifier
inputs:
  - user_input
---
Classify: {{ user_input }}
";

    const CHAT: &str = "---
name: chat
inputs:
  question: { type: string }
---
{{ role(\"system\") }}
Be brief.
{{ role(\"user\") }}
{{ question }}
";

    /// A fresh directory per test, removed when dropped.
    struct Repo(PathBuf);

    impl Repo {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "promptfs-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(dir.join("prompts/support")).unwrap();
            Self(dir)
        }

        fn write(&self, path: &str, content: &str) -> &Self {
            let file = self.0.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content).unwrap();
            self
        }

        fn path(&self, path: &str) -> String {
            self.0.join(path).to_string_lossy().into_owned()
        }
    }

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cli(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&args, &mut stdin.as_bytes(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn check_passes_a_valid_repo() {
        let repo = Repo::new();
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER)
            .write("prompts/support/chat.prompt.md", CHAT)
            .write("prompts/support/notes.md", "not a prompt {{")
            .write(
                DEPLOYMENTS_PATH,
                "deployments:\n  support/classifier:\n    environments:\n      production:\n        targets:\n          - { ref: heads/main, weight: 1 }\n",
            );
        let (code, out, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, OK, "{err}");
        assert_eq!(out, format!("ok: 2 prompt(s), {DEPLOYMENTS_PATH}\n"));
    }

    const USES_POLICY: &str = "---\nname: refunds\n---\nPolicy: {{ knowledge(\"billing/refunds\", \"human-reviewed\") }}\n";

    #[test]
    fn check_and_render_read_knowledge_from_the_same_tree() {
        let repo = Repo::new();
        repo.write("prompts/support/refunds.prompt.md", USES_POLICY)
            .write(
                "knowledge/billing/refunds.md",
                "---\ntype: policy\nverified: [{by: human:ana}]\n---\n30 days.\n",
            );
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, OK, "{err}");
        let (code, out, err) = cli(
            &["render", &repo.path("prompts/support/refunds.prompt.md")],
            "",
        );
        assert_eq!(code, OK, "{err}");
        assert_eq!(out, "Policy: 30 days.\n");
    }

    #[test]
    fn check_and_render_read_partials_from_the_same_tree() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/greet.prompt.md",
            "---\nname: greet\n---\nHi.\n{% include \"support/sign\" %}",
        )
        .write("partials/support/sign.jinja", "-- Support");
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, OK, "{err}");
        let (code, out, err) = cli(
            &["render", &repo.path("prompts/support/greet.prompt.md")],
            "",
        );
        assert_eq!(code, OK, "{err}");
        assert_eq!(out, "Hi.\n-- Support");
    }

    #[test]
    fn check_fails_a_missing_or_unreviewed_concept_with_its_line() {
        let repo = Repo::new();
        repo.write("prompts/support/refunds.prompt.md", USES_POLICY);
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, INVALID);
        assert!(err.contains("knowledge/billing/refunds.md"), "{err}");
        assert!(err.contains("line 4"), "{err}");

        repo.write(
            "knowledge/billing/refunds.md",
            "---\ntype: policy\n---\n30 days.\n",
        );
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, INVALID);
        assert!(err.contains("is unverified"), "{err}");
    }

    #[test]
    fn check_names_every_broken_file_with_its_line() {
        let repo = Repo::new();
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER)
            .write(
                "prompts/support/a.prompt.md",
                "---\nname: a\n---\n{% if %}\n",
            )
            .write("prompts/support/b.prompt.md", "---\nname: [\n---\nbody\n");
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, INVALID);
        let lines: Vec<_> = err.lines().collect();
        assert_eq!(lines.len(), 2, "{err}");
        assert!(lines[0].starts_with("prompt file prompts/support/a.prompt.md"));
        assert!(lines[0].contains("line 4"), "{}", lines[0]);
        assert!(lines[1].starts_with("prompt file prompts/support/b.prompt.md"));
    }

    #[test]
    fn check_warns_while_a_superseded_prompt_is_deployed() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/classifier.prompt.md",
            "---\nname: classifier\nsuperseded_by: support/router\nx-acme-owner: team-support\n---\nhi\n",
        )
        .write("prompts/support/router.prompt.md", "---\nname: router\n---\nhi\n")
        .write(
            DEPLOYMENTS_PATH,
            "deployments:\n  support/classifier:\n    environments:\n      production:\n        targets:\n          - { ref: heads/main, weight: 1 }\n",
        );
        let (code, out, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, OK, "{err}");
        assert!(
            out.starts_with(
                "warning: support/classifier is superseded by support/router but still deployed in production\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn check_fails_a_successor_with_no_prompt_file() {
        let repo = Repo::new();
        repo.write(
            "prompts/support/classifier.prompt.md",
            "---\nname: classifier\nsuperseded_by: support/gone\n---\nhi\n",
        );
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, INVALID);
        assert!(err.contains("superseded_by names support/gone"), "{err}");
    }

    #[test]
    fn check_fails_an_invalid_deployments_file() {
        let repo = Repo::new();
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER)
            .write(DEPLOYMENTS_PATH, "deployments: [\n");
        let (code, _, err) = cli(&["check", &repo.path("")], "");
        assert_eq!(code, INVALID);
        assert!(err.starts_with(DEPLOYMENTS_PATH), "{err}");
    }

    #[test]
    fn check_without_a_prompts_dir_is_a_usage_error() {
        let dir = std::env::temp_dir();
        let (code, _, err) = cli(&["check", &dir.to_string_lossy()], "");
        assert_eq!(code, USAGE_ERROR);
        assert!(err.contains("no prompts/ directory"));
    }

    #[test]
    fn render_prints_the_body_byte_for_byte() {
        let repo = Repo::new();
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER);
        let file = repo.path("prompts/support/classifier.prompt.md");
        let (code, out, err) = cli(
            &["render", &file, "--vars-file", "-"],
            r#"{"user_input": "Where is my order?"}"#,
        );
        assert_eq!(code, OK, "{err}");
        assert_eq!(out, "Classify: Where is my order?\n");
    }

    #[test]
    fn render_messages_prints_a_json_list() {
        let repo = Repo::new();
        repo.write("prompts/support/chat.prompt.md", CHAT)
            .write("vars.json", r#"{"question": "Why?"}"#);
        let file = repo.path("prompts/support/chat.prompt.md");
        let vars = repo.path("vars.json");
        let (code, out, err) = cli(&["render", &file, "--vars-file", &vars, "--messages"], "");
        assert_eq!(code, OK, "{err}");
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!([
                { "role": "system", "content": "Be brief." },
                { "role": "user", "content": "Why?" },
            ])
        );
    }

    #[test]
    fn a_failed_render_names_the_input_and_never_the_values() {
        let repo = Repo::new();
        repo.write("prompts/support/chat.prompt.md", CHAT);
        let file = repo.path("prompts/support/chat.prompt.md");
        let (code, out, err) = cli(
            &["render", &file, "--vars-file", "-"],
            &format!(r#"{{"question": 42, "other": "{SECRET}"}}"#),
        );
        assert_eq!(code, INVALID);
        assert!(out.is_empty());
        assert!(err.contains("question"), "{err}");
        assert!(!err.contains(SECRET));
    }

    #[test]
    fn invalid_json_variables_do_not_echo_their_text() {
        let repo = Repo::new();
        repo.write("prompts/support/classifier.prompt.md", CLASSIFIER);
        let file = repo.path("prompts/support/classifier.prompt.md");
        let (code, _, err) = cli(
            &["render", &file, "--vars-file", "-"],
            &format!("{{\"user_input\": {SECRET}}}"),
        );
        assert_eq!(code, USAGE_ERROR);
        assert!(!err.contains(SECRET), "{err}");
    }

    #[test]
    fn variables_are_never_taken_from_an_argument() {
        let (code, _, err) = cli(&["render", "x.prompt.md", "--vars", "{}"], "");
        assert_eq!(code, USAGE_ERROR);
        assert!(err.contains("unknown flag --vars"));
    }

    /// A repository with one commit on main holding a two-target deployment.
    fn deployed_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        fs::create_dir_all(dir.path().join(".promptfs")).unwrap();
        fs::write(
            dir.path().join(DEPLOYMENTS_PATH),
            "deployments:\n  support/classifier:\n    environments:\n      production:\n        targets:\n          - ref: tags/v1\n            weight: 90\n          - ref: heads/canary\n            weight: 10\n",
        )
        .unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(DEPLOYMENTS_PATH)).unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(Some("refs/heads/main"), &sig, &sig, "seed", &tree, &[])
            .unwrap();
        dir
    }

    #[test]
    fn rollback_dry_run_prints_the_rewrite_and_writes_nothing() {
        let dir = deployed_repo();
        let repo = dir.path().to_string_lossy().into_owned();
        let args = [
            "rollback",
            "support/classifier",
            "--env",
            "production",
            "--repo",
            &repo,
            "--dry-run",
        ];
        let (code, out, err) = cli(&args, "");
        assert_eq!(code, OK, "{err}");
        assert!(
            out.contains("heads/canary\n            weight: 0\n"),
            "{out}"
        );
        let on_disk = fs::read_to_string(dir.path().join(DEPLOYMENTS_PATH)).unwrap();
        assert!(on_disk.contains("weight: 10"));
    }

    #[test]
    fn promote_commits_locally_without_a_remote() {
        let dir = deployed_repo();
        let repo = dir.path().to_string_lossy().into_owned();
        let args = [
            "promote",
            "support/classifier",
            "--env",
            "production",
            "--weight",
            "50",
            "--repo",
            &repo,
            "--mode",
            "commit",
        ];
        let (code, out, err) = cli(&args, "");
        assert_eq!(code, OK, "{err}");
        assert!(out.contains("not pushed"), "{out}");
        let git = git2::Repository::open(dir.path()).unwrap();
        let head = git.find_reference("refs/heads/main").unwrap();
        let commit = head.peel_to_commit().unwrap();
        let message = commit.summary().unwrap().unwrap_or_default().to_string();
        assert!(
            message.starts_with("promptfs: promote support/classifier"),
            "{message}"
        );
    }

    #[test]
    fn weight_is_only_a_promote_flag() {
        let (code, _, err) = cli(&["rollback", "a/b", "--env", "p", "--weight", "5"], "");
        assert_eq!(code, USAGE_ERROR);
        assert!(err.contains("unknown flag --weight"), "{err}");
    }

    #[test]
    fn no_subcommand_prints_the_usage() {
        let (code, _, err) = cli(&["frobnicate"], "");
        assert_eq!(code, USAGE_ERROR);
        assert!(err.contains("usage:"));
    }
}
