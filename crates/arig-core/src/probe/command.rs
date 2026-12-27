//! A service is ready once a command run on the host exits with status zero.
//!
//! For what a connection cannot tell: a published container port accepts
//! connections as soon as it is bound, before the server behind it does.

use super::{HostContext, Probe, ReadyCheck};
use crate::config::ReadyProbe;
use crate::runtime::process;
use async_trait::async_trait;
use std::time::Duration;

/// The name this probe registers under.
pub const NAME: &str = "command";

/// How long one run gets before it is killed and counts as a failed attempt.
/// Longer than the other probes allow, since a client has to start up before
/// it can ask anything.
const RUN_TIMEOUT: Duration = Duration::from_secs(10);

/// How much of the command's last line of output a failure repeats.
const MAX_REASON_CHARS: usize = 200;

pub struct CommandProbe;

impl Probe for CommandProbe {
    fn name(&self) -> &'static str {
        NAME
    }

    fn claims(&self, spec: &ReadyProbe) -> bool {
        spec.command.is_some()
    }

    fn prepare(
        &self,
        spec: &ReadyProbe,
        context: &HostContext,
    ) -> anyhow::Result<Box<dyn ReadyCheck>> {
        let command = spec
            .command
            .clone()
            .ok_or_else(|| anyhow::anyhow!("ready block has no command"))?;
        // A shell given nothing to do succeeds, which would pass at once.
        if command.trim().is_empty() {
            anyhow::bail!("ready.command is empty");
        }
        Ok(Box::new(CommandCheck {
            target: summary(&command),
            command,
            context: context.clone(),
            run_timeout: RUN_TIMEOUT,
        }))
    }
}

/// The command as it appears in a log line: its first line, marked if there
/// is more.
fn summary(command: &str) -> String {
    let mut lines = command.trim().lines();
    let first = lines.next().unwrap_or_default().trim_end();
    if lines.next().is_some() {
        format!("{first} ...")
    } else {
        first.to_string()
    }
}

struct CommandCheck {
    command: String,
    target: String,
    context: HostContext,
    run_timeout: Duration,
}

#[async_trait]
impl ReadyCheck for CommandCheck {
    fn target(&self) -> &str {
        &self.target
    }

    async fn check(&self) -> Result<(), String> {
        let run = process::run_to_exit(&self.command, &self.context);
        // Dropping the run, here or when the kernel gives up on the probe,
        // kills whatever it started.
        match tokio::time::timeout(self.run_timeout, run).await {
            Ok(Ok((exit, _))) if exit.success() => Ok(()),
            Ok(Ok((exit, output))) => Err(match last_line(&output) {
                Some(line) => format!("{exit}: {line}"),
                None => exit.to_string(),
            }),
            Ok(Err(e)) => Err(format!("cannot run the command: {e}")),
            Err(_) => Err(format!(
                "the command was still running after {}",
                humantime::format_duration(self.run_timeout)
            )),
        }
    }
}

/// The last line with anything on it, which is where a client says why it
/// failed.
fn last_line(output: &str) -> Option<String> {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(MAX_REASON_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: Option<&str>) -> ReadyProbe {
        ReadyProbe {
            tcp: None,
            http: None,
            command: command.map(|s| s.to_string()),
            timeout: Duration::from_secs(60),
        }
    }

    async fn check(command: &str, context: HostContext) -> Result<(), String> {
        CommandProbe
            .prepare(&spec(Some(command)), &context)
            .expect("prepare")
            .check()
            .await
    }

    #[test]
    fn a_ready_block_without_a_command_is_not_ours() {
        assert!(!CommandProbe.claims(&spec(None)));
        assert!(CommandProbe.claims(&spec(Some("exit 0"))));
    }

    #[test]
    fn a_blank_command_is_rejected_rather_than_always_passing() {
        assert!(
            CommandProbe
                .prepare(&spec(Some(" \n")), &HostContext::default())
                .is_err()
        );
    }

    #[test]
    fn a_long_script_is_named_by_its_first_line() {
        assert_eq!(summary("pg_isready -h db\n"), "pg_isready -h db");
        assert_eq!(summary("set -e\npg_isready"), "set -e ...");
    }

    #[tokio::test]
    async fn exit_zero_is_ready() {
        assert_eq!(check("exit 0", HostContext::default()).await, Ok(()));
    }

    #[tokio::test]
    async fn a_failure_carries_the_status_and_what_the_command_said() {
        let command = if cfg!(windows) {
            "echo starting up 1>&2& exit 3"
        } else {
            "echo starting up >&2; exit 3"
        };
        let err = check(command, HostContext::default())
            .await
            .expect_err("a non-zero exit is not ready");
        assert!(err.contains('3'), "got: {err}");
        assert!(err.ends_with(": starting up"), "got: {err}");
    }

    #[tokio::test]
    async fn the_command_runs_with_the_service_directory_and_environment() {
        let dir = std::env::temp_dir().join(format!("arig-probe-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        std::fs::write(dir.join("marker"), "").expect("write marker");
        let context = HostContext {
            working_dir: Some(dir.to_string_lossy().into_owned()),
            env: [("PROBE_EXIT".to_string(), "0".to_string())].into(),
        };
        let command = if cfg!(windows) {
            "if exist marker (exit %PROBE_EXIT%) else (exit 9)"
        } else {
            "test -f marker && exit ${PROBE_EXIT:-9}"
        };

        assert_eq!(check(command, context).await, Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn work_left_in_the_background_does_not_hold_up_the_answer() {
        // The sleep inherits the output pipes and keeps them open.
        let answer = tokio::time::timeout(
            Duration::from_secs(5),
            check("sleep 8 & exit 0", HostContext::default()),
        )
        .await
        .expect("the exit is the answer, not the end of the output");
        assert_eq!(answer, Ok(()));
    }

    /// The forked shell would write the file a second in, had it survived.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_that_hangs_is_killed_along_with_what_it_forked() {
        let file = std::env::temp_dir().join(format!("arig-probe-hang-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let command = format!("sh -c 'sleep 1; touch {}'; true", file.display());
        let check = CommandCheck {
            target: summary(&command),
            command,
            context: HostContext::default(),
            run_timeout: Duration::from_millis(300),
        };

        let err = check.check().await.expect_err("a hang is not ready");
        assert!(err.contains("still running after 300ms"), "got: {err}");

        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!file.exists(), "the forked work outlived the attempt");
    }
}
