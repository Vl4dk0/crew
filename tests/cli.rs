use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

const CREW_BIN: &str = env!("CARGO_BIN_EXE_crew");
static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestEnv {
    root: PathBuf,
    crew_home: PathBuf,
    bin_dir: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("crew-it-{name}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let crew_home = root.join("home");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&crew_home).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        Self {
            root,
            crew_home,
            bin_dir,
        }
    }

    fn write_script(&self, name: &str, body: &str) {
        let path = self.bin_dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    fn path_env(&self) -> String {
        let orig = std::env::var("PATH").unwrap_or_default();
        format!("{}:{orig}", self.bin_dir.display())
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(CREW_BIN);
        cmd.args(args)
            .env("CREW_HOME", &self.crew_home)
            .env("PATH", self.path_env());
        cmd
    }

    fn run_with_stdin(&self, args: &[&str], stdin_data: Option<&str>) -> std::process::Output {
        let mut cmd = self.cmd(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        let mut child = cmd.spawn().expect("spawn crew");
        if let Some(data) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            let _ = stdin.write_all(data.as_bytes());
        }
        child.wait_with_output().expect("wait crew")
    }

    fn run_dir(&self, name: &str) -> PathBuf {
        self.crew_home.join("runs").join(name)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        // Best-effort cleanup of any leftover supervisors in this test's CREW_HOME.
        let runs = self.crew_home.join("runs");
        if let Ok(entries) = fs::read_dir(&runs) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let _ = self.cmd(&["job", "stop", &name]).output();
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn grok_ok_script(sleep_secs: &str, text: &str) -> String {
    format!(
        "sleep {sleep_secs}\n\
         echo '{{\"type\":\"session\",\"sessionId\":\"sess-1\"}}'\n\
         echo '{{\"type\":\"result\",\"result\":\"{text}\"}}'"
    )
}

#[test]
fn broken_pipe_exits_quietly_without_panic() {
    for args in [&["load"][..], &["models"][..], &["skill"][..]] {
        let mut child = Command::new(CREW_BIN)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn crew");
        let mut out = child.stdout.take().unwrap();
        let mut one = [0u8; 1];
        let _ = out.read(&mut one);
        // Close pipe early before the child finishes writing, like `| head -n 1`.
        drop(out);
        let output = child.wait_with_output().expect("wait crew");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "crew {args:?} failed: status={} stderr={stderr}",
            output.status
        );
        assert!(
            !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
            "crew {args:?} panicked on broken pipe: {stderr}"
        );
    }
}

#[test]
fn concurrent_job_starts_never_fail_to_commit_run_json() {
    let env = TestEnv::new("concurrent-start");
    env.write_script("grok", &grok_ok_script("0.1", "ok"));

    let total = 24usize;
    let handles: Vec<_> = (0..total)
        .map(|i| {
            let crew_home = env.crew_home.clone();
            let path = env.path_env();
            std::thread::spawn(move || {
                let name = format!("j{i}");
                let mut child = Command::new(CREW_BIN)
                    .args(["job", "run", &name, "grok", "-"])
                    .env("CREW_HOME", &crew_home)
                    .env("PATH", &path)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(b"ping").unwrap();
                let out = child.wait_with_output().unwrap();
                assert!(
                    out.status.success(),
                    "job {name} start failed: status={} stderr={}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
                name
            })
        })
        .collect();

    let names: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let mut wait_args = vec!["job", "wait"];
    for n in &names {
        wait_args.push(n);
    }
    let wait_out = env.run_with_stdin(&wait_args, None);
    assert!(
        wait_out.status.success(),
        "wait failed: stderr={}",
        String::from_utf8_lossy(&wait_out.stderr)
    );

    // Racing two starts on the exact same job name must allow one and reject the other cleanly.
    let r1 = env
        .cmd(&["job", "run", "dup", "grok", "ping"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let r2 = env
        .cmd(&["job", "run", "dup", "grok", "ping"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let o1 = r1.wait_with_output().unwrap();
    let o2 = r2.wait_with_output().unwrap();
    assert_ne!(o1.status.success(), o2.status.success());
    let wait_dup = env.run_with_stdin(&["job", "wait", "dup"], None);
    assert!(wait_dup.status.success());
    assert!(env.run_dir("dup").join("run.json").is_file());
    let _: PathBuf = Path::new(&env.crew_home).to_path_buf();
}

#[test]
fn after_unknown_and_self_exit_2_and_create_nothing() {
    let env = TestEnv::new("after-invalid");
    env.write_script("grok", &grok_ok_script("0", "ok"));

    let unknown = env.run_with_stdin(
        &["job", "run", "b", "grok", "--after", "missing", "hi"],
        None,
    );
    assert_eq!(unknown.status.code(), Some(2));
    assert!(!env.run_dir("b").exists());

    let self_ref = env.run_with_stdin(&["job", "run", "b", "grok", "--after", "b", "hi"], None);
    assert_eq!(self_ref.status.code(), Some(2));
    assert!(!env.run_dir("b").exists());
}

#[test]
fn after_chain_waits_for_queue_timeout_from_start_and_ignores_resume() {
    let env = TestEnv::new("after-chain");
    let marker = env.root.join("ran_b");
    let resume_marker = env.root.join("resume_ran");
    env.write_script(
        "grok",
        &format!(
            "echo '{{\"type\":\"session\",\"sessionId\":\"sess-1\"}}'\n\
             case \"$*\" in\n\
               *MARKER_B*)\n\
                 touch \"{}\"\n\
                 sleep 0.1\n\
                 echo '{{\"type\":\"result\",\"result\":\"from-b\"}}'\n\
                 ;;\n\
               *RESUME_FAIL*)\n\
                 touch \"{}\"\n\
                 exit 1\n\
                 ;;\n\
               *)\n\
                 sleep 0.35\n\
                 echo '{{\"type\":\"result\",\"result\":\"from-a\"}}'\n\
                 ;;\n\
             esac",
            marker.display(),
            resume_marker.display()
        ),
    );

    let out_a = env.run_with_stdin(&["job", "run", "a", "grok", "start"], None);
    assert!(out_a.status.success());

    // Queue a second turn onto `a` while `a` is still in turn 1.
    let q_a = env.run_with_stdin(&["job", "queue", "a", "second turn"], None);
    assert!(q_a.status.success());

    // `b` reads prompt from stdin and has `-t 0.6`; `a` takes ~0.7s across two turns,
    // so `b` would time out if `-t` started before `a` ended.
    let out_b = env.run_with_stdin(
        &[
            "job",
            "run",
            "b",
            "grok",
            "-C",
            env.root.to_str().unwrap(),
            "-t",
            "0.6",
            "--after",
            "a",
            "-",
        ],
        Some("MARKER_B"),
    );
    assert!(
        out_b.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    let out_c = env.run_with_stdin(&["job", "run", "c", "grok", "--after", "b", "final"], None);
    assert!(out_c.status.success());

    // `b` and `c` exist immediately as `waiting`, and `job queue`/`steer` reject them with exit 2.
    let show_b = env.run_with_stdin(&["job", "show", "b", "--json"], None);
    assert!(show_b.status.success());
    let json_b: serde_json::Value = serde_json::from_slice(&show_b.stdout).unwrap();
    assert_eq!(json_b["status"], "waiting");
    assert_eq!(json_b["after"], "a");
    assert!(!marker.exists());

    let ls_out = env.run_with_stdin(&["job", "ls"], None);
    let ls_text = String::from_utf8_lossy(&ls_out.stdout);
    assert!(ls_text.contains("waiting"), "ls:\n{ls_text}");

    let q_b = env.run_with_stdin(&["job", "queue", "b", "nope"], None);
    assert_eq!(q_b.status.code(), Some(2));
    let s_b = env.run_with_stdin(&["job", "steer", "b", "nope"], None);
    assert_eq!(s_b.status.code(), Some(2));

    // Wait for `a`'s session id to be recorded, then resume `a` into a failing `a.2`.
    // Waiter `b` must ignore `a.2` and wait only for `a` itself.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let show_a = env.run_with_stdin(&["job", "show", "a", "--json"], None);
        let v: serde_json::Value = serde_json::from_slice(&show_a.stdout).unwrap();
        if v["session_id"].as_str() == Some("sess-1") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session_id never appeared"
        );
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let res_a = env.run_with_stdin(&["job", "resume", "a", "RESUME_FAIL"], None);
    assert!(res_a.status.success());
    let wait_a2 = env.run_with_stdin(&["job", "wait", "a.2"], None);
    assert!(!wait_a2.status.success());
    assert!(resume_marker.exists());

    let wait_c = env.run_with_stdin(&["job", "wait", "c"], None);
    assert!(
        wait_c.status.success(),
        "c wait failed: code={:?} stderr={}",
        wait_c.status.code(),
        String::from_utf8_lossy(&wait_c.stderr)
    );
    assert!(marker.exists());
    let res_b = env.run_with_stdin(&["job", "result", "b"], None);
    assert_eq!(String::from_utf8_lossy(&res_b.stdout).trim(), "from-b");
}

#[test]
fn after_skips_cascade_across_failure_limit_timeout_stop_and_lost() {
    let env = TestEnv::new("after-skips");
    let never_ran = env.root.join("never_ran");
    env.write_script(
        "grok",
        &format!(
            "case \"$*\" in\n\
               *NEVER*)\n\
                 touch \"{}\"\n\
                 echo '{{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"oops\"}}'\n\
                 ;;\n\
               *FAIL*)\n\
                 exit 1\n\
                 ;;\n\
               *LIMIT*)\n\
                 echo '{{\"type\":\"error\",\"message\":\"usage limit reached\"}}'\n\
                 exit 1\n\
                 ;;\n\
               *SLEEP*)\n\
                 sleep 5\n\
                 ;;\n\
             esac",
            never_ran.display()
        ),
    );

    // 1. Failure + cascade + immediate decision for an already-ended predecessor.
    assert!(
        env.run_with_stdin(&["job", "run", "fa", "grok", "FAIL"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "fb", "grok", "--after", "fa", "NEVER"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "fc", "grok", "--after", "fb", "NEVER"],
            None
        )
        .status
        .success()
    );
    let w_fc = env.run_with_stdin(&["job", "wait", "fc"], None);
    assert!(!w_fc.status.success());
    let show_fb: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "fb", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_fb["status"], "skipped");
    let r_fb = show_fb["skip_reason"].as_str().unwrap();
    assert!(r_fb.contains("fa") && r_fb.contains("failed"), "{r_fb}");

    let show_fc: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "fc", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_fc["status"], "skipped");
    let r_fc = show_fc["skip_reason"].as_str().unwrap();
    assert!(r_fc.contains("fb") && r_fc.contains("skipped"), "{r_fc}");

    // Already-ended predecessor decides immediately.
    assert!(
        env.run_with_stdin(
            &["job", "run", "late", "grok", "--after", "fa", "NEVER"],
            None
        )
        .status
        .success()
    );
    let w_late = env.run_with_stdin(&["job", "wait", "late", "--timeout", "2"], None);
    assert_eq!(w_late.status.code(), Some(1));

    // 2. Limit (exit 75).
    assert!(
        env.run_with_stdin(&["job", "run", "la", "grok", "LIMIT"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "lb", "grok", "--after", "la", "NEVER"],
            None
        )
        .status
        .success()
    );
    assert_eq!(
        env.run_with_stdin(&["job", "wait", "lb"], None)
            .status
            .code(),
        Some(1)
    );
    let show_lb: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "lb", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_lb["status"], "skipped");
    let r_lb = show_lb["skip_reason"].as_str().unwrap();
    assert!(r_lb.contains("la") && r_lb.contains("limit"), "{r_lb}");

    // 3. Timeout (exit 124).
    assert!(
        env.run_with_stdin(&["job", "run", "ta", "grok", "-t", "0.2", "SLEEP"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "tb", "grok", "--after", "ta", "NEVER"],
            None
        )
        .status
        .success()
    );
    assert_eq!(
        env.run_with_stdin(&["job", "wait", "tb"], None)
            .status
            .code(),
        Some(1)
    );
    let show_tb: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "tb", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_tb["status"], "skipped");
    let r_tb = show_tb["skip_reason"].as_str().unwrap();
    assert!(r_tb.contains("ta") && r_tb.contains("timeout"), "{r_tb}");

    // 4. Stop predecessor -> skipped; stop waiting job -> stopped (never starts agent).
    assert!(
        env.run_with_stdin(&["job", "run", "sa", "grok", "SLEEP"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "sb", "grok", "--after", "sa", "NEVER"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "sw", "grok", "--after", "sa", "NEVER"],
            None
        )
        .status
        .success()
    );
    assert!(
        env.run_with_stdin(&["job", "stop", "sw"], None)
            .status
            .success()
    );
    assert_eq!(
        env.run_with_stdin(&["job", "wait", "sw"], None)
            .status
            .code(),
        Some(130)
    );
    let show_sw: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "sw", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_sw["status"], "stopped");

    assert!(
        env.run_with_stdin(&["job", "stop", "sa"], None)
            .status
            .success()
    );
    assert_eq!(
        env.run_with_stdin(&["job", "wait", "sb"], None)
            .status
            .code(),
        Some(1)
    );
    let show_sb: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "sb", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_sb["status"], "skipped");
    let r_sb = show_sb["skip_reason"].as_str().unwrap();
    assert!(r_sb.contains("sa") && r_sb.contains("stopped"), "{r_sb}");

    // 5. Lost predecessor (SIGKILL supervisor) -> detected and skipped without hanging.
    assert!(
        env.run_with_stdin(&["job", "run", "xa", "grok", "SLEEP"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &["job", "run", "xb", "grok", "--after", "xa", "NEVER"],
            None
        )
        .status
        .success()
    );
    let show_xa: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "xa", "--json"], None)
            .stdout,
    )
    .unwrap();
    let sup_pid = show_xa["supervisor_pid"].as_u64().unwrap() as i32;
    let wrap_pid = show_xa["wrapper_pid"].as_u64().map(|p| p as i32);
    unsafe {
        libc::kill(sup_pid, libc::SIGKILL);
        if let Some(wp) = wrap_pid {
            libc::killpg(wp, libc::SIGKILL);
        }
    }
    let w_xb = env.run_with_stdin(&["job", "wait", "xb", "--timeout", "3"], None);
    assert_eq!(w_xb.status.code(), Some(1));
    let show_xb: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "xb", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_xb["status"], "skipped");
    let r_xb = show_xb["skip_reason"].as_str().unwrap();
    assert!(r_xb.contains("xa") && r_xb.contains("lost"), "{r_xb}");
    let w_xa = env.run_with_stdin(&["job", "wait", "xa"], None);
    assert_eq!(w_xa.status.code(), Some(1));

    assert!(
        !never_ran.exists(),
        "a skipped/stopped waiter started its agent"
    );
}

#[test]
fn grok_mid_run_usage_limit_exits_75_and_skips_after() {
    let env = TestEnv::new("grok-mid-limit");
    let never_ran = env.root.join("never_ran");
    let real_limit = "Error: You\u{2019}ve reached your free Grok Build usage limit for now. Get SuperGrok for much higher limits, or try again later: https://grok.com/supergrok?referrer=grok-build";
    env.write_script(
        "grok",
        &format!(
            "case \"$*\" in\n\
               *NEVER*)\n\
                 touch \"{}\"\n\
                 echo '{{\"type\":\"result\",\"result\":\"oops\"}}'\n\
                 ;;\n\
               *LIMIT_MID*)\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-mid\"}}'\n\
                 echo '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Bash\",\"input\":{{\"cmd\":\"ls\"}}}}]}}}}'\n\
                 echo '{{\"type\":\"user\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}}]}}}}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":18,\"result\":\"\",\"stop_reason\":\"end_turn\",\"total_cost_usd\":0.941218,\"usage\":{{\"input_tokens\":100,\"output_tokens\":50}}}}'\n\
                 echo '{real_limit}' >&2\n\
                 exit 1\n\
                 ;;\n\
               *NORMAL_OK*)\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-ok\"}}'\n\
                 echo '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"The usage limit check lives in proc.rs.\"}}]}}}}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":2,\"result\":\"The usage limit check lives in proc.rs.\",\"stop_reason\":\"end_turn\"}}'\n\
                 ;;\n\
               *NORMAL_FAIL*)\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-fail\"}}'\n\
                 echo '{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"The usage limit check lives in proc.rs.\"}}]}}}}'\n\
                 echo '{{\"type\":\"result\",\"subtype\":\"success\",\"num_turns\":2,\"result\":\"The usage limit check lives in proc.rs.\",\"stop_reason\":\"end_turn\"}}'\n\
                 echo 'Error: command failed' >&2\n\
                 exit 1\n\
                 ;;\n\
             esac",
            never_ran.display()
        ),
    );

    let direct = env.run_with_stdin(&["grok", "LIMIT_MID"], None);
    assert_eq!(direct.status.code(), Some(75));
    let direct_err = String::from_utf8_lossy(&direct.stderr);
    assert!(direct_err.contains("SESSION_ID=sess-mid"), "{direct_err}");
    assert!(
        direct_err.contains("[crew] tokens=150 turns=18 cost=$0.941218"),
        "{direct_err}"
    );
    assert!(
        direct_err.contains("[crew] grok usage limit:")
            && direct_err.contains("free Grok Build usage limit"),
        "{direct_err}"
    );

    assert!(
        env.run_with_stdin(&["job", "run", "limited", "grok", "LIMIT_MID"], None)
            .status
            .success()
    );
    assert!(
        env.run_with_stdin(
            &[
                "job",
                "run",
                "afterlimited",
                "grok",
                "--after",
                "limited",
                "NEVER"
            ],
            None
        )
        .status
        .success()
    );
    assert_eq!(
        env.run_with_stdin(&["job", "wait", "limited"], None)
            .status
            .code(),
        Some(75)
    );
    let show_text =
        String::from_utf8_lossy(&env.run_with_stdin(&["job", "show", "limited"], None).stdout)
            .into_owned();
    assert!(show_text.contains("status: failed"), "{show_text}");
    assert!(show_text.contains("exit_code: 75"), "{show_text}");

    assert_eq!(
        env.run_with_stdin(&["job", "wait", "afterlimited"], None)
            .status
            .code(),
        Some(1)
    );
    let show_after: serde_json::Value = serde_json::from_slice(
        &env.run_with_stdin(&["job", "show", "afterlimited", "--json"], None)
            .stdout,
    )
    .unwrap();
    assert_eq!(show_after["status"], "skipped");
    assert_eq!(show_after["skip_reason"], "limited failed (limit, exit 75)");
    assert!(!never_ran.exists(), "skipped job ran its agent");

    let ok = env.run_with_stdin(&["grok", "NORMAL_OK"], None);
    assert_eq!(ok.status.code(), Some(0));

    let fail = env.run_with_stdin(&["grok", "NORMAL_FAIL"], None);
    assert_eq!(fail.status.code(), Some(1));
    let fail_err = String::from_utf8_lossy(&fail.stderr);
    assert!(!fail_err.contains("usage limit:"), "{fail_err}");
}

#[test]
fn wait_wakes_on_time_limit_and_stall_and_leaves_jobs_running() {
    let env = TestEnv::new("wait-wake");
    let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"make"}}]}}"#;
    // Exit 90 is also wait's own "time limit passed", so the job's 90 must not leak.
    env.write_script(
        "grok",
        &format!(
            "echo '{tool}'\nwhile [ ! -f '{}' ]; do sleep 0.1; done\nexit 90",
            env.root.join("release").display()
        ),
    );
    for args in [
        &["job", "run", "a", "grok", "go"][..],
        &["job", "run", "b", "grok", "--after", "a", "go"][..],
    ] {
        assert!(env.run_with_stdin(args, None).status.success());
    }
    let steps = env.run_dir("a").join("steps");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !steps.is_file() {
        assert!(Instant::now() < deadline, "no step written");
        std::thread::sleep(Duration::from_millis(50));
    }
    let wait = |args: &[&str]| {
        let out = env.run_with_stdin(&[&["job", "wait"], args].concat(), None);
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };

    let (code, text) = wait(&["a", "b", "0"]);
    assert_eq!(code, 90, "{text}");
    assert!(text.contains("a: running"), "{text}");
    assert!(text.contains("tool  Bash  make"), "{text}");
    assert!(text.contains("b: waiting"), "{text}");

    let step_at = |at: SystemTime| {
        let file = fs::File::options().write(true).open(&steps).unwrap();
        file.set_modified(at).unwrap();
    };
    // One second short of the 15-minute mark.
    step_at(SystemTime::now() - Duration::from_secs(15 * 60 - 1));
    let (code, text) = wait(&["b", "a", "10"]);
    assert_eq!(code, 91, "{text}");
    assert!(text.contains("a: stalled, no new step for 15m"), "{text}");
    assert!(text.contains("b: waiting"), "{text}");
    // Past a mark, the next wake is the next mark, not this one again.
    let (code, text) = wait(&["a", "0"]);
    assert_eq!(code, 90, "{text}");
    assert!(text.contains("a: stalled, no new step for 15m"), "{text}");

    step_at(SystemTime::now());
    fs::write(env.root.join("release"), "").unwrap();
    assert_eq!(wait(&["a", "10"]), (1, String::new()));
    let result = env.run_with_stdin(&["job", "result", "a"], None);
    assert_eq!(result.status.code(), Some(90));
}

/// Stands in for `agy -p <prompt> --output-format stream-json`, one outcome per prompt.
const AGY_STUB: &str = r#"
echo '{"event":"init","conversation_id":"conv-1","init":{}}'
tool() { echo "{\"event\":\"step_update\",\"step_update\":{\"step_index\":2,\"state\":\"$1\",\"step_type\":\"tool\",\"tool_name\":\"run_command\",\"tool_info\":{\"parameters\":{\"CommandLine\":\"echo probe\",\"Cwd\":\"/tmp\"}}}}"; }
result() { echo "{\"event\":\"result\",\"result\":{$1}}"; }
case "$2" in
  OK)
    tool ACTIVE
    tool DONE
    echo '{"event":"step_update","step_update":{"step_index":9,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent","subagent_info":{"subagents":[{"type_name":"self","role":"Child Runner","initial_prompt":"run"}]}}}'
    result '"status":"SUCCESS","response":"pong"' ;;
  LIMIT)
    echo 'AGY_ERROR: {"short_error":"quota","status":"RESOURCE_EXHAUSTED"}' >&2
    result '"status":"ERROR","response":"","error":"You have exhausted your quota on this model.","finished_reason":"error"'
    exit 3 ;;
  PARTIAL)
    echo 'AGY_ERROR: {"short_error":"stream broke","status":"UNAVAILABLE"}' >&2
    result '"status":"ERROR","response":"half","error":"stream broke","finished_reason":"error"'
    exit 3 ;;
  DENIED)
    echo 'jetski: no output produced — a tool required the "command" permission that headless mode cannot prompt for, so it was auto-denied.' >&2
    result '"status":"SUCCESS","response":""' ;;
  SLEEP)
    echo '{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"half"}}'
    sleep 30 ;;
esac
"#;

#[test]
fn gemini_job_records_steps_and_keeps_failure_exit_codes() {
    let env = TestEnv::new("gemini-stream");
    env.write_script("agy", AGY_STUB);

    let started = env.run_with_stdin(&["job", "run", "g", "gemini", "OK"], None);
    assert!(started.status.success());
    let done = env.run_with_stdin(&["job", "wait", "g"], None);
    assert_eq!(done.status.code(), Some(0));
    let peek = env.run_with_stdin(&["job", "peek", "g"], None);
    let peek = String::from_utf8_lossy(&peek.stdout);
    assert_eq!(peek.matches("tool  run_command  echo probe").count(), 1);
    assert!(
        peek.contains("tool  invoke_subagent  Child Runner"),
        "{peek}"
    );
    assert!(peek.contains("say  pong"), "{peek}");
    let record = fs::read_to_string(env.run_dir("g").join("run.json")).unwrap();
    assert!(record.contains("conv-1"), "{record}");

    for (prompt, code, stdout, stderr) in [
        ("LIMIT", 75, "", "[crew] gemini usage limit:"),
        ("PARTIAL", 3, "half", "AGY_ERROR"),
        ("DENIED", 125, "", "auto-denied by headless"),
        ("SLEEP", 124, "half", "timed out after 1s"),
    ] {
        let out = env.run_with_stdin(&["gemini", "-t", "1", prompt], None);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{prompt}: {err}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), stdout);
        assert!(err.contains(stderr), "{prompt}: {err}");
        assert!(err.contains("SESSION_ID=conv-1"), "{prompt}: {err}");
    }
}

/// Seconds-since-epoch as the RFC 3339 form crew writes.
fn iso(secs: u64) -> String {
    let (days, rem) = (secs / 86400, secs % 86400);
    let z = days as i64 + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000000Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[test]
fn ls_filters_by_status_and_age_and_job_run_deletes_old_ended_jobs() {
    let env = TestEnv::new("ls-filter");
    env.write_script("grok", &grok_ok_script("0", "pong"));
    let now = std::time::SystemTime::now();
    // Stands in for the supervisor of the running job.
    let mut supervisor = Command::new("sleep").arg("60").spawn().unwrap();
    let epoch =
        |ago_min: u64| now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - ago_min * 60;
    // (name, minutes since it entered its status, finished, live supervisor)
    let jobs = [
        ("done-10m", 10, true, false),
        ("done-2d", 2 * 24 * 60, true, false),
        ("done-40d", 40 * 24 * 60, true, false),
        ("lost-40d", 40 * 24 * 60, false, false),
        ("busy-40d", 40 * 24 * 60, false, true),
    ];
    for (name, ago, finished, live) in jobs {
        let at = iso(epoch(ago));
        let mut rec = serde_json::json!({
            "name": name, "provider": "grok", "args": [], "cwd": "/",
            "created_at": at, "started_at": at,
        });
        if finished {
            rec["finished_at"] = at.clone().into();
            rec["exit_code"] = 0.into();
        }
        if live {
            rec["supervisor_pid"] = supervisor.id().into();
        }
        let dir = env.run_dir(name);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.json");
        fs::write(&path, rec.to_string()).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(now - Duration::from_secs(ago * 60))
            .unwrap();
    }
    let names = |args: &[&str]| -> Vec<String> {
        let out = env.run_with_stdin(args, None);
        let mut found: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next().map(str::to_string))
            .collect();
        found.sort();
        found
    };
    assert_eq!(names(&["job", "ls"]), ["busy-40d", "done-10m"]);
    assert_eq!(names(&["job", "ls", "ok", "30"]), ["done-10m"]);
    assert_eq!(names(&["job", "ls", "ok", "+30"]), ["done-2d", "done-40d"]);
    assert_eq!(names(&["job", "ls", "lost", "+60"]), ["lost-40d"]);
    assert_eq!(names(&["job", "ls", "running", "+30"]), ["busy-40d"]);
    assert_eq!(
        env.run_with_stdin(&["job", "ls", "bogus"], None)
            .status
            .code(),
        Some(2)
    );

    // Starting a job deletes what ended over 30 days ago. Live jobs stay.
    let started = env.run_with_stdin(&["job", "run", "fresh", "grok", "go"], None);
    assert!(started.status.success());
    assert_eq!(
        names(&["job", "ls", "+0"])
            .into_iter()
            .filter(|n| n != "fresh")
            .collect::<Vec<_>>(),
        ["busy-40d", "done-10m", "done-2d"]
    );
    let gone = env.run_with_stdin(&["job", "show", "done-40d"], None);
    assert_eq!(gone.status.code(), Some(2));
    supervisor.kill().unwrap();
    supervisor.wait().unwrap();
}
