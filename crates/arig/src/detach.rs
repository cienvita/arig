//! `arig up --detach`: a supervisor in a process of its own.

use crate::platform;
use crate::up::UpOptions;
use anyhow::Context;
use arig_core::{ipc, protocol};
use std::fs::OpenOptions;
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// Asks `up --detach` to hold until the stack is ready.
pub struct WaitReady {
    /// When to give up. `None` leaves it to the limits in the config.
    pub timeout: Option<Duration>,
}

/// Spawn the current binary as a detached `__supervise` process, wait until it
/// has built, or with `wait` until it is ready, then return. The caller process
/// exits normally.
pub async fn detach_and_exit(
    config_file: &Path,
    opts: &UpOptions,
    wait: Option<WaitReady>,
) -> anyhow::Result<()> {
    let waiting = wait.is_some();
    // Pass cwd as-is to the child; Endpoint::for_workspace canonicalizes
    // internally for the hash. Canonicalizing here would yield `\\?\` paths on
    // Windows, which CMD.EXE refuses as a working directory for service
    // commands.
    let workspace = std::env::current_dir().context("read current dir")?;
    let endpoint = ipc::Endpoint::for_workspace(&workspace)?;

    if ipc::probe(&endpoint).await {
        anyhow::bail!(
            "a supervisor is already running for this workspace at {}",
            endpoint.address
        );
    }

    let exe = std::env::current_exe().context("locate current exe")?;
    let var_dir = workspace.join(".arig/var");
    std::fs::create_dir_all(&var_dir).with_context(|| format!("create {}", var_dir.display()))?;
    let log_path = var_dir.join("supervisor.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;

    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--file").arg(config_file);
    cmd.arg("__supervise").arg("--workspace").arg(&workspace);
    if opts.no_build {
        cmd.arg("--no-build");
    }
    cmd.arg("--build-timeout")
        .arg(humantime::format_duration(opts.build_timeout).to_string());
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(log.try_clone()?));
    cmd.stderr(Stdio::from(log));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                // New session detaches us from the spawning shell's controlling
                // tty, so closing the terminal doesn't SIGHUP the supervisor.
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = platform::spawn_detached(&mut cmd)?;
    let pid = child.id();
    eprintln!("arig: spawned supervisor (pid {pid})");

    // Watch the child alongside the socket. A supervisor that dies before it
    // binds — bad config, endpoint in use — never answers, and waiting the
    // full ten seconds to report that it never bound describes neither what
    // happened nor where to look.
    let started = async {
        let bound = ipc::wait_ready(&endpoint, Duration::from_secs(10));
        if watch_child(&mut child, bound).await?.is_none() {
            return Ok(Progress::Finished);
        }
        eprintln!("arig: supervisor ready at {}", endpoint.address);

        // Hold for the build stage before returning: this terminal is the only
        // one that asked for the stack, so a broken build is its to hear, and
        // `arig wait` should be about readiness rather than the only place a
        // build failure surfaces. The supervisor's own `--build-timeout` bounds
        // the stage, so the ceiling here is that plus slack for the answer to
        // arrive; the child watch catches a supervisor that stops answering
        // altogether, closed connection included, and names the exit instead.
        let ceiling = opts.build_timeout + Duration::from_secs(10);
        let built = ask(&mut child, &endpoint, protocol::Request::WaitBuilt);
        let progress = tokio::time::timeout(ceiling, built)
            .await
            .map_err(|_| anyhow::anyhow!("no answer on the build stage within {ceiling:?}"))??;

        let (Progress::Settled, Some(wait)) = (&progress, wait) else {
            return Ok(progress);
        };
        // Probes, and oneshots with a `timeout:`, are bounded by the
        // supervisor, which answers when one runs out. A limit made up here
        // could only cut short something the config allows.
        let ready = ask(&mut child, &endpoint, protocol::Request::Wait);
        match wait.timeout {
            None => ready.await,
            Some(limit) => tokio::time::timeout(limit, ready).await.map_err(|_| {
                anyhow::anyhow!(
                    "services were not ready within {}; the stack is still up",
                    humantime::format_duration(limit)
                )
            })?,
        }
    };
    let progress: anyhow::Result<Progress> = started.await;
    match progress {
        Ok(progress) => {
            eprintln!("arig: log at {}", log_path.display());
            match progress {
                Progress::Finished => eprintln!("arig: all tasks completed"),
                Progress::Settled if waiting => eprintln!("arig: ready"),
                Progress::Settled => {}
            }
            Ok(())
        }
        Err(e) => {
            anyhow::bail!("{e}. check {} for details", log_path.display());
        }
    }
}

/// How far a detached stack has got.
enum Progress {
    /// The stage asked about is over and the supervisor is still there.
    Settled,
    /// The supervisor exited successfully, which it does by itself once a
    /// stack of nothing but oneshots has run.
    Finished,
}

/// Ask a supervisor we spawned to say when a stage is over.
async fn ask(
    child: &mut std::process::Child,
    endpoint: &ipc::Endpoint,
    req: protocol::Request,
) -> anyhow::Result<Progress> {
    let exchange = async {
        let stream = ipc::connect(endpoint).await.context("connect")?;
        protocol::exchange(stream, &req).await
    };
    match watch_child(child, exchange).await? {
        None => Ok(Progress::Finished),
        Some(resp) if resp.ok => Ok(Progress::Settled),
        Some(resp) => Err(anyhow::anyhow!(
            "{}",
            resp.error.unwrap_or_else(|| "unknown".into())
        )),
    }
}

/// How often to check on a supervisor we are waiting for an answer from.
const CHILD_POLL: Duration = Duration::from_millis(50);

/// Run `fut` to completion unless the supervisor exits first, in which case
/// its exit status is the answer: a child that died will never answer, and
/// "no answer" says neither what happened nor where to look. `None` is an
/// exit that was a success.
async fn watch_child<T>(
    child: &mut std::process::Child,
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<Option<T>> {
    tokio::pin!(fut);
    let status = loop {
        tokio::select! {
            result = &mut fut => match result {
                Ok(answer) => return Ok(Some(answer)),
                // A connection refused or closed is what an exit looks like
                // from here, a moment before the exit itself can be seen.
                Err(err) => {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    break loop {
                        if let Ok(Some(status)) = child.try_wait() {
                            break status;
                        }
                        if Instant::now() >= deadline {
                            return Err(err);
                        }
                        tokio::time::sleep(CHILD_POLL).await;
                    };
                }
            },
            _ = tokio::time::sleep(CHILD_POLL) => {
                if let Ok(Some(status)) = child.try_wait() {
                    // An answer sent just before the exit still counts.
                    if let Ok(Ok(answer)) = tokio::time::timeout(CHILD_POLL, &mut fut).await {
                        return Ok(Some(answer));
                    }
                    break status;
                }
            }
        }
    };
    if status.success() {
        return Ok(None);
    }
    anyhow::bail!("supervisor exited ({status}) before it was ready");
}
