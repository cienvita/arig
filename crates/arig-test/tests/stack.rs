use arig_test::{Builder, Error, FailedService, Stack};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Something that stays up under either system shell.
const IDLE: &str = if cfg!(windows) {
    "ping -n 60 127.0.0.1 > NUL"
} else {
    "sleep 300"
};

fn workspace(tag: &str, services: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("arig-stack-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create workspace");
    std::fs::write(dir.join("arig.yaml"), format!("services:\n{services}")).expect("write config");
    dir
}

fn stack(dir: &Path) -> Builder {
    Stack::from_file(dir.join("arig.yaml"))
}

fn status(stack: &Stack, name: &str) -> String {
    let services = stack.services();
    let row = services.into_iter().find(|s| s.name == name);
    row.expect("a row").status
}

#[test]
fn a_stack_is_ready_when_up_returns_and_answers_for_its_services() {
    let dir = workspace(
        "life",
        &format!(
            "  hello:\n    command: echo hello\n    type: oneshot\n  db:\n    command: {IDLE}\n    address: 127.0.0.1:15432\n    ready:\n      command: exit 0\n    depends_on: [hello]\n"
        ),
    );

    let stack = stack(&dir).up().expect("up");

    let address = stack.address("db").expect("address");
    assert_eq!(address.to_string(), "127.0.0.1:15432");
    let err = stack.address("hello").expect_err("it declares none");
    assert!(matches!(err, Error::NoAddress { .. }), "got: {err}");
    assert_eq!(status(&stack, "hello"), "completed");

    stack.run("hello").expect("run");
    assert_eq!(stack.logs("hello").expect("logs").lines().count(), 2);
    stack.stop("db").expect("stop");
    assert_eq!(status(&stack, "db"), "stopped");
    stack.start("db").expect("start");
    assert_eq!(status(&stack, "db"), "running");
    let err = stack.stop("nobody").expect_err("no such service");
    assert!(
        err.to_string().contains("no service 'nobody'"),
        "got: {err}"
    );
    stack.logs("../../x").expect_err("not a service");

    stack.down().expect("down");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The directory is only free for the next stack once the last is gone.
#[test]
fn a_test_that_panics_still_stops_its_stack() {
    let dir = workspace("panic", &format!("  idle:\n    command: {IDLE}\n"));

    let result = std::thread::spawn({
        let dir = dir.clone();
        move || {
            let _stack = stack(&dir).up().expect("up");
            panic!("on purpose");
        }
    })
    .join();

    assert!(result.is_err());
    stack(&dir).up().expect("the directory is free again");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stack_that_does_not_come_up_says_what_failed_and_shows_the_log() {
    let dir = workspace(
        "fails",
        &format!(
            "  idle:\n    command: {IDLE}\n  job:\n    command: echo no such table&& exit 3\n    type: oneshot\n    depends_on: [idle]\n"
        ),
    );

    let err = stack(&dir).up().err().expect("the oneshot fails");

    let shown = format!("{err:?}");
    assert!(shown.contains("oneshot 'job' failed"), "got: {shown}");
    assert!(shown.contains("[job] no such table"), "got: {shown}");
    // ping answers a ctrl-break and carries on, so on Windows it is killed.
    let stopped = match cfg!(windows) {
        true => "arig: idle did not stop in time, force killing",
        false => "arig: idle stopped",
    };
    assert!(shown.contains(stopped), "got: {shown}");
    let Error::NotReady { failed, .. } = err else {
        panic!("got: {err}");
    };
    assert_eq!(failed, [FailedService::new("job", "run")]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stack_that_takes_too_long_says_what_it_was_waiting_for() {
    let dir = workspace(
        "slow",
        &format!("  idle:\n    command: {IDLE}\n    ready:\n      command: exit 3\n"),
    );

    let err = stack(&dir)
        .timeout(Duration::from_millis(500))
        .up()
        .err()
        .expect("it never gets ready");

    let Error::NotReady { reason, failed, .. } = err else {
        panic!("got: {err}");
    };
    assert_eq!(reason, "not ready within 500ms");
    assert_eq!(failed, [FailedService::new("idle", "ready")]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_service_that_exits_on_the_test_is_an_error_from_down() {
    let brief = if cfg!(windows) {
        "ping -n 2 127.0.0.1 > NUL"
    } else {
        "sleep 1"
    };
    let dir = workspace("exits", &format!("  brief:\n    command: {brief}\n"));

    let stack = stack(&dir).up().expect("up");
    std::thread::sleep(Duration::from_secs(3));

    let err = stack.down().expect_err("it was gone by then");
    assert!(
        err.to_string().contains("exited unexpectedly"),
        "got: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tests_that_share_a_stack_take_turns() {
    let dir = workspace("turns", &format!("  idle:\n    command: {IDLE}\n"));

    let threads: Vec<_> = (0..3)
        .map(|_| {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let stack = stack(&dir).up().expect("up");
                // A second one here would wait for the first for ever.
                let second = self::stack(&dir).up().err().expect("one at a time");
                assert!(matches!(second, Error::AlreadyRunning { .. }));
                stack.down().expect("down");
            })
        })
        .collect();

    for thread in threads {
        thread.join().expect("every one of them gets its turn");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_async_test_can_use_a_stack() {
    let dir = workspace("async", &format!("  idle:\n    command: {IDLE}\n"));

    for mut runtime in [
        tokio::runtime::Builder::new_current_thread(),
        tokio::runtime::Builder::new_multi_thread(),
    ] {
        let runtime = runtime.enable_all().build().expect("runtime");
        runtime.block_on(async {
            let stack = stack(&dir).up().expect("up");
            tokio::time::sleep(Duration::from_millis(10)).await;
            stack.restart("idle").expect("restart");
            drop(stack);
        });
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_config_that_is_not_there_is_named() {
    let err = Stack::from_file("no-such.yaml")
        .up()
        .err()
        .expect("no config");
    assert!(matches!(err, Error::Config { .. }));
    assert!(err.to_string().contains("no-such.yaml"), "got: {err}");
}

// What happens to a stack when its process ends takes a process to find out:
// this binary again, running the ignored test below.

const FIXTURE_DIR: &str = "ARIG_TEST_FIXTURE_DIR";

/// Brings a stack up in a static, says so with a file, and returns or stays.
#[test]
#[ignore = "run by the tests below, in a process of its own"]
fn fixture() {
    static STACK: OnceLock<Stack> = OnceLock::new();
    let dir = PathBuf::from(std::env::var_os(FIXTURE_DIR).expect("run by another test"));
    let up = stack(&dir).up().expect("up");
    STACK.get_or_init(|| up);
    std::fs::write(dir.join("up"), "").expect("write marker");
    if dir.join("stay").exists() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn spawn_fixture(dir: &Path) -> Child {
    Command::new(std::env::current_exe().expect("this binary"))
        .args(["--exact", "fixture", "--ignored"])
        .env(FIXTURE_DIR, dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn the fixture")
}

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the last session says it stopped everything, which it writes last.
fn stopped_cleanly(dir: &Path) -> bool {
    let logs = dir.join(".arig/var/logs");
    let session = std::fs::read_dir(logs)
        .expect("logs")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| !path.ends_with("latest"))
        .expect("a session");
    std::fs::read_to_string(session.join("_arig.log"))
        .expect("the log")
        .contains("arig: all services stopped.")
}

#[test]
fn a_stack_in_a_static_is_stopped_when_the_process_exits() {
    let dir = workspace("static", &format!("  idle:\n    command: {IDLE}\n"));

    let status = spawn_fixture(&dir).wait().expect("wait");

    assert!(status.success(), "got: {status}");
    assert!(stopped_cleanly(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_signal_stops_the_stack_before_it_ends_the_process() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let dir = workspace(
            &format!("signal-{signal}"),
            &format!("  idle:\n    command: {IDLE}\n"),
        );
        std::fs::write(dir.join("stay"), "").expect("write marker");
        let mut child = spawn_fixture(&dir);
        wait_for("the stack to come up", || dir.join("up").exists());

        unsafe { libc::kill(child.id() as i32, signal) };

        let status = child.wait().expect("wait");
        assert_eq!(status.code(), Some(128 + signal));
        assert!(stopped_cleanly(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_stack_another_process_runs_is_left_alone() {
    let dir = workspace("theirs", &format!("  idle:\n    command: {IDLE}\n"));
    std::fs::write(dir.join("stay"), "").expect("write marker");
    let mut child = spawn_fixture(&dir);
    wait_for("the stack to come up", || dir.join("up").exists());

    let refused = stack(&dir).up().err().expect("the directory is taken");

    assert!(matches!(refused, Error::AlreadyRunning { .. }), "{refused}");
    assert!(child.try_wait().expect("still there").is_none());
    assert!(!stopped_cleanly(&dir));
    // Stopped the way `arig down` does it, for want of a signal to send on
    // Windows.
    tokio::runtime::Runtime::new()
        .expect("runtime")
        .block_on(arig_core::client::down(&dir, Duration::from_secs(20)))
        .expect("down");
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
