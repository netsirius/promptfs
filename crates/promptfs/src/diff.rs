//! `promptfs diff BASE HEAD`: what a pull request changes in its prompts, written as the
//! Markdown a reviewer reads in the pull request. See D-045.
//!
//! GitHub already shows the *source* diff. What it cannot show is what the change does: the
//! render a model will receive, the settings that travel with it, and whether the cases next to
//! the prompt still pass. This compares two working trees — the base checked out beside the
//! head — and reports exactly that, through the same core an SDK renders with (invariant 8).
//!
//! Offline and read-only, like `check` and `eval`: no Git, no network, no model. The rendered
//! text comes from each case's `vars`, which are committed test data; caller data never reaches
//! this command.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use promptfs_core::{CompiledPrompt, DEPLOYMENTS_PATH, Deployments, PromptMeta};
use serde_json::Value;
use similar::TextDiff;

use crate::cli::{self, INVALID, OK, PROMPT_SUFFIX, PROMPTS_DIR, USAGE, USAGE_ERROR};
use crate::eval::{self, EVAL_SUFFIX, OfflineCase};

/// The first line of every report. The GitHub Action finds its own earlier comment by it and
/// edits that one instead of adding a new comment on every push.
pub const MARKER: &str = "<!-- promptfs-review -->";

/// GitHub refuses a comment over 65,536 characters. The report stops short of it and says so.
const MAX_REPORT: usize = 60_000;

/// Lines of one rendered diff before it is cut. A reviewer reads a few screens, not a novel.
const DEFAULT_MAX_LINES: usize = 120;

struct Options {
    base: PathBuf,
    head: PathBuf,
    markdown: Option<String>,
    max_lines: usize,
}

/// Runs `diff` with `args` (after the subcommand). Exit codes: 0 the report was written,
/// 1 the head has a prompt that does not compile or an eval case that regressed, 2 usage.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    if !options.head.join(PROMPTS_DIR).is_dir() {
        let _ = writeln!(
            err,
            "error: {} has no {PROMPTS_DIR}/ directory",
            options.head.display()
        );
        return USAGE_ERROR;
    }
    let base = match Tree::read(&options.base) {
        Ok(tree) => tree,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return USAGE_ERROR;
        }
    };
    let head = match Tree::read(&options.head) {
        Ok(tree) => tree,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return USAGE_ERROR;
        }
    };

    let review = compare(&base, &head, options.max_lines);
    let markdown = review.markdown();
    let written = match options.markdown.as_deref() {
        None | Some("-") => out.write_all(markdown.as_bytes()),
        Some(path) => fs::write(path, &markdown),
    };
    if let Err(cause) = written {
        let _ = writeln!(err, "error: cannot write the report: {cause}");
        return USAGE_ERROR;
    }
    let _ = writeln!(err, "{}", review.headline());
    if review.blocking() { INVALID } else { OK }
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut trees = Vec::new();
    let mut markdown = None;
    let mut max_lines = DEFAULT_MAX_LINES;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--markdown" => {
                markdown = Some(rest.next().ok_or("--markdown needs a path or -")?.clone());
            }
            "--max-lines" => {
                let value = rest.next().ok_or("--max-lines needs a number")?;
                max_lines = value
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--max-lines needs a positive number")?;
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            path => trees.push(PathBuf::from(path)),
        }
    }
    let [base, head]: [PathBuf; 2] = trees
        .try_into()
        .map_err(|_| "diff takes two directories: BASE and HEAD")?;
    Ok(Options {
        base,
        head,
        markdown,
        max_lines,
    })
}

// ── reading a tree ──────────────────────────────────────────────────────────────────────

/// One side of the comparison: every prompt by address, with its eval file if it has one.
struct Tree {
    root: PathBuf,
    prompts: BTreeMap<String, Entry>,
    deployments: Option<String>,
}

struct Entry {
    path: String,
    source: Result<String, String>,
    eval: Option<(PathBuf, String)>,
}

impl Tree {
    /// A directory with no `prompts/` is an empty tree, not an error: it is the base of the
    /// pull request that adds the first prompt, or that moves the prompts into this directory.
    fn read(root: &Path) -> Result<Self, String> {
        let mut tree = Tree {
            root: root.to_path_buf(),
            prompts: BTreeMap::new(),
            deployments: None,
        };
        let prompts = root.join(PROMPTS_DIR);
        if !prompts.is_dir() {
            return Ok(tree);
        }
        let mut files = Vec::new();
        cli::collect_files(&prompts, PROMPT_SUFFIX, &mut files)
            .map_err(|e| format!("{}: {e}", prompts.display()))?;
        for file in files {
            let path = cli::repo_path(root, &file);
            let Some(address) = path
                .strip_prefix(&format!("{PROMPTS_DIR}/"))
                .and_then(|p| p.strip_suffix(PROMPT_SUFFIX))
            else {
                continue;
            };
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(PROMPT_SUFFIX))
                .unwrap_or_default();
            let eval_file = file.with_file_name(format!("{name}{EVAL_SUFFIX}"));
            let eval = eval_file
                .is_file()
                .then(|| {
                    cli::read_utf8(&eval_file)
                        .ok()
                        .map(|text| (eval_file, text))
                })
                .flatten();
            tree.prompts.insert(
                address.to_string(),
                Entry {
                    source: cli::read_utf8(&file),
                    path,
                    eval,
                },
            );
        }
        tree.deployments = fs::read_to_string(root.join(DEPLOYMENTS_PATH)).ok();
        Ok(tree)
    }
}

// ── comparing ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Added,
    Removed,
    Modified,
}

struct PromptReview {
    address: String,
    path: String,
    change: Change,
    /// Head compile failure, with the file and line the core names.
    broken: Option<String>,
    /// The base failed to compile and the head does: the pull request fixes it.
    fixed: bool,
    settings: Vec<String>,
    cases: Vec<CaseReview>,
    /// Why there is no case comparison: no eval file, or an invalid one.
    cases_note: Option<String>,
}

struct CaseReview {
    name: String,
    base: Option<&'static str>,
    head: &'static str,
    head_message: Option<String>,
    rendered: Rendered,
}

enum Rendered {
    Same,
    Changed(String),
    /// Nothing to compare against: the prompt is new.
    New(String),
    /// The head render failed; the message names the input, never a value (D-029).
    Failed(String),
}

impl CaseReview {
    fn regressed(&self) -> bool {
        self.base == Some("PASS") && matches!(self.head, "FAIL" | "ERROR")
    }
}

struct Review {
    prompts: Vec<PromptReview>,
    deployments: Option<DeploymentsReview>,
    unchanged: usize,
}

struct DeploymentsReview {
    diff: String,
    broken: Option<String>,
}

fn compare(base: &Tree, head: &Tree, max_lines: usize) -> Review {
    let addresses: BTreeSet<&String> = base.prompts.keys().chain(head.prompts.keys()).collect();
    let mut prompts = Vec::new();
    let mut unchanged = 0;
    for address in addresses {
        let before = base.prompts.get(address);
        let after = head.prompts.get(address);
        match (before, after) {
            (Some(b), None) => prompts.push(PromptReview::removed(address, b)),
            (None, Some(a)) => prompts.push(review_prompt(address, None, (head, a), max_lines)),
            (Some(b), Some(a)) => {
                let same_eval = b.eval.as_ref().map(|e| &e.1) == a.eval.as_ref().map(|e| &e.1);
                if b.source == a.source && same_eval {
                    unchanged += 1;
                } else {
                    prompts.push(review_prompt(
                        address,
                        Some((base, b)),
                        (head, a),
                        max_lines,
                    ));
                }
            }
            (None, None) => unreachable!("the address came from one of the two trees"),
        }
    }
    let deployments = (base.deployments != head.deployments).then(|| DeploymentsReview {
        diff: unified(
            base.deployments.as_deref().unwrap_or(""),
            head.deployments.as_deref().unwrap_or(""),
            max_lines,
        ),
        broken: head.deployments.as_deref().and_then(|text| {
            Deployments::parse(text)
                .err()
                .map(|e| format!("{DEPLOYMENTS_PATH}: {}", cli::chain(&e)))
        }),
    });
    Review {
        prompts,
        deployments,
        unchanged,
    }
}

impl PromptReview {
    fn removed(address: &str, entry: &Entry) -> Self {
        PromptReview {
            address: address.to_string(),
            path: entry.path.clone(),
            change: Change::Removed,
            broken: None,
            fixed: false,
            settings: Vec::new(),
            cases: Vec::new(),
            cases_note: None,
        }
    }
}

fn compile(tree: &Tree, entry: &Entry) -> Result<CompiledPrompt, String> {
    let source = entry
        .source
        .as_ref()
        .map_err(|e| format!("{}: {e}", entry.path))?;
    cli::compile_in(&tree.root, &entry.path, source).map_err(|e| cli::chain(&e))
}

fn review_prompt(
    address: &str,
    base: Option<(&Tree, &Entry)>,
    (head_tree, head): (&Tree, &Entry),
    max_lines: usize,
) -> PromptReview {
    let mut review = PromptReview {
        address: address.to_string(),
        path: head.path.clone(),
        change: if base.is_some() {
            Change::Modified
        } else {
            Change::Added
        },
        broken: None,
        fixed: false,
        settings: Vec::new(),
        cases: Vec::new(),
        cases_note: None,
    };
    let base_prompt = base.map(|(tree, entry)| (tree, entry, compile(tree, entry)));
    let head_prompt = match compile(head_tree, head) {
        Ok(prompt) => prompt,
        Err(message) => {
            review.broken = Some(message);
            return review;
        }
    };
    if let Some((_, _, Err(_))) = &base_prompt {
        review.fixed = true;
    }
    if let Some((_, _, Ok(before))) = &base_prompt {
        review.settings = settings(before.meta(), head_prompt.meta());
    }

    let Some((eval_file, _)) = &head.eval else {
        review.cases_note = Some(format!(
            "No `{}` next to it, so there is no render to show. A case with `vars` is enough.",
            head.path.replace(PROMPT_SUFFIX, EVAL_SUFFIX)
        ));
        return review;
    };
    let head_cases = match eval::run_offline(&head_tree.root, eval_file, address, &head_prompt) {
        Ok(cases) => cases,
        Err(message) => {
            review.cases_note = Some(format!("The eval file is invalid: {}", inline(&message)));
            return review;
        }
    };
    let (base_compiled, base_verdicts) = match &base_prompt {
        Some((tree, entry, Ok(prompt))) => {
            let verdicts: BTreeMap<String, &'static str> = entry
                .eval
                .as_ref()
                .and_then(|(file, _)| eval::run_offline(&tree.root, file, address, prompt).ok())
                .unwrap_or_default()
                .into_iter()
                .map(|case| (case.name, case.verdict))
                .collect();
            (Some(prompt), verdicts)
        }
        _ => (None, BTreeMap::new()),
    };

    for case in head_cases {
        let rendered = render_case(base_compiled, &head_prompt, &case, max_lines);
        review.cases.push(CaseReview {
            base: base_verdicts.get(&case.name).copied(),
            head: case.verdict,
            head_message: case.message,
            name: case.name,
            rendered,
        });
    }
    review
}

/// The case rendered by the head prompt, against the same `vars` rendered by the base prompt.
/// The same input on both sides is the point: the diff is what the change does to it.
fn render_case(
    base: Option<&CompiledPrompt>,
    head: &CompiledPrompt,
    case: &OfflineCase,
    max_lines: usize,
) -> Rendered {
    let vars = Value::Object(case.vars.clone());
    let after = match as_text(head, &vars) {
        Ok(text) => text,
        Err(message) => return Rendered::Failed(message),
    };
    let Some(base) = base else {
        return Rendered::New(cut(&after, max_lines));
    };
    // A base that cannot render these vars (an input the pull request adds) diffs from empty,
    // with the reason as its only line.
    let before = as_text(base, &vars).unwrap_or_else(|message| format!("(base: {message})\n"));
    if before == after {
        Rendered::Same
    } else {
        Rendered::Changed(unified(&before, &after, max_lines))
    }
}

/// The rendered messages as plain text, each under its role. A prompt with no `role()` is one
/// user message, shown without a heading so that the common case reads as the prompt itself.
fn as_text(prompt: &CompiledPrompt, vars: &Value) -> Result<String, String> {
    let messages = prompt.render_messages(vars).map_err(|e| e.to_string())?;
    if let [only] = messages.as_slice()
        && only.role.as_str() == "user"
    {
        return Ok(with_newline(only.content.clone()));
    }
    let mut text = String::new();
    for message in messages {
        let _ = writeln!(text, "[{}]", message.role.as_str());
        text.push_str(&with_newline(message.content));
    }
    Ok(text)
}

fn with_newline(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

/// What travels with the render and changed: the settings a caller configures its client from.
fn settings(before: &PromptMeta, after: &PromptMeta) -> Vec<String> {
    let mut changed = Vec::new();
    let mut field = |name: &str, b: String, a: String| {
        if b != a {
            changed.push(format!("`{name}`: {b} → {a}"));
        }
    };
    let show = |value: Option<String>| value.map_or_else(|| "unset".into(), |v| format!("`{v}`"));
    field(
        "model",
        show(before.model.clone()),
        show(after.model.clone()),
    );
    field(
        "temperature",
        show(before.temperature.map(|t| t.to_string())),
        show(after.temperature.map(|t| t.to_string())),
    );
    for key in before
        .config
        .keys()
        .chain(after.config.keys())
        .collect::<BTreeSet<_>>()
    {
        let pick = |meta: &PromptMeta| {
            meta.config
                .get(key)
                .map(|v| serde_json::to_string(v).unwrap_or_default())
        };
        field(
            &format!("config.{key}"),
            show(pick(before)),
            show(pick(after)),
        );
    }
    field(
        "superseded_by",
        show(before.superseded_by.clone()),
        show(after.superseded_by.clone()),
    );
    let names = |meta: &PromptMeta| {
        let list: Vec<&str> = meta.inputs.names().collect();
        if list.is_empty() {
            "none".to_string()
        } else {
            format!("`{}`", list.join("`, `"))
        }
    };
    if before.inputs != after.inputs {
        let (b, a) = (names(before), names(after));
        if b == a {
            changed.push(format!(
                "`inputs`: {a}, with a changed type, default or `optional`"
            ));
        } else {
            changed.push(format!("`inputs`: {b} → {a}"));
        }
    }
    changed
}

/// A unified diff with three lines of context, cut after `max_lines` lines.
fn unified(before: &str, after: &str, max_lines: usize) -> String {
    let diff = TextDiff::from_lines(before, after);
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header("base", "head")
        .to_string();
    cut(&text, max_lines)
}

fn cut(text: &str, max_lines: usize) -> String {
    let total = text.lines().count();
    if total <= max_lines {
        return text.to_string();
    }
    let mut kept: String = text
        .lines()
        .take(max_lines)
        .flat_map(|line| [line, "\n"])
        .collect();
    let _ = writeln!(kept, "… {} more lines", total - max_lines);
    kept
}

// ── the report ──────────────────────────────────────────────────────────────────────────

impl Review {
    fn regressions(&self) -> usize {
        self.prompts
            .iter()
            .flat_map(|p| &p.cases)
            .filter(|c| c.regressed())
            .count()
    }

    fn broken(&self) -> usize {
        self.prompts.iter().filter(|p| p.broken.is_some()).count()
            + self
                .deployments
                .as_ref()
                .map_or(0, |d| usize::from(d.broken.is_some()))
    }

    fn blocking(&self) -> bool {
        self.regressions() > 0 || self.broken() > 0
    }

    fn count(&self, change: Change) -> usize {
        self.prompts.iter().filter(|p| p.change == change).count()
    }

    fn headline(&self) -> String {
        let mut parts = vec![
            plural(
                self.count(Change::Modified),
                "prompt changed",
                "prompts changed",
            ),
            format!("{} added", self.count(Change::Added)),
            format!("{} removed", self.count(Change::Removed)),
        ];
        if self.deployments.is_some() {
            parts.push("deployments changed".into());
        }
        let regressions = self.regressions();
        if regressions > 0 {
            parts.push(plural(regressions, "case regressed", "cases regressed"));
        }
        let broken = self.broken();
        if broken > 0 {
            parts.push(plural(
                broken,
                "file does not compile",
                "files do not compile",
            ));
        }
        parts.join(" · ")
    }

    fn markdown(&self) -> String {
        let mut report = format!("{MARKER}\n## promptfs review\n\n");
        let icon = if self.blocking() { "❌" } else { "✅" };
        let _ = writeln!(report, "{icon} {}\n", self.headline());
        if self.prompts.is_empty() && self.deployments.is_none() {
            let _ = writeln!(
                report,
                "No prompt, eval case or `{DEPLOYMENTS_PATH}` changed ({} prompts unchanged).",
                self.unchanged
            );
            return report;
        }

        let mut sections = Vec::new();
        if let Some(deployments) = &self.deployments {
            sections.push(deployments.markdown());
        }
        for prompt in &self.prompts {
            sections.push(prompt.markdown());
        }
        let mut cut_at = None;
        for (index, section) in sections.iter().enumerate() {
            if report.len() + section.len() > MAX_REPORT {
                cut_at = Some(index);
                break;
            }
            report.push_str(section);
        }
        if let Some(index) = cut_at {
            let _ = writeln!(
                report,
                "\n_The report stops here to stay within GitHub's comment size: {} more \
                 section(s). Run `promptfs diff` locally for all of it._",
                sections.len() - index
            );
        }
        if self.unchanged > 0 {
            let _ = writeln!(report, "\n<sub>{} prompts unchanged.</sub>", self.unchanged);
        }
        report
    }
}

impl DeploymentsReview {
    fn markdown(&self) -> String {
        let mut section = format!("### `{DEPLOYMENTS_PATH}`\n\n");
        if let Some(broken) = &self.broken {
            let _ = writeln!(section, "❌ Does not load: {}\n", inline(broken));
        }
        section.push_str(&fenced("diff", &self.diff));
        section
    }
}

impl PromptReview {
    fn markdown(&self) -> String {
        let label = match self.change {
            Change::Added => "added",
            Change::Removed => "removed",
            Change::Modified => "changed",
        };
        let mut section = format!("### `{}` · {label}\n\n", self.address);
        if self.change == Change::Removed {
            let _ = writeln!(section, "`{}` was deleted.\n", self.path);
            return section;
        }
        if let Some(broken) = &self.broken {
            let _ = writeln!(section, "❌ Does not compile: {}\n", inline(broken));
            return section;
        }
        if self.fixed {
            section.push_str("✅ Compiles again; the base did not.\n\n");
        }
        if !self.settings.is_empty() {
            section.push_str("**Settings**\n\n");
            for line in &self.settings {
                let _ = writeln!(section, "- {line}");
            }
            section.push('\n');
        }
        if let Some(note) = &self.cases_note {
            let _ = writeln!(section, "{}\n", note.replace(['\r', '\n'], " "));
            return section;
        }
        if self.cases.is_empty() {
            section.push_str("The eval file has no cases.\n\n");
            return section;
        }

        section.push_str("| Case | Base | Head | Render |\n|---|---|---|---|\n");
        for case in &self.cases {
            let base = case.base.unwrap_or("—");
            let head = if case.regressed() {
                format!("**{}** ⚠️", case.head)
            } else {
                case.head.to_string()
            };
            let render = match &case.rendered {
                Rendered::Same => "unchanged",
                Rendered::Changed(_) => "changed",
                Rendered::New(_) => "new",
                Rendered::Failed(_) => "fails",
            };
            let _ = writeln!(
                section,
                "| {} | {base} | {head} | {render} |",
                table_cell(&case.name)
            );
        }
        section.push('\n');

        for case in &self.cases {
            if let Some(message) = case.head_message.as_ref().filter(|_| case.head != "PASS") {
                let _ = writeln!(
                    section,
                    "- `{}`: {}",
                    case.name.replace('`', "'"),
                    inline(message)
                );
            }
        }
        if self
            .cases
            .iter()
            .any(|c| c.head != "PASS" && c.head_message.is_some())
        {
            section.push('\n');
        }

        for case in &self.cases {
            let (summary, body, language) = match &case.rendered {
                Rendered::Same => continue,
                Rendered::Changed(diff) => ("render diff", diff, "diff"),
                Rendered::New(text) => ("render", text, "text"),
                Rendered::Failed(message) => ("render fails", message, "text"),
            };
            let _ = writeln!(
                section,
                "<details><summary>{}: {summary}</summary>\n",
                html(&case.name)
            );
            section.push_str(&fenced(language, body));
            section.push_str("</details>\n\n");
        }
        section
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A code block whose fence is longer than any run of backticks inside it, so that a prompt
/// containing Markdown cannot close the block early.
fn fenced(language: &str, body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let mut block = format!("{fence}{language}\n{body}");
    if !body.ends_with('\n') {
        block.push('\n');
    }
    let _ = writeln!(block, "{fence}\n");
    block
}

/// One line of prose from a message that may hold newlines or Markdown.
fn inline(text: &str) -> String {
    let flat = text.replace(['\r', '\n'], " ");
    format!("`{}`", flat.replace('`', "'"))
}

fn table_cell(text: &str) -> String {
    html(text).replace('|', "\\|")
}

fn html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests;
