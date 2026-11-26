//! Antigravity (`agy`) headless runner.
//!
//! `agy -p --output-format stream-json` prints one event per line: `init` names
//! the conversation, `step_update` carries tool calls and answer fragments, and
//! `result` ends the turn. A headless tool denial exits 0; the em-dash sentence
//! on stderr is what turns that into 125.

use serde::Deserialize;
use serde_json::Value;

use crate::cli::Invocation;
use crate::error::Error;
use crate::id::Provider;
use crate::tier;

use super::proc::{self, KillStyle, Report, map_effort, take_prompt};

const DENIAL_NEEDLE: &str = "no output produced \u{2014} a tool required the \"";

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    Init {
        conversation_id: String,
    },
    StepUpdate {
        step_update: StepUpdate,
    },
    Result {
        result: Outcome,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct StepUpdate {
    step_type: String,
    text_delta: Option<String>,
}

#[derive(Deserialize)]
struct Outcome {
    status: String,
    #[serde(default)]
    response: String,
    error: Option<String>,
    /// Present only when the turn ended early.
    finished_reason: Option<String>,
    structured_output: Option<Value>,
}

pub fn run(invocation: &Invocation) -> Result<i32, Error> {
    let prompt = take_prompt(invocation)?.ok_or_else(|| {
        Error::new(
            2,
            "empty prompt (pass a prompt argument or pipe one via stdin)",
        )
    })?;
    let schema = match &invocation.schema {
        Some(schema) => Some(proc::load_schema_literal(schema)?),
        None => None,
    };
    let (argv, note) = plan(invocation, &prompt, schema.as_deref())?;
    proc::write_effort_note(&note);
    let timeout = proc::timeout_duration(invocation.timeout_secs)?;
    let captured = match proc::launch_or_note(
        "agy",
        proc::capture(
            &argv,
            invocation.cwd.as_deref(),
            timeout,
            KillStyle::TermThenKill,
            &mut session_id,
        ),
    ) {
        Ok(captured) => captured,
        Err(code) => return Ok(code),
    };
    let mut report = proc::keep_timeout(
        present_gemini(&captured.stdout, &captured.stderr, captured.code),
        captured.timed_out,
        invocation.timeout_secs,
    );
    // A run that dies before `init` can still be resumed by the id it was given.
    if captured.session_id.is_none()
        && let Some(id) = invocation.resume.as_deref().filter(|id| !id.is_empty())
    {
        report.after_stderr.push_str(&format!("SESSION_ID={id}\n"));
    }
    proc::emit_report(&report, captured.session_id.as_deref());
    Ok(report.code)
}

fn session_id(line: &str) -> Option<String> {
    match serde_json::from_str(line) {
        Ok(Event::Init { conversation_id }) => Some(conversation_id),
        _ => None,
    }
}

fn plan(
    invocation: &Invocation,
    prompt: &str,
    schema: Option<&str>,
) -> Result<(Vec<String>, Option<String>), Error> {
    let resolved = tier::resolve(
        invocation.provider,
        invocation.tier,
        invocation.model.as_deref(),
        invocation.effort.as_deref(),
    )?;
    let verbatim = proc::effort_verbatim(invocation, &resolved.effort)?;
    let (mut argv, note) = gemini_argv(
        invocation,
        resolved.model.as_deref(),
        &resolved.effort,
        prompt,
        verbatim.as_deref(),
    );
    if let Some(schema) = schema {
        proc::push_pair(&mut argv, "--json-schema", schema);
    }
    Ok((argv, note))
}

pub(crate) fn cli_model(invocation: &Invocation) -> Result<Option<String>, Error> {
    let (argv, _) = plan(invocation, "", None)?;
    Ok(proc::model_arg(&argv))
}

pub(super) fn gemini_argv(
    invocation: &Invocation,
    resolved_model: Option<&str>,
    resolved_effort: &str,
    prompt: &str,
    verbatim: Option<&str>,
) -> (Vec<String>, Option<String>) {
    let (model, effort_flag, note) = gemini_model(
        invocation.model.as_deref(),
        invocation.effort.is_some(),
        invocation.agent.is_some(),
        resolved_model,
        resolved_effort,
        verbatim,
    );
    let mut argv = vec![
        "agy".to_string(),
        "-p".to_string(),
        prompt.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--print-timeout".to_string(),
        print_timeout(invocation.timeout_secs),
    ];
    if let Some(model) = &model {
        proc::push_pair(&mut argv, "--model", model);
    }
    if let Some(effort) = &effort_flag {
        proc::push_pair(&mut argv, "--effort", effort);
    }
    if let Some(agent) = &invocation.agent {
        proc::push_pair(&mut argv, "--agent", agent);
    }
    if let Some(resume) = &invocation.resume {
        proc::push_pair(&mut argv, "--conversation", resume);
    }
    if invocation.continue_session {
        argv.push("-c".to_string());
    }
    argv.push("--dangerously-skip-permissions".to_string());
    if invocation.sandbox {
        argv.push("--sandbox".to_string());
    }
    for directory in &invocation.add_dir {
        let directory = directory.to_string_lossy();
        proc::push_pair(&mut argv, "--add-dir", &directory);
    }
    (argv, note)
}

fn gemini_model(
    user_model: Option<&str>,
    user_set_effort: bool,
    agent: bool,
    resolved_model: Option<&str>,
    resolved_effort: &str,
    verbatim: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    if agent && user_model.is_none() {
        return effort_flag(resolved_effort, verbatim);
    }
    let Some(model) = user_model.or(resolved_model) else {
        return effort_flag(resolved_effort, verbatim);
    };
    // flash / argon and the unsuffixed family names are bases. The effort
    // belongs in the slug. agy rejects --effort beside a suffixed model.
    if let Some(base) = family_base(model) {
        let (wire, note) = map_effort(Provider::Gemini, None, resolved_effort, verbatim);
        return (Some(format!("{base}-{wire}")), None, note);
    }
    // A user -m that already names the effort is kept. Dropping the word
    // they typed would look like crew accepted it.
    if user_model.is_some() && baked_base(model).is_some() {
        let note = user_set_effort
            .then(|| format!("[crew] effort {resolved_effort} ignored; {model} already sets it"));
        return (Some(model.to_string()), None, note);
    }
    if let Some(base) = baked_base(model) {
        let (wire, note) = map_effort(Provider::Gemini, Some(model), resolved_effort, verbatim);
        return (Some(format!("{base}-{wire}")), None, note);
    }
    let (wire, note) = map_effort(Provider::Gemini, Some(model), resolved_effort, verbatim);
    (Some(model.to_string()), Some(wire), note)
}

fn effort_flag(
    resolved_effort: &str,
    verbatim: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let (wire, note) = map_effort(Provider::Gemini, None, resolved_effort, verbatim);
    (None, Some(wire), note)
}

fn family_base(model: &str) -> Option<&'static str> {
    match model {
        "flash" | "gemini-3.8-flash" => Some("gemini-3.8-flash"),
        "argon" | "gemini-4-argon" => Some("gemini-4-argon"),
        "hydrogen" | "gemini-4-hydrogen" => Some("gemini-4-hydrogen"),
        "neon" | "gemini-4-neon" => Some("gemini-4-neon"),
        _ => None,
    }
}

fn baked_base(model: &str) -> Option<&str> {
    for suffix in ["-low", "-medium", "-high", "-xhigh"] {
        if let Some(base) = model.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some(base);
        }
    }
    None
}

/// agy must hit its own deadline before crew kills the process group.
/// Also the floor, so a short run still gets a usable print timeout.
const PRINT_TIMEOUT_MARGIN_SECS: i64 = 10;

fn print_timeout(secs: f64) -> String {
    let whole = if secs.is_finite() {
        secs.trunc().clamp(0.0, i64::MAX as f64) as i64
    } else {
        0
    };
    format!(
        "{}s",
        (whole - PRINT_TIMEOUT_MARGIN_SECS).max(PRINT_TIMEOUT_MARGIN_SECS)
    )
}

pub(super) fn present_gemini(stdout: &str, stderr: &str, rc: i32) -> Report {
    let mut outcome = None;
    let mut partial = String::new();
    // Text outside the event stream is a diagnostic, like stderr.
    let mut said = stderr.to_string();
    for line in stdout.lines() {
        match serde_json::from_str(line) {
            Ok(Event::Result { result }) => outcome = Some(result),
            Ok(Event::StepUpdate { step_update }) => {
                if step_update.step_type == "agent_response" {
                    partial.push_str(step_update.text_delta.as_deref().unwrap_or(""));
                }
            }
            Ok(Event::Init { .. } | Event::Other) => {}
            Err(_) => {
                said.push_str(line);
                said.push('\n');
            }
        }
    }
    if !said.is_empty() && !said.ends_with('\n') {
        said.push('\n');
    }
    let (code, note) = judge_gemini(outcome.as_ref(), &said, rc);
    if let Some(error) = outcome.as_ref().and_then(|o| o.error.as_deref())
        && !said.contains(error)
    {
        said.push_str(&format!("[crew] agy: {error}\n"));
    }
    said.push_str(&note);
    // A killed run has no `result`, or one with an empty response.
    let answer = match outcome {
        Some(Outcome {
            structured_output: Some(value),
            ..
        }) => match value {
            Value::String(text) => text,
            value => format!("{value:#}"),
        },
        Some(Outcome { response, .. }) if !response.trim().is_empty() => response,
        _ => partial,
    };
    Report {
        code,
        before_stderr: said,
        stdout: format!("{}\n", answer.trim()),
        after_stderr: String::new(),
    }
}

fn judge_gemini(outcome: Option<&Outcome>, said: &str, rc: i32) -> (i32, String) {
    if outcome.and_then(|o| o.finished_reason.as_deref()) == Some("print_timeout") {
        let note = "[crew] agy hit its print timeout (124). Raise -t for genuinely long tasks.\n";
        return (124, note.to_string());
    }
    if let Some(tool) = denial_tool(said).filter(|_| rc == 0) {
        let note = format!(
            "[crew] tool '{tool}' auto-denied by headless permission checks (125). Allow it in ~/.gemini/antigravity-cli/settings.json under permissions.allow — e.g. \"read_file(*)\" or \"command(ls *)\" (args need the ' *' wildcard).\n"
        );
        return (125, note);
    }
    let status = outcome.map(|o| o.status.as_str());
    if rc == 0 && status == Some("SUCCESS") {
        return (0, String::new());
    }
    // The response is left out: an answer may talk about quotas itself.
    let error = outcome.and_then(|o| o.error.as_deref()).unwrap_or("");
    let failure = format!("{error}\n{said}");
    if proc::looks_like_usage_limit(&failure) {
        let message = if error.is_empty() { said } else { error };
        return (
            proc::USAGE_LIMIT_EXIT,
            proc::usage_limit_line("gemini", message),
        );
    }
    if rc != 0 {
        return (rc, String::new());
    }
    let status = status.unwrap_or("no result event");
    (
        125,
        format!("[crew] agy run is incomplete (125): {status}\n"),
    )
}

fn denial_tool(clean: &str) -> Option<&str> {
    let mut start = 0;
    while let Some(relative) = clean[start..].find(DENIAL_NEEDLE) {
        let name_at = start + relative + DENIAL_NEEDLE.len();
        let Some(end) = clean[name_at..].find('"') else {
            break;
        };
        let name = &clean[name_at..name_at + end];
        if !name.is_empty() && name.chars().all(|ch| ch == '_' || ch.is_alphanumeric()) {
            return Some(name);
        }
        start = name_at + end + 1;
        if start > clean.len() {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::proc::{bare, flag, has, map_effort};

    /// Same margin `print_timeout` subtracts, written out so this test
    /// fails if the argv stops using that rule.
    fn expected_print_timeout(secs: f64) -> String {
        let whole = secs.trunc() as i64;
        format!(
            "{}s",
            (whole - PRINT_TIMEOUT_MARGIN_SECS).max(PRINT_TIMEOUT_MARGIN_SECS)
        )
    }

    #[test]
    fn argv_bakes_effort_into_the_slug() {
        let invocation = bare(Provider::Gemini);
        let (argv, note) = gemini_argv(
            &invocation,
            Some("gemini-3.8-flash-medium"),
            "medium",
            "hello",
            None,
        );
        let print_timeout = expected_print_timeout(invocation.timeout_secs);
        assert!(note.is_none());
        assert_eq!(
            argv,
            [
                "agy",
                "-p",
                "hello",
                "--output-format",
                "stream-json",
                "--print-timeout",
                print_timeout.as_str(),
                "--model",
                "gemini-3.8-flash-medium",
                "--dangerously-skip-permissions",
            ]
        );

        let mut invocation = bare(Provider::Gemini);
        invocation.timeout_secs = 15.0;
        invocation.model = Some("flash".to_string());
        invocation.effort = Some("max".to_string());
        let (wire, expected_note) = map_effort(Provider::Gemini, None, "max", None);
        let (argv, note) = gemini_argv(&invocation, Some("flash"), "max", "hello", None);
        let print_timeout = expected_print_timeout(invocation.timeout_secs);
        let slug = format!("gemini-3.8-flash-{wire}");
        assert_eq!(flag(&argv, "--model"), Some(slug.as_str()));
        assert_eq!(flag(&argv, "--print-timeout"), Some(print_timeout.as_str()));
        assert!(!has(&argv, "--effort"));
        assert_eq!(note, expected_note);

        invocation.model = Some("argon".to_string());
        invocation.effort = None;
        let (wire, _) = map_effort(Provider::Gemini, None, "medium", None);
        let (argv, note) = gemini_argv(&invocation, Some("argon"), "medium", "hello", None);
        let slug = format!("gemini-4-argon-{wire}");
        assert_eq!(flag(&argv, "--model"), Some(slug.as_str()));
        assert!(note.is_none());
        assert!(!has(&argv, "--effort"));

        invocation.model = Some("hydrogen".to_string());
        invocation.effort = None;
        let (argv, _) = gemini_argv(&invocation, Some("hydrogen"), "medium", "hello", None);
        assert_eq!(flag(&argv, "--model"), Some("gemini-4-hydrogen-medium"));
        assert!(!has(&argv, "--effort"));

        invocation.model = Some("neon".to_string());
        invocation.effort = None;
        let (argv, note) = gemini_argv(&invocation, Some("neon"), "medium", "hello", None);
        assert_eq!(flag(&argv, "--model"), Some("gemini-4-neon-medium"));
        assert!(note.is_none());
        assert!(!has(&argv, "--effort"));

        invocation.model = None;
        invocation.effort = Some("high".to_string());
        let (argv, note) = gemini_argv(&invocation, Some("gemini-4-neon"), "high", "hello", None);
        assert_eq!(flag(&argv, "--model"), Some("gemini-4-neon-high"));
        assert!(note.is_none());
        assert!(!has(&argv, "--effort"));

        invocation.model = Some("gemini-4-hydrogen-xhigh".to_string());
        invocation.effort = Some("max".to_string());
        let (argv, note) = gemini_argv(
            &invocation,
            Some("gemini-4-hydrogen-xhigh"),
            "max",
            "hello",
            None,
        );
        assert_eq!(flag(&argv, "--model"), Some("gemini-4-hydrogen-xhigh"));
        assert!(!has(&argv, "--effort"));
        assert!(note.unwrap().contains("already sets it"));

        let (argv, _) = plan(&invocation, "hello", Some("{\"type\":\"object\"}")).unwrap();
        assert_eq!(flag(&argv, "--output-format"), Some("stream-json"));
        assert_eq!(flag(&argv, "--json-schema"), Some("{\"type\":\"object\"}"));

        let baked = "gemini-3.8-flash-high";
        invocation.model = Some(baked.to_string());
        invocation.effort = Some("max".to_string());
        let (argv, note) = gemini_argv(&invocation, Some(baked), "max", "hello", None);
        assert_eq!(flag(&argv, "--model"), Some(baked));
        assert!(!has(&argv, "--effort"));
        assert_eq!(
            note.as_deref(),
            Some("[crew] effort max ignored; gemini-3.8-flash-high already sets it")
        );

        invocation.model = None;
        invocation.effort = Some("high".to_string());
        let (wire, _) = map_effort(Provider::Gemini, None, "high", None);
        let (argv, note) = gemini_argv(
            &invocation,
            Some("gemini-3.8-flash-low"),
            "high",
            "hello",
            None,
        );
        let slug = format!("gemini-3.8-flash-{wire}");
        assert_eq!(flag(&argv, "--model"), Some(slug.as_str()));
        assert!(!has(&argv, "--effort"));
        assert!(note.is_none());

        invocation.model = Some("gemini-3.8-flash".to_string());
        invocation.effort = Some("high".to_string());
        let (argv, note) =
            gemini_argv(&invocation, Some("gemini-3.8-flash"), "high", "hello", None);
        let slug = format!("gemini-3.8-flash-{wire}");
        assert_eq!(flag(&argv, "--model"), Some(slug.as_str()));
        assert!(!has(&argv, "--effort"));
        assert!(note.is_none());

        invocation.model = Some("other-model".to_string());
        let (argv, _) = gemini_argv(&invocation, Some("other-model"), "high", "hello", None);
        assert_eq!(flag(&argv, "--model"), Some("other-model"));
        assert_eq!(flag(&argv, "--effort"), Some(wire.as_str()));

        invocation.model = None;
        invocation.effort = None;
        invocation.agent = Some("reviewer".to_string());
        let (argv, _) = gemini_argv(
            &invocation,
            Some("gemini-3.8-flash-high"),
            "high",
            "hello",
            None,
        );
        assert!(!has(&argv, "--model"));
        assert_eq!(flag(&argv, "--effort"), Some(wire.as_str()));
        assert_eq!(flag(&argv, "--agent"), Some("reviewer"));

        invocation.agent = None;
        invocation.sandbox = true;
        invocation.add_dir = vec!["~/notes".into()];
        let (argv, _) = gemini_argv(
            &invocation,
            Some("gemini-3.8-flash-medium"),
            "medium",
            "hello",
            None,
        );
        assert!(has(&argv, "--dangerously-skip-permissions"));
        assert!(has(&argv, "--sandbox"));
        assert_eq!(flag(&argv, "--add-dir"), Some("~/notes"));
        assert_eq!(argv[2], "hello");
    }

    #[test]
    fn result_event_decides_the_answer_and_the_exit_code() {
        let step = |delta: &str| {
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"{delta}"}}}}"#
            )
        };
        let stream = |result: &str| {
            format!(
                "{}\n{}\n{{\"event\":\"result\",\"result\":{result}}}\n",
                step("par"),
                step("tial")
            )
        };
        let run = |result: &str, stderr: &str, rc| present_gemini(&stream(result), stderr, rc);

        let ok = run(r#"{"status":"SUCCESS","response":"pong\n"}"#, "", 0);
        assert_eq!((ok.code, ok.stdout.as_str()), (0, "pong\n"));
        let schema = r#"{"status":"SUCCESS","response":"{\"n\":7}","structured_output":{"n":7}}"#;
        assert_eq!(run(schema, "", 0).stdout, "{\n  \"n\": 7\n}\n");

        let interrupted = r#"{"status":"ERROR","response":"","error":"interrupted","finished_reason":"interrupted"}"#;
        let report = run(interrupted, "", 143);
        assert_eq!((report.code, report.stdout.as_str()), (143, "partial\n"));
        let killed = present_gemini(&step("half"), "", 0);
        assert_eq!((killed.code, killed.stdout.as_str()), (125, "half\n"));
        let waiting = run(r#"{"status":"WAITING","response":"?"}"#, "", 0);
        assert_eq!(waiting.code, 125);

        let slow = r#"{"status":"ERROR","response":"started","error":"print timeout after 8s","finished_reason":"print_timeout"}"#;
        assert_eq!(run(slow, "", 3).code, 124);

        let quota = r#"{"status":"ERROR","response":"","error":"You have exhausted your quota on this model.","finished_reason":"error"}"#;
        let report = run(quota, "", 3);
        assert_eq!(report.code, 75);
        assert!(report.before_stderr.contains("[crew] gemini usage limit:"));
        let broken = r#"{"status":"ERROR","response":"quota docs","error":"model unreachable","finished_reason":"error"}"#;
        let report = run(broken, "AGY_ERROR: {\"status\":\"UNAVAILABLE\"}\n", 3);
        assert_eq!(report.code, 3);
        assert!(report.before_stderr.contains("AGY_ERROR"));
        assert!(report.before_stderr.contains("model unreachable"));

        let denied = "jetski: no output produced \u{2014} a tool required the \"command\" permission that headless mode cannot prompt for, so it was auto-denied.\n";
        let report = run(r#"{"status":"SUCCESS","response":""}"#, denied, 0);
        assert_eq!(report.code, 125);
        assert!(report.before_stderr.contains("tool 'command' auto-denied"));

        let plain = present_gemini("authentication required\n", "", 1);
        assert_eq!(plain.code, 1);
        assert!(plain.before_stderr.contains("authentication required"));
    }
}
