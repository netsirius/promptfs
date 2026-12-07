//! `promptfs eval`: runs the test cases an author keeps next to each prompt, so that a
//! pull request that changes a prompt shows whether it still does what its cases say. See D-041.
//!
//! Offline by default. Without `--live` the output under test is the rendered prompt itself,
//! produced by the core exactly as an SDK would produce it (invariant 8), and nothing runs but
//! this process. `--live` is the one switch that lets a case reach a model, through the
//! author's own command (see [`provider`]).

mod assertion;
mod provider;
mod report;
mod spec;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use promptfs_core::CompiledPrompt;
use serde_json::{Value, json};

use crate::cli::{self, INVALID, OK, PROMPT_SUFFIX, PROMPTS_DIR, USAGE, USAGE_ERROR};
use assertion::Checked;
use report::{AssertionResult, CaseResult, Run, Status, SuiteResult};
use spec::{Case, Provider, Suite};

pub(crate) const EVAL_SUFFIX: &str = ".eval.yaml";

/// Where a report goes: a file, or stdout for `-`.
const STDOUT: &str = "-";

struct Options {
    target: PathBuf,
    junit: Option<String>,
    json: Option<String>,
    live: bool,
    filter: Option<String>,
    show_output: bool,
}

/// Runs `eval` with `args` (after the subcommand). Exit codes as in [`cli`]: 0 every case
/// passed or was skipped, 1 a case failed or errored or an eval file is invalid, 2 usage.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            let _ = err.write_all(USAGE.as_bytes());
            return USAGE_ERROR;
        }
    };
    let (root, files) = match discover(&options.target) {
        Ok(found) => found,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return USAGE_ERROR;
        }
    };

    let started = SystemTime::now();
    let clock = Instant::now();
    let mut suites = Vec::new();
    let mut invalid = Vec::new();
    for file in &files {
        match load(&root, file) {
            Ok((prompt_address, eval_path, prompt, suite)) => {
                let result = run_suite(&prompt_address, &eval_path, &prompt, &suite, &options);
                if !result.cases.is_empty() {
                    suites.push(result);
                }
            }
            Err(message) => invalid.push(message),
        }
    }
    let run = Run {
        suites,
        started,
        duration: clock.elapsed(),
    };

    // A report on stdout owns stdout; the human summary moves to stderr so the two never mix.
    let to_stdout = [&options.junit, &options.json]
        .iter()
        .any(|r| r.as_deref() == Some(STDOUT));
    let mut summary = if files.is_empty() {
        format!("eval: no *{EVAL_SUFFIX} files found\n")
    } else {
        report::text(&run)
    };
    for message in &invalid {
        summary.push_str(message);
        summary.push('\n');
    }
    let _ = if to_stdout {
        err.write_all(summary.as_bytes())
    } else {
        out.write_all(summary.as_bytes())
    };

    let mut write_failed = false;
    if let Some(target) = &options.junit {
        write_failed |= !emit(target, &report::junit(&run), out, err);
    }
    if let Some(target) = &options.json {
        let json = serde_json::to_string_pretty(&report::ctrf(&run)).unwrap_or_default() + "\n";
        write_failed |= !emit(target, &json, out, err);
    }

    if write_failed {
        USAGE_ERROR
    } else if invalid.is_empty() && run.counts().ok() {
        OK
    } else {
        INVALID
    }
}

fn emit(target: &str, content: &str, out: &mut dyn Write, err: &mut dyn Write) -> bool {
    let written = if target == STDOUT {
        out.write_all(content.as_bytes())
    } else {
        fs::write(target, content)
    };
    written
        .map_err(|e| writeln!(err, "error: cannot write {target}: {e}"))
        .is_ok()
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        target: PathBuf::from("."),
        junit: None,
        json: None,
        live: false,
        filter: None,
        show_output: false,
    };
    let mut target = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = |flag: &str| {
            rest.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--live" => options.live = true,
            "--show-output" => options.show_output = true,
            "--junit" => options.junit = Some(value("--junit")?),
            "--json" => options.json = Some(value("--json")?),
            "--filter" => options.filter = Some(value("--filter")?),
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            path if target.is_none() => target = Some(PathBuf::from(path)),
            _ => return Err("eval takes one directory or eval file".into()),
        }
    }
    if options.junit.as_deref() == Some(STDOUT) && options.json.as_deref() == Some(STDOUT) {
        return Err("only one report can go to stdout".into());
    }
    if let Some(target) = target {
        options.target = target;
    }
    Ok(options)
}

/// The repository root paths are named from, and the eval files to run, sorted.
fn discover(target: &Path) -> Result<(PathBuf, Vec<PathBuf>), String> {
    if target.is_file() {
        if !target.to_string_lossy().ends_with(EVAL_SUFFIX) {
            return Err(format!("{} is not a *{EVAL_SUFFIX} file", target.display()));
        }
        return Ok((PathBuf::new(), vec![target.to_path_buf()]));
    }
    let prompts = target.join(PROMPTS_DIR);
    if !prompts.is_dir() {
        return Err(format!(
            "{} has no {PROMPTS_DIR}/ directory",
            target.display()
        ));
    }
    let mut files = Vec::new();
    cli::collect_files(&prompts, EVAL_SUFFIX, &mut files).map_err(|e| e.to_string())?;
    files.sort();
    Ok((target.to_path_buf(), files))
}

/// Reads an eval file and the prompt beside it. Returns the prompt's address, the eval file's
/// repo path, the compiled prompt and the parsed suite.
fn load(root: &Path, file: &Path) -> Result<(String, String, CompiledPrompt, Suite), String> {
    let eval_path = cli::repo_path(root, file);
    let source = cli::read_utf8(file).map_err(|e| format!("{eval_path}: {e}"))?;
    let dir = file.parent().unwrap_or(Path::new("."));
    let suite = spec::parse(&eval_path, dir, &source)?;

    let stem = eval_path.strip_suffix(EVAL_SUFFIX).unwrap_or(&eval_path);
    let prompt_path = format!("{stem}{PROMPT_SUFFIX}");
    let prompt_file = file.with_file_name(format!(
        "{}{PROMPT_SUFFIX}",
        file.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(EVAL_SUFFIX))
            .unwrap_or_default()
    ));
    let prompt_source = cli::read_utf8(&prompt_file)
        .map_err(|e| format!("{eval_path}: its prompt {prompt_path}: {e}"))?;
    let prompt =
        CompiledPrompt::compile(&prompt_path, &prompt_source).map_err(|e| cli::chain(&e))?;
    Ok((address(stem), eval_path, prompt, suite))
}

/// `prompts/support/classifier` → `support/classifier`; a path outside `prompts/` keeps its name.
fn address(stem: &str) -> String {
    let marker = format!("{PROMPTS_DIR}/");
    let after = match stem.rfind(&format!("/{marker}")) {
        Some(at) => &stem[at + marker.len() + 1..],
        None => stem.strip_prefix(&marker).unwrap_or(stem),
    };
    after.to_string()
}

fn run_suite(
    prompt_address: &str,
    eval_path: &str,
    prompt: &CompiledPrompt,
    suite: &Suite,
    options: &Options,
) -> SuiteResult {
    let selected = |case: &Case| match &options.filter {
        None => true,
        Some(text) => prompt_address.contains(text.as_str()) || case.name.contains(text.as_str()),
    };
    let cases = suite
        .cases
        .iter()
        .filter(|case| selected(case))
        .map(|case| run_case(prompt_address, prompt, suite, case, options))
        .collect();
    SuiteResult {
        prompt: prompt_address.to_string(),
        file: eval_path.to_string(),
        cases,
    }
}

fn run_case(
    prompt_address: &str,
    prompt: &CompiledPrompt,
    suite: &Suite,
    case: &Case,
    options: &Options,
) -> CaseResult {
    let clock = Instant::now();
    let mut result = CaseResult {
        name: case.name.clone(),
        status: Status::Passed,
        duration: Default::default(),
        score: None,
        message: None,
        assertions: Vec::new(),
        output: None,
    };

    let output = match produce(prompt_address, prompt, case, options.live) {
        Produced::Output(output) => output,
        Produced::Skipped(why) => {
            result.status = Status::Skipped;
            result.message = Some(why);
            return result;
        }
        Produced::Error(why) => {
            result.status = Status::Errored;
            result.message = Some(why);
            result.duration = clock.elapsed();
            return result;
        }
    };

    for assertion in &case.assertions {
        let label = assertion.label();
        let judged = match assertion.rubric() {
            Some(_) if !options.live => AssertionResult {
                label,
                status: Status::Skipped,
                score: None,
                reason: Some("llm-rubric needs --live".into()),
            },
            Some(rubric) => grade(suite, &output, rubric, assertion.threshold, label),
            None => match assertion.check(&output) {
                Checked::Pass => AssertionResult {
                    label,
                    status: Status::Passed,
                    score: Some(1.0),
                    reason: None,
                },
                Checked::Fail(reason) => AssertionResult {
                    label,
                    status: Status::Failed,
                    score: Some(0.0),
                    reason: Some(reason),
                },
            },
        };
        result.assertions.push(judged);
    }

    conclude(&mut result, case);
    if options.show_output {
        result.output = Some(output);
    }
    result.duration = clock.elapsed();
    result
}

enum Produced {
    Output(String),
    Skipped(String),
    Error(String),
}

/// The output a case's assertions check: the render, or what the provider made of it.
fn produce(prompt_address: &str, prompt: &CompiledPrompt, case: &Case, live: bool) -> Produced {
    // Only the core's Display is kept: it names a missing input and never a value (D-029).
    let body = match prompt.render(&case.vars) {
        Ok(body) => body,
        Err(e) => return Produced::Error(e.to_string()),
    };
    let Provider::Command { argv, timeout } = &case.provider else {
        return Produced::Output(body);
    };
    if !live {
        return Produced::Skipped("its provider runs a command; pass --live to run it".into());
    }
    let messages = match prompt.render_messages(&case.vars) {
        Ok(messages) => messages,
        Err(e) => return Produced::Error(e.to_string()),
    };
    let meta = prompt.meta();
    let request = json!({
        "prompt": body,
        "messages": messages
            .iter()
            .map(|m| json!({ "role": m.role.as_str(), "content": m.content }))
            .collect::<Vec<_>>(),
        "model": meta.model,
        "temperature": meta.temperature,
        "config": serde_json::to_value(&meta.config).unwrap_or(Value::Null),
        "prompt_name": prompt_address,
        "purpose": "generate",
    });
    match provider::call(argv, *timeout, &request) {
        Ok(output) => Produced::Output(output),
        Err(why) => Produced::Error(why),
    }
}

fn grade(
    suite: &Suite,
    output: &str,
    rubric: &str,
    threshold: Option<f64>,
    label: String,
) -> AssertionResult {
    let Some(Provider::Command { argv, timeout }) = &suite.grader else {
        unreachable!("spec::parse refuses llm-rubric without a grader command");
    };
    let graded = provider::call(argv, *timeout, &provider::grading_request(output, rubric))
        .and_then(|printed| provider::parse_grade(&printed));
    match graded {
        Err(why) => AssertionResult {
            label,
            status: Status::Errored,
            score: None,
            reason: Some(why),
        },
        Ok(grade) => {
            let score = grade.score.unwrap_or(if grade.pass { 1.0 } else { 0.0 });
            let pass = match threshold {
                Some(t) => score >= t,
                None => grade.pass,
            };
            AssertionResult {
                label,
                status: if pass { Status::Passed } else { Status::Failed },
                score: Some(score),
                // The grader's reason may quote the output; it is shown only on failure, and
                // the grader is the author's own program run under --live.
                reason: (!pass).then(|| grade.reason.unwrap_or_else(|| "graded as failing".into())),
            }
        }
    }
}

/// The case's verdict from its assertions: any error errors it; with a `threshold`, the weighted
/// mean score decides; otherwise every judged assertion must pass. Skipped assertions do not
/// count, and a case whose every assertion was skipped is skipped.
fn conclude(result: &mut CaseResult, case: &Case) {
    let judged: Vec<(f64, &AssertionResult)> = case
        .assertions
        .iter()
        .zip(&result.assertions)
        .filter(|(_, r)| r.status != Status::Skipped)
        .map(|(a, r)| (a.weight, r))
        .collect();
    let errored = judged
        .iter()
        .filter(|(_, r)| r.status == Status::Errored)
        .count();
    let failed = judged
        .iter()
        .filter(|(_, r)| r.status == Status::Failed)
        .count();

    if errored > 0 {
        result.status = Status::Errored;
        result.message = Some(format!("{errored} assertion(s) could not be judged"));
    } else if judged.is_empty() && !case.assertions.is_empty() {
        result.status = Status::Skipped;
        result.message = Some("every assertion needs --live".into());
    } else if let Some(threshold) = case.threshold {
        let total: f64 = judged.iter().map(|(w, _)| w).sum();
        let score = if total == 0.0 {
            1.0
        } else {
            judged
                .iter()
                .map(|(w, r)| w * r.score.unwrap_or(0.0))
                .sum::<f64>()
                / total
        };
        result.score = Some(score);
        if score < threshold {
            result.status = Status::Failed;
            result.message = Some(format!(
                "score {score:.2} is below the threshold {threshold}"
            ));
        }
    } else if failed > 0 {
        result.status = Status::Failed;
        result.message = Some(format!("{failed} of {} assertion(s) failed", judged.len()));
    }
}

/// One case of an eval file, run offline: what `diff` lines up across the base and the head of
/// a pull request (D-045). `vars` are the case's, `verdict` is `PASS`, `FAIL`, `ERROR` or `SKIP`.
pub(crate) struct OfflineCase {
    pub name: String,
    pub vars: serde_json::Map<String, Value>,
    pub verdict: &'static str,
    pub message: Option<String>,
}

/// Parses `eval_file` and runs every case against `prompt` offline, exactly as `eval` without
/// `--live` does. The error is the eval file's own problem, named by its repo path.
pub(crate) fn run_offline(
    root: &Path,
    eval_file: &Path,
    prompt_address: &str,
    prompt: &CompiledPrompt,
) -> Result<Vec<OfflineCase>, String> {
    let eval_path = cli::repo_path(root, eval_file);
    let source = cli::read_utf8(eval_file).map_err(|e| format!("{eval_path}: {e}"))?;
    let dir = eval_file.parent().unwrap_or(Path::new("."));
    let suite = spec::parse(&eval_path, dir, &source)?;
    let options = Options {
        target: root.to_path_buf(),
        junit: None,
        json: None,
        live: false,
        filter: None,
        show_output: false,
    };
    Ok(suite
        .cases
        .iter()
        .map(|case| {
            let result = run_case(prompt_address, prompt, &suite, case, &options);
            OfflineCase {
                name: case.name.clone(),
                vars: case.vars.clone(),
                verdict: result.status.word(),
                message: result.message,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests;
