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
