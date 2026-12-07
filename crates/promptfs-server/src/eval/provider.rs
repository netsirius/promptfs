//! Command providers: the only way `eval` reaches a model, and only under `--live`.
//!
//! PromptFS holds no provider keys and links no HTTP client (D-012). A provider is the
//! author's own program: it reads one JSON request on stdin, calls whatever model it likes with
//! keys from its own environment, and prints the model's answer on stdout. The request goes on
//! stdin rather than in an argument because an argument shows up in `ps` (D-036). See D-041.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

/// How often a running provider is checked for exit. Small next to any model call.
const POLL: Duration = Duration::from_millis(10);

/// Runs `argv` with `request` on stdin and returns its stdout. Its stderr is inherited: it is
/// the author's program writing to the author's terminal. An error names the program and how
/// it failed, never what it printed.
pub fn call(argv: &[String], timeout: Duration, request: &Value) -> Result<String, String> {
    let program = &argv[0];
    let mut child = Command::new(program)
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("provider `{program}` did not start: {e}"))?;

    // Writer and reader on their own threads: a provider that answers before reading all of
    // stdin would otherwise deadlock against a full pipe.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let payload = request.to_string();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(payload.as_bytes());
    });
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (sender, received) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("provider `{program}`: {e}"))?
        {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "provider `{program}` timed out after {}s",
                timeout.as_secs()
            ));
        }
        thread::sleep(POLL);
    };
    let _ = writer.join();
    if !status.success() {
        return Err(format!("provider `{program}` exited with {status}"));
    }
    let bytes = received
        .recv()
        .map_err(|_| format!("provider `{program}`: stdout was lost"))?
        .map_err(|e| format!("provider `{program}`: {e}"))?;
    let mut output = String::from_utf8(bytes)
        .map_err(|_| format!("provider `{program}` printed invalid UTF-8"))?;
    // `print()` in every language adds one: it is the program's, not the model's.
    if output.ends_with('\n') {
        output.pop();
        if output.ends_with('\r') {
            output.pop();
        }
    }
    Ok(output)
}

/// What the grader must print: promptfoo's grading result. `score` defaults to 1 or 0.
#[derive(Debug, Deserialize)]
pub struct Grade {
    pub pass: bool,
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// The rubric instructions, after promptfoo's default grading prompt so a grader written for
/// one tool answers the other.
const GRADER_SYSTEM: &str = "You are grading output according to a user-specified rubric. \
If the statement in the rubric is true, then the output passes the test. You respond with a \
JSON object with this structure: {\"reason\": string, \"pass\": boolean, \"score\": number}, \
where score is between 0 and 1. Respond with the JSON object only.";

/// Builds the request the grader receives: the same shape as a provider's, so one script can
/// serve as both.
pub fn grading_request(output: &str, rubric: &str) -> Value {
    let user = format!("<Output>\n{output}\n</Output>\n<Rubric>\n{rubric}\n</Rubric>");
    json!({
        "prompt": format!("{GRADER_SYSTEM}\n\n{user}"),
        "messages": [
            { "role": "system", "content": GRADER_SYSTEM },
            { "role": "user", "content": user },
        ],
        "purpose": "grade",
    })
}

/// Parses what the grader printed. Models wrap JSON in code fences; the first object counts.
pub fn parse_grade(printed: &str) -> Result<Grade, String> {
    let start = printed
        .find('{')
        .ok_or("the grader printed no JSON object")?;
    let mut stream = serde_json::Deserializer::from_str(&printed[start..]).into_iter::<Grade>();
    let grade = stream
        .next()
        .ok_or("the grader printed no JSON object")?
        .map_err(|e| format!("the grader's answer is not a grade ({e})"))?;
    if let Some(score) = grade.score
        && !(0.0..=1.0).contains(&score)
    {
        return Err("the grader's score is not between 0 and 1".into());
    }
    Ok(grade)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn the_request_arrives_on_stdin_and_stdout_is_the_output() {
        let output = call(
            &sh("cat"),
            Duration::from_secs(5),
            &json!({ "prompt": "hi" }),
        )
        .unwrap();
        assert_eq!(output, r#"{"prompt":"hi"}"#);
    }

    #[test]
    fn a_failing_provider_is_named_without_its_output() {
        let error = call(
            &sh("echo SECRET-OUTPUT; exit 3"),
            Duration::from_secs(5),
            &json!({}),
        )
        .unwrap_err();
        assert!(error.contains("exited"), "{error}");
        assert!(!error.contains("SECRET-OUTPUT"), "{error}");
    }

    #[test]
    fn a_hung_provider_is_killed_at_the_timeout() {
        let started = Instant::now();
        let error = call(&sh("sleep 30"), Duration::from_millis(200), &json!({})).unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_grade_is_found_inside_a_code_fence() {
        let grade =
            parse_grade("```json\n{\"pass\": true, \"score\": 0.9, \"reason\": \"polite\"}\n```")
                .unwrap();
        assert!(grade.pass);
        assert_eq!(grade.score, Some(0.9));
        assert!(parse_grade("yes").is_err());
        assert!(parse_grade("{\"pass\": true, \"score\": 7}").is_err());
    }
}
