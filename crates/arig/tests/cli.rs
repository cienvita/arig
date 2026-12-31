//! Runs the built binary, for the behaviour that only shows at the process
//! boundary: exit codes and signals.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn workspace(tag: &str, config: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("arig-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create workspace");
    std::fs::write(dir.join("arig.yaml"), config).expect("write config");
    dir
}

fn arig(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_arig"));
    cmd.arg("-C").arg(dir).stdin(Stdio::null());
    cmd
}

#[test]
fn up_exits_nonzero_when_a_oneshot_fails() {
    let dir = workspace(
        "oneshot-fails",
        "services:\n  broken:\n    command: exit 1\n    type: oneshot\n",
    );

    let output = arig(&dir).arg("up").output().expect("run arig up");

    assert!(
        !output.status.success(),
        "a failed oneshot must fail `up`, got {}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("oneshot 'broken' failed"),
        "the error must be reported, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn json(output: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|err| panic!("stdout must be one json object ({err}), got: {stdout}"))
}

#[test]
fn a_failure_is_reported_as_json_when_json_was_asked_for() {
    let dir = workspace("json-failure", "services: {}\n");

    let output = arig(&dir)
        .args(["ps", "--format", "json"])
        .output()
        .expect("run arig ps");

    assert!(!output.status.success(), "no supervisor is a failure");
    let answer = json(&output);
    assert_eq!(answer["ok"], false);
    let error = answer["error"].as_str().expect("an error string");
    assert!(error.contains("no supervisor"), "got: {error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ps_lists_the_services_as_json() {
    // Something that stays up under either system shell.
    let idle = if cfg!(windows) {
        "ping -n 60 127.0.0.1 > NUL"
    } else {
        "sleep 300"
    };
    let dir = workspace(
        "json-ps",
        &format!("services:\n  sleeper:\n    command: {idle}\n"),
    );
    // Captured on purpose: `up -d` has to let go of its caller's pipes, or
    // this read lasts as long as the supervisor does.
    let up = arig(&dir).args(["up", "-d"]).output().expect("run arig up");
    assert!(
        up.status.success(),
        "up -d failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );

    let ps = arig(&dir)
        .args(["--format", "json", "ps"])
        .output()
        .expect("run arig ps");
    let status = arig(&dir)
        .args(["status", "sleeper", "--format", "json"])
        .output()
        .expect("run arig status");
    let stranger = arig(&dir)
        .args(["status", "nobody", "--format", "json"])
        .output()
        .expect("run arig status");
    let down = arig(&dir)
        .args(["down", "--format", "json"])
        .output()
        .expect("run arig down");

    assert!(ps.status.success(), "ps failed");
    assert_eq!(json(&status)["services"], json(&ps)["services"]);
    assert_eq!(json(&stranger)["ok"], false);
    let answer = json(&ps);
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["services"][0]["name"], "sleeper");
    assert_eq!(answer["services"][0]["status"], "running");
    assert_eq!(json(&down), serde_json::json!({"ok": true}));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn logs_prints_what_a_service_wrote_after_the_stack_is_gone() {
    let dir = workspace(
        "logs",
        "services:\n  talker:\n    command: echo one&& echo two&& echo three\n    type: oneshot\n",
    );
    let up = arig(&dir).arg("up").output().expect("run arig up");
    assert!(up.status.success(), "up failed");

    let all = arig(&dir)
        .args(["logs", "talker"])
        .output()
        .expect("run arig logs");
    let last = arig(&dir)
        .args(["logs", "talker", "-n", "1"])
        .output()
        .expect("run arig logs -n");
    let unknown = arig(&dir)
        .args(["logs", "nobody"])
        .output()
        .expect("run arig logs");

    let lines = |output: &std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect()
    };
    assert_eq!(lines(&all), ["one", "two", "three"]);
    assert_eq!(lines(&last), ["three"]);
    assert!(!unknown.status.success(), "an unknown service is an error");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no service 'nobody'"),
        "the error names the service"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_runs_a_oneshot_again_against_a_running_stack() {
    let idle = if cfg!(windows) {
        "ping -n 60 127.0.0.1 > NUL"
    } else {
        "sleep 300"
    };
    let dir = workspace(
        "run",
        &format!(
            "services:\n  talker:\n    command: echo hello\n    type: oneshot\n  sleeper:\n    command: {idle}\n    depends_on: [talker]\n"
        ),
    );
    let up = arig(&dir).args(["up", "-d"]).output().expect("run arig up");
    assert!(
        up.status.success(),
        "up -d failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let wait = arig(&dir).arg("wait").output().expect("run arig wait");

    let run = arig(&dir)
        .args(["run", "talker"])
        .output()
        .expect("run arig run");
    let refused = arig(&dir)
        .args(["run", "sleeper"])
        .output()
        .expect("run arig run");
    let logs = arig(&dir)
        .args(["logs", "talker"])
        .output()
        .expect("run arig logs");
    let down = arig(&dir).arg("down").output().expect("run arig down");

    assert!(wait.status.success(), "wait failed");
    assert!(
        run.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(!refused.status.success(), "a service is not a oneshot");
    let said: Vec<String> = String::from_utf8_lossy(&logs.stdout)
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    assert_eq!(said, ["hello", "hello"], "once at startup, once on demand");
    assert!(down.status.success(), "down failed");
    let _ = std::fs::remove_dir_all(&dir);
}

const REFERENCES: &str = "services:
  db:
    command: db
    ready:
      tcp: 127.0.0.1:5432
  api:
    command: api
    depends_on: [db]
    env:
      LOG: debug
      DATABASE_URL: postgres://${db.host}:${db.port}/app
";

#[test]
fn env_prints_a_service_environment_with_references_resolved() {
    let dir = workspace("env", REFERENCES);

    let env = arig(&dir)
        .args(["env", "api"])
        .output()
        .expect("run arig env");

    assert!(env.status.success(), "env failed");
    let lines: Vec<String> = String::from_utf8_lossy(&env.stdout)
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect();
    assert_eq!(
        lines,
        ["DATABASE_URL=postgres://127.0.0.1:5432/app", "LOG=debug"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_docker_service_written_the_old_way_still_loads_and_says_what_to_write() {
    let dir = workspace(
        "env-old-docker",
        "services:\n  db:\n    runtime: docker\n    image: postgres:16\n    ports: [\"5432:5432\"]\n  api:\n    command: api\n    env:\n      DB: ${db.host}:${db.port}\n",
    );

    let env = arig(&dir)
        .args(["env", "api"])
        .output()
        .expect("run arig env");

    assert!(env.status.success(), "env failed");
    assert_eq!(
        String::from_utf8_lossy(&env.stdout).trim_end(),
        "DB=127.0.0.1:5432"
    );
    let stderr = String::from_utf8_lossy(&env.stderr);
    assert!(
        stderr.contains("arig: warning: service 'db'"),
        "got: {stderr}"
    );
    assert!(stderr.contains("docker:"), "got: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_reference_that_cannot_resolve_fails_up_before_anything_starts() {
    let dir = workspace(
        "env-bad",
        &REFERENCES.replace("${db.port}", "${cache.port}"),
    );

    let up = arig(&dir).arg("up").output().expect("run arig up");

    assert!(!up.status.success(), "a bad reference must fail `up`");
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert!(
        stderr.contains("env DATABASE_URL") && stderr.contains("cache"),
        "the error names the variable and the reference, got: {stderr}"
    );
    assert!(
        !dir.join(".arig").exists(),
        "nothing was started or written"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn sigterm_stops_the_services_before_the_supervisor_exits() {
    use std::time::{Duration, Instant};

    fn alive(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    let dir = workspace(
        "sigterm",
        "services:\n  sleeper:\n    command: echo $$ > pid; exec sleep 300\n",
    );
    let pidfile = dir.join("pid");

    let mut up = arig(&dir)
        .arg("up")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("run arig up");

    let deadline = Instant::now() + Duration::from_secs(30);
    let service = loop {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "the service never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(alive(service), "the service must be up before the signal");

    unsafe {
        libc::kill(up.id() as i32, libc::SIGTERM);
    }
    let status = up.wait().expect("wait for arig up");

    assert!(status.success(), "a requested stop is clean, got {status}");
    assert!(!alive(service), "the service outlived the supervisor");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Something that stays up under either system shell.
const IDLE: &str = if cfg!(windows) {
    "ping -n 60 127.0.0.1 > NUL"
} else {
    "sleep 300"
};

/// The supervisor of such a stack exits as soon as it is done, which may be
/// before the client has asked it anything.
#[test]
fn a_detached_stack_of_oneshots_is_a_success_once_it_has_run() {
    for (tag, args) in [
        ("oneshots-up", &["up", "-d"][..]),
        ("oneshots-wait", &["up", "-d", "--wait"][..]),
    ] {
        let dir = workspace(
            tag,
            "services:\n  hello:\n    command: echo hello\n    type: oneshot\n",
        );
        let up = arig(&dir).args(args).output().expect("run arig up");
        assert!(
            up.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&up.stderr)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn up_wait_returns_once_the_stack_is_ready() {
    // The last oneshot is what stands between built and ready.
    let slow = if cfg!(windows) {
        "ping -n 3 127.0.0.1 > NUL && echo done > done"
    } else {
        "sleep 1 && echo done > done"
    };
    let dir = workspace(
        "up-wait",
        &format!(
            "services:\n  idle:\n    command: {IDLE}\n  slow:\n    command: {slow}\n    type: oneshot\n    depends_on: [idle]\n"
        ),
    );

    let up = arig(&dir)
        .args(["up", "-d", "--wait"])
        .output()
        .expect("run arig up");
    let finished = dir.join("done").exists();
    let down = arig(&dir).arg("down").output().expect("run arig down");

    assert!(
        up.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert!(finished, "it returned before the stack was ready");
    assert!(down.status.success(), "down failed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_wait_reports_why_the_stack_did_not_come_up() {
    let dir = workspace(
        "up-wait-fails",
        &format!(
            "services:\n  idle:\n    command: {IDLE}\n    ready:\n      command: exit 3\n      timeout: 1s\n"
        ),
    );

    let up = arig(&dir)
        .args(["up", "-d", "--wait"])
        .output()
        .expect("run arig up");

    assert!(!up.status.success(), "a probe that gives up must fail it");
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert!(
        stderr.contains("'idle' command probe") && stderr.contains("within 1s"),
        "the reason must be the probe's, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn up_wait_timeout_leaves_the_stack_up() {
    let dir = workspace(
        "up-wait-timeout",
        &format!("services:\n  idle:\n    command: {IDLE}\n    ready:\n      command: exit 3\n"),
    );

    let up = arig(&dir)
        .args(["up", "-d", "--wait", "--wait-timeout", "500ms"])
        .output()
        .expect("run arig up");
    let down = arig(&dir).arg("down").output().expect("run arig down");

    assert!(!up.status.success(), "the limit must fail it");
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert!(stderr.contains("not ready within 500ms"), "got: {stderr}");
    assert!(down.status.success(), "there must be a stack to stop");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The hook does nothing, so the service is only stopped once it has run out.
#[test]
fn down_gives_up_after_its_timeout_and_the_stack_goes_on_stopping() {
    let dir = workspace(
        "down-timeout",
        &format!(
            "services:\n  idle:\n    command: {IDLE}\n    shutdown:\n      command: echo\n      timeout: 2s\n"
        ),
    );
    let up = arig(&dir)
        .args(["up", "-d", "--wait"])
        .output()
        .expect("run arig up");
    assert!(up.status.success(), "up failed");

    let hasty = arig(&dir)
        .args(["down", "--timeout", "300ms"])
        .output()
        .expect("run arig down");
    let patient = arig(&dir).arg("down").output().expect("run arig down");

    assert!(!hasty.status.success(), "it cannot have stopped by then");
    let stderr = String::from_utf8_lossy(&hasty.stderr);
    assert!(
        stderr.contains("did not stop within 300ms"),
        "got: {stderr}"
    );
    assert!(patient.status.success(), "the default outlasts the hook");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ps_keeps_a_finished_oneshot_and_names_the_config_file() {
    // Succeeds the first time and fails the second.
    let once = if cfg!(windows) {
        "if exist ran (exit 7) else (echo ran > ran)"
    } else {
        "test ! -f ran || exit 7; touch ran"
    };
    let dir = workspace("ps-oneshot", "services: {}\n");
    std::fs::write(
        dir.join("other.yaml"),
        format!(
            "services:\n  once:\n    command: {once:?}\n    type: oneshot\n  idle:\n    command: {IDLE}\n    depends_on: [once]\n"
        ),
    )
    .expect("write config");
    let ps = || {
        arig(&dir)
            .args(["ps", "--format", "json"])
            .output()
            .expect("run arig ps")
    };
    let once_row = |answer: &serde_json::Value| {
        let rows = answer["services"].as_array().expect("rows");
        rows.iter()
            .find(|row| row["name"] == "once")
            .cloned()
            .expect("the oneshot has a row")
    };

    let up = arig(&dir)
        .args(["-f", "other.yaml", "up", "-d", "--wait"])
        .output()
        .expect("run arig up");
    let before = json(&ps());
    let run = arig(&dir)
        .args(["run", "once"])
        .output()
        .expect("run arig run");
    let after = json(&ps());
    let table = arig(&dir).arg("ps").output().expect("run arig ps");
    let down = arig(&dir).arg("down").output().expect("run arig down");

    assert!(
        up.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert!(down.status.success(), "down failed");
    assert_eq!(once_row(&before)["status"], "completed");
    assert!(!run.status.success(), "the second run fails");
    let status = once_row(&after)["status"].to_string();
    assert!(status.contains('7'), "got: {status}");
    let config = PathBuf::from(before["config"].as_str().expect("a config path"));
    assert!(config.is_absolute(), "got: {}", config.display());
    assert!(config.ends_with("other.yaml"), "got: {}", config.display());
    let stdout = String::from_utf8_lossy(&table.stdout);
    assert!(
        stdout.starts_with("NAME"),
        "the table comes first: {stdout}"
    );
    assert!(String::from_utf8_lossy(&table.stderr).contains("other.yaml"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Leaves a file behind after `MARKS_AFTER` seconds, unless it is stopped
/// before that. On Windows it has to outlast the grace period a stop allows:
/// ping answers the ctrl-break it is sent with statistics and carries on, so
/// it is the kill at the end of that period which stops it.
const MARKS_IF_LEFT: &str = if cfg!(windows) {
    "ping -n 9 127.0.0.1 > NUL && echo left > left"
} else {
    "sleep 2 && echo left > left"
};
const MARKS_AFTER: u64 = if cfg!(windows) { 8 } else { 2 };

/// `since` is from before the stack was started.
fn assert_nothing_left(dir: &Path, since: std::time::Instant) {
    let due = std::time::Duration::from_secs(MARKS_AFTER + 2);
    std::thread::sleep(due.saturating_sub(since.elapsed()));
    assert!(!dir.join("left").exists(), "a process outlived the stack");
}

#[test]
fn a_service_that_cannot_start_takes_down_what_already_had() {
    let dir = workspace(
        "spawn-fails",
        &format!(
            "services:\n  first:\n    command: {MARKS_IF_LEFT}\n  second:\n    command: echo hi\n    working_dir: missing\n    depends_on: [first]\n"
        ),
    );

    let since = std::time::Instant::now();
    let up = arig(&dir).arg("up").output().expect("run arig up");

    assert!(!up.status.success(), "a failed spawn must fail `up`");
    let stderr = String::from_utf8_lossy(&up.stderr);
    assert!(stderr.contains("cannot start 'second'"), "got: {stderr}");
    assert_nothing_left(&dir, since);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_oneshot_that_fails_takes_down_the_ones_beside_it() {
    let dir = workspace(
        "oneshot-siblings",
        &format!(
            "services:\n  a:\n    command: exit 1\n    type: oneshot\n  b:\n    command: {MARKS_IF_LEFT}\n    type: oneshot\n"
        ),
    );

    let since = std::time::Instant::now();
    let up = arig(&dir).arg("up").output().expect("run arig up");

    assert!(!up.status.success(), "a failed oneshot must fail `up`");
    assert_nothing_left(&dir, since);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn down_stops_a_oneshot_that_is_still_running() {
    let dir = workspace(
        "down-oneshot",
        &format!("services:\n  slow:\n    command: {MARKS_IF_LEFT}\n    type: oneshot\n"),
    );
    let since = std::time::Instant::now();
    let up = arig(&dir).args(["up", "-d"]).output().expect("run arig up");
    let down = arig(&dir).arg("down").output().expect("run arig down");

    assert!(up.status.success(), "up failed");
    assert!(down.status.success(), "down failed");
    assert_nothing_left(&dir, since);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wait_names_the_service_and_phase_it_failed_on() {
    let dir = workspace(
        "wait-phase",
        &format!(
            "services:\n  db:\n    command: {IDLE}\n    ready:\n      command: exit 3\n      timeout: 3s\n"
        ),
    );
    let up = arig(&dir).args(["up", "-d"]).output().expect("run arig up");
    assert!(up.status.success(), "up failed");
    let wait = |timeout| {
        arig(&dir)
            .args(["wait", "--format", "json", "--timeout", timeout])
            .output()
            .expect("run arig wait")
    };

    let ran_out = wait("500ms");
    let gave_up = wait("30s");
    let log = arig(&dir).args(["logs"]).output().expect("run arig logs");

    let expected = serde_json::json!([{"service": "db", "phase": "ready"}]);
    for output in [&ran_out, &gave_up] {
        assert!(!output.status.success());
        let answer = json(output);
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["failed"], expected, "got: {answer}");
    }
    let error = json(&ran_out)["error"].to_string();
    assert!(error.contains("still waiting on 'db' (ready)"), "{error}");
    let log = String::from_utf8_lossy(&log.stdout);
    assert!(log.contains("waiting for 'db' command probe"), "got: {log}");
    let _ = std::fs::remove_dir_all(&dir);
}
