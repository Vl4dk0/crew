#![allow(clippy::collapsible_if)]

pub mod filter;
pub mod inbox;
pub mod models;
pub mod process;
pub mod steps;
pub mod store;
pub mod supervisor;

use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::cli::parse_command;
use crate::error::Error;
use models::{RunRecord, Status, status_of, validate_run_name};
use process::is_process_alive;
use store::{load_record, open_safe_read, run_dir, runs_dir, save_record, tail_lines};

/// A job the supervisor has not started yet.
pub struct NewJob {
    pub name: String,
    /// Built-in provider or custom agent. The supervisor re-execs `crew` with this word.
    pub provider: String,
    pub note: Option<String>,
    pub after: Option<String>,
    pub trailing: Vec<String>,
}

pub(crate) fn current_iso() -> String {
    let now = SystemTime::now();
    let duration = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs();
    let nanos = duration.subsec_nanos();

    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let days = secs / 86400;

    let z = days as i64 + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mon = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mon <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        year,
        mon,
        d,
        h,
        m,
        s,
        nanos / 1000
    )
}

pub fn parse_iso_time(s: &str) -> Option<SystemTime> {
    // Basic parser for RFC3339 timestamps e.g. 2026-10-20T20:00:00.000000Z
    let parts: Vec<&str> = s.split('T').collect();
    if parts.len() != 2 {
        return None;
    }
    let date_parts: Vec<u64> = parts[0].split('-').filter_map(|p| p.parse().ok()).collect();
    let time_clean = parts[1].trim_end_matches('Z');
    let time_sub: Vec<&str> = time_clean.split('.').collect();
    let hms: Vec<u64> = time_sub[0]
        .split(':')
        .filter_map(|p| p.parse().ok())
        .collect();

    if date_parts.len() != 3 || hms.len() != 3 {
        return None;
    }

    let y = date_parts[0];
    let m = date_parts[1];
    let d = date_parts[2];

    // Howard Hinnant days from civil date
    let y_adj = if m <= 2 { y - 1 } else { y } as i64;
    let m_adj = if m <= 2 { m + 9 } else { m - 3 };
    let era = (if y_adj >= 0 { y_adj } else { y_adj - 399 }) / 400;
    let yoe = (y_adj - era * 400) as u64;
    let doy = (153 * m_adj + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe as i64 - 719468;

    let secs = (days as u64) * 86400 + hms[0] * 3600 + hms[1] * 60 + hms[2];
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

fn format_age(created_at: &str) -> String {
    if let Some(t) = parse_iso_time(created_at) {
        if let Ok(elapsed) = SystemTime::now().duration_since(t) {
            return format_span(elapsed);
        }
    }
    "?".to_string()
}

/// One unit, rounded down: `42s`, `16m`, `3h`, `2d`.
fn format_span(span: Duration) -> String {
    let secs = span.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

/// Drop the prompt. Tier and effort stay, because the supervisor re-execs them.
///
/// The prompt is stored in prompt.bin and passed as `-` on stdin. Treating the
/// first bare word as the prompt would throw away `fast` or `high`.
fn extract_flags(trailing: &[String], prompt_is_positional: bool) -> Vec<String> {
    if !prompt_is_positional {
        return trailing.to_vec();
    }

    let mut flags = Vec::new();
    let mut i = 0;
    let mut tier_open = true;
    let mut effort_open = true;
    let mut prompt_removed = false;

    while i < trailing.len() {
        let token = &trailing[i];
        if token == "--" {
            if !prompt_removed && i + 1 < trailing.len() {
                i += 2;
                prompt_removed = true;
                continue;
            }
            flags.push(token.clone());
            i += 1;
            continue;
        }

        if token.starts_with('-') && token != "-" {
            flags.push(token.clone());
            let takes_val = crate::cli::takes_flag_value(token);
            if takes_val && !token.contains('=') {
                i += 1;
                if i < trailing.len() {
                    flags.push(trailing[i].clone());
                }
            }
            i += 1;
            continue;
        }

        if tier_open && crate::tier::parse_name(token).is_some() {
            tier_open = false;
            flags.push(token.clone());
            i += 1;
            continue;
        }
        if effort_open && crate::id::EFFORTS.contains(&token.as_str()) {
            tier_open = false;
            effort_open = false;
            flags.push(token.clone());
            i += 1;
            continue;
        }
        if !prompt_removed {
            prompt_removed = true;
            i += 1;
            continue;
        }
        flags.push(token.clone());
        i += 1;
    }

    flags
}

pub fn run(job: NewJob) -> Result<i32, Error> {
    run_internal(job, None, None)
}

fn run_internal(
    job: NewJob,
    parent: Option<String>,
    resume_session: Option<String>,
) -> Result<i32, Error> {
    if !validate_run_name(&job.name) {
        return Err(Error::new(
            2,
            format!(
                "invalid run name {} (must match ^[a-z0-9][a-z0-9._-]{{0,63}}$)",
                job.name
            ),
        ));
    }

    let dir = run_dir(&job.name);
    if dir.exists() {
        return Err(Error::new(2, format!("run {} already exists", job.name)));
    }
    filter::prune_old();

    if let Some(ref after_name) = job.after {
        if after_name == &job.name {
            return Err(Error::new(
                2,
                format!("job {} cannot wait for itself", job.name),
            ));
        }
        if !validate_run_name(after_name) || !run_dir(after_name).join("run.json").is_file() {
            return Err(Error::new(2, format!("unknown --after job {}", after_name)));
        }
        let _ = load_record(after_name)?;
    }

    let invocation = parse_command(&job.provider, &job.trailing)?;
    // Store the slug the child CLI is given, not the tier word. `ls` used to
    // scan args for `-m`, which is absent when the user passed a tier.
    let model = crate::providers::cli_model(&invocation)?;

    // Separate flags from prompt bytes
    let (flags, prompt_bytes) = if let Some(ref p) = invocation.prompt {
        if p == "-" {
            if std::io::stdin().is_terminal() {
                return Err(Error::new(2, "cannot read prompt from terminal stdin"));
            }
            let mut buf = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut buf);
            if buf.is_empty() {
                return Err(Error::new(2, "empty prompt"));
            }
            (extract_flags(&job.trailing, true), buf)
        } else {
            let buf = p.as_bytes().to_vec();
            if buf.is_empty() {
                return Err(Error::new(2, "empty prompt"));
            }
            (extract_flags(&job.trailing, true), buf)
        }
    } else {
        if std::io::stdin().is_terminal() {
            return Err(Error::new(2, "cannot read prompt from terminal stdin"));
        }
        let mut buf = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut buf);
        if buf.is_empty() {
            return Err(Error::new(2, "empty prompt"));
        }
        (extract_flags(&job.trailing, false), buf)
    };

    let cwd = invocation
        .cwd
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
        .to_string_lossy()
        .to_string();

    let dir = store::create_run_dir(&job.name)?;
    struct StartGuard {
        dir: Option<PathBuf>,
        child: Option<std::process::Child>,
    }
    impl StartGuard {
        fn disarm(&mut self) {
            self.dir = None;
            self.child = None;
        }
    }
    impl Drop for StartGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(dir) = self.dir.take() {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
    let mut guard = StartGuard {
        dir: Some(dir.clone()),
        child: None,
    };

    // Write prompt.bin
    fs::write(dir.join("prompt.bin"), &prompt_bytes)
        .map_err(|e| Error::new(2, format!("failed to write prompt: {}", e)))?;

    let mut record = RunRecord {
        name: job.name.clone(),
        provider: job.provider.clone(),
        model,
        args: flags,
        cwd,
        note: job.note,
        after: job.after,
        skip_reason: None,
        parent,
        resume_session,
        created_at: current_iso(),
        started_at: None,
        finished_at: None,
        supervisor_pid: None,
        supervisor_start: None,
        wrapper_pid: None,
        session_id: None,
        exit_code: None,
        stopped: false,
    };

    save_record(&job.name, &record)?;

    // Spawn detached supervisor daemon with setsid in pre_exec.
    // Keep it gated on stdin until run.json is committed with its pid/start time.
    let current_exe = std::env::current_exe()
        .map_err(|e| Error::new(127, format!("failed to find current exe: {}", e)))?;

    let mut child = unsafe {
        Command::new(current_exe)
            .arg("--supervise")
            .arg(&job.name)
            .env("CREW_SUPERVISE_SYNC", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()
            .map_err(|e| Error::new(127, format!("failed to spawn supervisor: {}", e)))?
    };

    let sup_pid = child.id();
    let sup_stdin = child.stdin.take();
    guard.child = Some(child);

    record.supervisor_pid = Some(sup_pid);
    record.supervisor_start = process::get_process_lstart(sup_pid);
    save_record(&job.name, &record)?;

    let mut stdin = sup_stdin.ok_or_else(|| Error::new(127, "missing supervisor sync pipe"))?;
    stdin
        .write_all(b"G")
        .and_then(|()| stdin.flush())
        .map_err(|e| Error::new(127, format!("supervisor failed before starting: {e}")))?;
    drop(stdin);
    guard.disarm();

    crate::outln!("{}", job.name);
    Ok(0)
}

pub(crate) fn status_of_job(name: &str, rec: &mut RunRecord) -> Status {
    if rec.exit_code.is_some() {
        return status_of(rec, false);
    }
    let alive = is_process_alive(
        rec.supervisor_pid.unwrap_or(0),
        rec.supervisor_start.as_deref(),
    );
    if !alive
        && let Ok(fresh) = load_record(name)
        && fresh.exit_code.is_some()
    {
        *rec = fresh;
        return status_of(rec, false);
    }
    status_of(rec, alive)
}

pub fn ls(words: &[String], json: bool) -> Result<i32, Error> {
    let filter = filter::LsFilter::parse(words)?;
    let r_dir = runs_dir();
    if !r_dir.is_dir() {
        if json {
            crate::outln!("[]");
        } else {
            crate::outln!("No runs yet.");
        }
        return Ok(0);
    }

    let mut records = Vec::new();
    if let Ok(entries) = fs::read_dir(&r_dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Ok(mut rec) = load_record(&name) {
                    let status = status_of_job(&name, &mut rec);
                    if filter.matches(status, filter::status_age(&rec, status)) {
                        records.push((rec, status));
                    }
                }
            }
        }
    }

    if records.is_empty() {
        if json {
            crate::outln!("[]");
        } else {
            crate::outln!("No matching runs.");
        }
        return Ok(0);
    }

    // Sort chronologically ascending
    records.sort_by(|a, b| a.0.created_at.cmp(&b.0.created_at));

    if json {
        let mut json_arr = Vec::new();
        for (rec, status) in records {
            let mut val = serde_json::to_value(&rec).unwrap();
            val["status"] = serde_json::Value::String(status.as_str().to_string());
            json_arr.push(val);
        }
        crate::outln!("{}", serde_json::to_string_pretty(&json_arr).unwrap());
    } else {
        if !crate::outln!(
            "{:<14}  {:<8}  {:<10}  {:<24}  {:<5}",
            "NAME",
            "STATUS",
            "WRAPPER",
            "MODEL",
            "AGE"
        ) {
            return Ok(0);
        }
        for (rec, status) in records {
            if !crate::outln!(
                "{:<14}  {:<8}  {:<10}  {:<24}  {:<5}",
                rec.name,
                status.as_str(),
                rec.provider,
                listed_model(&rec),
                format_age(&rec.created_at)
            ) {
                return Ok(0);
            }
        }
    }

    Ok(0)
}

pub fn show(name: &str, json: bool) -> Result<i32, Error> {
    let mut rec = load_record(name)?;
    let status = status_of_job(name, &mut rec);

    if json {
        let mut val = serde_json::to_value(&rec).unwrap();
        val["status"] = serde_json::Value::String(status.as_str().to_string());
        val["messages"] = serde_json::Value::Array(
            delivered_messages(name)?
                .into_iter()
                .map(|(kind, at)| serde_json::json!({"kind": kind, "at": at}))
                .collect(),
        );
        crate::outln!("{}", serde_json::to_string_pretty(&val).unwrap());
    } else {
        crate::outln!("run: {}", rec.name);
        crate::outln!("status: {}", status.as_str());
        crate::outln!("provider: {}", rec.provider);
        crate::outln!("model: {}", listed_model(&rec));
        crate::outln!("args: {:?}", rec.args);
        crate::outln!("cwd: {}", rec.cwd);
        if let Some(ref note) = rec.note {
            crate::outln!("note: {}", note);
        }
        if let Some(ref after) = rec.after {
            crate::outln!("after: {}", after);
        }
        if let Some(ref reason) = rec.skip_reason {
            crate::outln!("skip_reason: {}", reason);
        }
        if let Some(ref parent) = rec.parent {
            crate::outln!("parent: {}", parent);
        }
        if let Some(ref res) = rec.resume_session {
            crate::outln!("resume_session: {}", res);
        }
        crate::outln!("created_at: {}", rec.created_at);
        if let Some(ref s) = rec.started_at {
            crate::outln!("started_at: {}", s);
        }
        if let Some(ref f) = rec.finished_at {
            crate::outln!("finished_at: {}", f);
        }
        if let Some(code) = rec.exit_code {
            crate::outln!("exit_code: {}", code);
        }
        if let Some(ref sid) = rec.session_id {
            crate::outln!("session_id: {}", sid);
        }
        for (kind, at) in delivered_messages(name)? {
            if !crate::outln!("message: {kind} {at}") {
                return Ok(0);
            }
        }
    }

    Ok(0)
}

fn delivered_messages(name: &str) -> Result<Vec<(String, String)>, Error> {
    Ok(inbox::delivered(&run_dir(name))?
        .into_iter()
        .filter_map(|item| {
            item.delivered_at
                .map(|at| (item.kind.as_str().to_string(), at))
        })
        .collect())
}

/// `-` when the record has no model. Old records and grok-without-`-m` both qualify.
fn listed_model(record: &RunRecord) -> &str {
    record.model.as_deref().unwrap_or("-")
}

pub fn result(name: &str) -> Result<i32, Error> {
    let mut rec = load_record(name)?;
    let status = status_of_job(name, &mut rec);

    if status == Status::Running {
        return Err(Error::new(2, format!("run {} is still running", name)));
    }
    if status == Status::Waiting {
        return Err(Error::new(2, format!("run {} is waiting", name)));
    }
    if status == Status::Lost {
        return Err(Error::new(3, format!("run {} is lost", name)));
    }

    let stdout_path = run_dir(name).join("stdout");
    if stdout_path.is_file() {
        let mut file = open_safe_read(&stdout_path)?;
        let mut out = Vec::new();
        file.read_to_end(&mut out)
            .map_err(|e| Error::new(2, format!("failed to read stdout: {}", e)))?;
        crate::out::write_stdout(&out);
    }

    if status == Status::Stopped {
        return Ok(130);
    }
    if status == Status::Skipped {
        return Ok(rec.exit_code.unwrap_or(1));
    }

    Ok(rec.exit_code.unwrap_or(0))
}

pub fn log(name: &str, lines: usize) -> Result<i32, Error> {
    let mut rec = load_record(name)?;
    let status = status_of_job(name, &mut rec);

    let stderr_path = run_dir(name).join("stderr");
    if !stderr_path.is_file() {
        if status == Status::Running {
            return Err(Error::new(
                2,
                format!("{} is running and stderr missing", name),
            ));
        }
        if status == Status::Waiting {
            return Err(Error::new(
                2,
                format!("{} is waiting and stderr missing", name),
            ));
        }
        if status == Status::Lost {
            return Err(Error::new(
                3,
                format!("{} is lost and stderr missing", name),
            ));
        }
    }

    let output = tail_lines(&stderr_path, lines)?;
    if !crate::out!("{}", output) {
        return Ok(0);
    }
    let stdout_path = run_dir(name).join("stdout");
    if stdout_path.is_file()
        && let Ok(kept) = tail_lines(&stdout_path, lines)
        && !kept.trim().is_empty()
    {
        crate::out!("{kept}");
    }
    Ok(0)
}

pub fn peek(name: &str) -> Result<i32, Error> {
    if !run_dir(name).join("run.json").is_file() {
        return Err(Error::new(2, format!("run {name} does not exist")));
    }
    let mut rec = load_record(name)?;
    if !crate::out!("{}", tail_lines(&run_dir(name).join("steps"), 15)?) {
        return Ok(0);
    }
    let status = status_of_job(name, &mut rec);
    if status != Status::Running {
        crate::outln!("status: {}", status.as_str());
    }
    Ok(0)
}

/// `wait` wakes at each full multiple of this that a running job stays silent.
const STALL_AFTER: Duration = Duration::from_secs(15 * 60);
/// Exit codes of `wait` itself. A job's own 90 or 91 is returned as 1.
const EXIT_TIME_PASSED: i32 = 90;
const EXIT_STALLED: i32 = 91;

/// A job `wait` is blocked on, as it looked on the last poll.
struct Unfinished {
    record: RunRecord,
    status: Status,
    /// Time since the last step, or since the start when there is none.
    quiet: Duration,
    /// `quiet` as it was when this `wait` began.
    quiet_at_begin: Duration,
}

impl Unfinished {
    fn new(record: RunRecord, status: Status, began: SystemTime) -> Self {
        let last_step = fs::symlink_metadata(run_dir(&record.name).join("steps"))
            .and_then(|meta| meta.modified())
            .ok();
        let silent_since = last_step
            .or_else(|| parse_iso_time(record.started_at.as_ref().unwrap_or(&record.created_at)))
            .unwrap_or(began);
        Self {
            record,
            status,
            quiet: silent_since.elapsed().unwrap_or_default(),
            quiet_at_begin: began.duration_since(silent_since).unwrap_or_default(),
        }
    }

    fn stalled(&self) -> bool {
        self.status == Status::Running && self.quiet >= STALL_AFTER
    }

    /// The silence reached its next mark during this `wait`.
    fn wakes(&self) -> bool {
        let marks = |quiet: Duration| quiet.as_secs() / STALL_AFTER.as_secs();
        self.status == Status::Running && marks(self.quiet) > marks(self.quiet_at_begin)
    }

    fn print(&self) -> Result<(), Error> {
        let name = &self.record.name;
        if self.status == Status::Waiting {
            crate::outln!(
                "{name}: waiting {} for {}",
                format_span(since(&self.record.created_at)),
                self.record.after.as_deref().unwrap_or("?")
            );
            return Ok(());
        }
        let ran = format_span(since(
            self.record
                .started_at
                .as_ref()
                .unwrap_or(&self.record.created_at),
        ));
        let steps = tail_lines(&run_dir(name).join("steps"), 5)?;
        let quiet = format_span(self.quiet);
        if self.stalled() {
            let minutes = self.quiet.as_secs() / 60;
            crate::outln!("{name}: stalled, no new step for {minutes}m (running {ran})");
        } else if steps.is_empty() {
            crate::outln!("{name}: running {ran}, no step yet");
        } else {
            crate::outln!("{name}: running {ran}, last step {quiet} ago");
        }
        for step in steps.lines() {
            crate::outln!("  {step}");
        }
        Ok(())
    }
}

fn since(iso: &str) -> Duration {
    parse_iso_time(iso)
        .and_then(|at| at.elapsed().ok())
        .unwrap_or_default()
}

/// Block until the jobs finish, the time limit passes, or one stalls. Never stops a job.
pub fn wait(
    names: &[String],
    minutes: Option<u64>,
    any: bool,
    timeout_secs: Option<u64>,
) -> Result<i32, Error> {
    if names.is_empty() {
        return Ok(0);
    }

    for name in names {
        if !run_dir(name).join("run.json").is_file() {
            return Err(Error::new(2, format!("run {} does not exist", name)));
        }
    }

    let start = Instant::now();
    let began = SystemTime::now();
    let limit = minutes.map(|m| Duration::from_secs(m.saturating_mul(60)));
    let timeout = timeout_secs.map(Duration::from_secs);

    let mut pending: Vec<String> = names.to_vec();
    let mut done: Vec<(String, i32)> = Vec::new();

    loop {
        let mut unfinished = Vec::new();
        let mut i = 0;
        while i < pending.len() {
            let name = &pending[i];
            if let Ok(mut rec) = load_record(name) {
                let status = status_of_job(name, &mut rec);
                if matches!(status, Status::Running | Status::Waiting) {
                    unfinished.push(Unfinished::new(rec, status, began));
                } else {
                    let mut code = match status {
                        Status::Stopped => 130,
                        Status::Lost => {
                            crate::errln!("[crew] {name} was lost: no exit recorded");
                            1
                        }
                        // Every other finished status has a recorded exit.
                        _ => rec.exit_code.unwrap_or(1),
                    };
                    if matches!(code, EXIT_TIME_PASSED | EXIT_STALLED) {
                        crate::errln!("[crew] {name} exited {code}; wait returns 1");
                        code = 1;
                    }

                    if any {
                        crate::outln!("{}", name);
                        return Ok(code);
                    }

                    done.push((name.clone(), code));
                    pending.remove(i);
                    continue;
                }
            }
            i += 1;
        }

        if pending.is_empty() {
            // Find first non-zero in original argument order
            for name in names {
                if let Some((_, code)) = done.iter().find(|(n, _)| n == name) {
                    if *code != 0 {
                        return Ok(*code);
                    }
                }
            }
            return Ok(0);
        }

        let wake = if unfinished.iter().any(Unfinished::wakes) {
            Some((EXIT_STALLED, "a job stalled"))
        } else if limit.is_some_and(|limit| start.elapsed() >= limit) {
            Some((EXIT_TIME_PASSED, "time limit passed"))
        } else {
            None
        };
        if let Some((code, reason)) = wake {
            for job in &unfinished {
                job.print()?;
            }
            crate::errln!("[crew] {reason}; unfinished jobs keep running");
            return Ok(code);
        }

        if let Some(limit) = timeout {
            if start.elapsed() >= limit {
                return Err(Error::new(4, "timed out waiting"));
            }
        }

        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn resume(name: &str, prompt: Option<String>) -> Result<i32, Error> {
    let parent = load_record(name)?;
    let session_id = parent
        .session_id
        .ok_or_else(|| Error::new(2, format!("run {} has no session id to resume", name)))?;

    let p_dir = run_dir(name);
    let lock_path = p_dir.join("resume.lock");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
        .map_err(|e| Error::new(2, format!("failed to open resume.lock: {}", e)))?;

    use std::os::unix::io::AsRawFd;
    let fd = lock_file.as_raw_fd();
    let ret = unsafe { libc::flock(fd, libc::LOCK_EX) };
    if ret != 0 {
        return Err(Error::new(2, "failed to lock resume.lock"));
    }

    struct ResumeLockGuard(std::fs::File);
    impl Drop for ResumeLockGuard {
        fn drop(&mut self) {
            let fd = self.0.as_raw_fd();
            unsafe {
                libc::flock(fd, libc::LOCK_UN);
            }
        }
    }
    let _guard = ResumeLockGuard(lock_file);

    // Determine candidate name: <base>.<N>
    let base_name = if let Some(idx) = name.rfind('.') {
        if name[idx + 1..].chars().all(|c| c.is_ascii_digit()) {
            &name[..idx]
        } else {
            name
        }
    } else {
        name
    };

    let mut n = 2;
    let mut next_name = format!("{}.{}", base_name, n);
    while run_dir(&next_name).exists() {
        n += 1;
        next_name = format!("{}.{}", base_name, n);
    }

    let provider = parent.provider.clone();

    // Build new args reusing parent args (which contain only flags!)
    let mut new_args = Vec::new();
    let mut skip_next = false;
    for arg in &parent.args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "-r" || arg == "--resume" || arg == "-C" || arg == "--cwd" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--resume=") || arg.starts_with("--cwd=") || arg.starts_with("-C") {
            continue;
        }
        if arg == "-c" || arg == "--continue" {
            continue;
        }
        new_args.push(arg.clone());
    }

    if !parent.cwd.is_empty() {
        new_args.push("-C".to_string());
        new_args.push(parent.cwd.clone());
    }

    new_args.push("-r".to_string());
    new_args.push(session_id.clone());

    if let Some(p) = prompt {
        new_args.push(p);
    }

    let new_job = NewJob {
        name: next_name,
        provider,
        note: parent.note.clone(),
        after: None,
        trailing: new_args,
    };

    run_internal(new_job, Some(name.to_string()), Some(session_id))
}

pub fn stop(name: &str) -> Result<i32, Error> {
    let rec = load_record(name)?;
    if let Some(pid) = rec.supervisor_pid {
        if is_process_alive(pid, rec.supervisor_start.as_deref()) {
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
    }
    Ok(0)
}

/// One message argument, or stdin when the argument is omitted.
fn read_message(words: &[String]) -> Result<String, Error> {
    match words {
        [] => {
            if std::io::stdin().is_terminal() {
                return Err(Error::new(2, "cannot read message from terminal stdin"));
            }
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|err| Error::new(2, format!("cannot read message from stdin: {err}")))?;
            if buf.trim().is_empty() {
                return Err(Error::new(2, "empty message"));
            }
            Ok(buf)
        }
        [one] => {
            if one.trim().is_empty() {
                return Err(Error::new(2, "empty message"));
            }
            Ok(one.clone())
        }
        _ => Err(Error::new(2, "pass at most one message")),
    }
}

fn running_job(name: &str) -> Result<RunRecord, Error> {
    if !run_dir(name).join("run.json").is_file() {
        return Err(Error::new(2, format!("run {name} does not exist")));
    }
    let mut rec = load_record(name)?;
    let status = status_of_job(name, &mut rec);
    if let Err(err) = inbox::require_running(status) {
        let message = match status {
            Status::Lost => format!("run {name} is lost"),
            Status::Waiting => format!("run {name} is waiting (not started yet)"),
            _ => format!("run {name} is not running"),
        };
        return Err(Error::new(err.code, message));
    }
    Ok(rec)
}

pub fn queue(name: &str, words: &[String]) -> Result<i32, Error> {
    let text = read_message(words)?;
    let _rec = running_job(name)?;
    inbox::append(&run_dir(name), inbox::Kind::Queue, &text)?;
    Ok(0)
}

pub fn steer(name: &str, words: &[String]) -> Result<i32, Error> {
    let text = read_message(words)?;
    let rec = running_job(name)?;
    inbox::append(&run_dir(name), inbox::Kind::Steer, &text)?;
    // Native steer is picked up by the wrapper. Everyone else is stopped
    // mid-step by the supervisor, which says so here before that happens.
    if !supervisor::native_steer(&rec.provider) {
        crate::errln!("[crew] current step was lost");
    }
    Ok(0)
}

pub fn supervise(name: &str) -> Result<i32, Error> {
    supervisor::run_supervisor(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_trailing;
    use crate::id::Provider;
    use crate::tier::{self, Tier};

    #[test]
    fn recorded_model_is_the_cli_slug_not_the_tier_flag() {
        let gemini =
            parse_trailing(Provider::Gemini, &["smart".to_string(), "ping".to_string()]).unwrap();
        let resolved = crate::providers::cli_model(&gemini).unwrap();
        let from_tier = tier::resolve(Provider::Gemini, Some(Tier::Smart), None, None).unwrap();
        let base = from_tier.model.clone().unwrap();
        let slug = resolved.clone().unwrap();
        // The stored name is the slug agy receives. Gemini appends the effort.
        assert!(slug.starts_with(&base), "{slug} vs {base}");
        assert_ne!(slug, "smart");
        assert!(gemini.model.is_none());

        let json = r#"{
            "name": "readme-audit",
            "provider": "gemini",
            "args": ["smart"],
            "cwd": "/tmp",
            "created_at": "2026-10-24T12:38:24Z"
        }"#;
        let mut rec: RunRecord = serde_json::from_str(json).unwrap();
        assert_eq!(listed_model(&rec), "-");
        rec.model = resolved;
        assert_eq!(listed_model(&rec), slug);

        let grok = parse_trailing(Provider::Grok, &["ping".to_string()]).unwrap();
        assert_eq!(crate::providers::cli_model(&grok).unwrap(), None);
    }

    #[test]
    fn age_formatting() {
        let now_iso = current_iso();
        assert!(format_age(&now_iso).ends_with('s'));

        // Bad iso returns '?'
        assert_eq!(format_age("not-iso"), "?");
    }

    #[test]
    fn test_extract_flags() {
        let trailing = vec!["hello".to_string()];
        assert_eq!(extract_flags(&trailing, true), Vec::<String>::new());

        let trailing = vec![
            "fast".to_string(),
            "high".to_string(),
            "-m".to_string(),
            "custom".to_string(),
            "hello world".to_string(),
        ];
        assert_eq!(
            extract_flags(&trailing, true),
            vec!["fast", "high", "-m", "custom"]
        );

        let trailing = vec!["fast".to_string(), "--".to_string(), "hello".to_string()];
        assert_eq!(extract_flags(&trailing, true), vec!["fast"]);

        let trailing = vec!["fast".to_string(), "high".to_string()];
        assert_eq!(extract_flags(&trailing, false), vec!["fast", "high"]);
    }

    #[test]
    fn resume_next_name_logic() {
        let base = "task";
        assert_eq!(format!("{}.2", base), "task.2");

        let dotted = "task.2";
        let base_extracted = if let Some(idx) = dotted.rfind('.') {
            if dotted[idx + 1..].chars().all(|c| c.is_ascii_digit()) {
                &dotted[..idx]
            } else {
                dotted
            }
        } else {
            dotted
        };
        assert_eq!(base_extracted, "task");
    }

    #[test]
    fn wait_on_nonexistent_run_returns_exit_2() {
        let res = wait(
            &["nonexistent_xyz_run_12345".to_string()],
            None,
            false,
            Some(1),
        );
        assert!(res.is_err());
        let err = res.unwrap_err();
        assert_eq!(err.code, 2);
    }
}
