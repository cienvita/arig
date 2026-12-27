//! `arig up`: a stack that belongs to this process, and ends with it.

use crate::console::ConsoleSink;
use anyhow::Context;
use arig_core::config::ArigConfig;
use arig_core::supervisor::{Options, Supervisor};
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

/// What `up` was asked for, beyond the config itself.
pub struct UpOptions {
    /// Whether this is the process `up --detach` spawned.
    pub detached: bool,
    /// Skip the build stage.
    pub no_build: bool,
    /// Ceiling on the build stage as a whole.
    pub build_timeout: Duration,
}

/// Run the stack until it is told to stop, or fails.
pub async fn up(config: ArigConfig, config_path: PathBuf, opts: UpOptions) -> anyhow::Result<()> {
    #[cfg(windows)]
    crate::platform::win::kill_children_on_exit()?;

    // Before anything is started. Left to the default handler, a signal would
    // end this process and leave what it had started running.
    let asked_to_stop = stop_signal()?;

    // Detached, ctrl-c reaches nothing: the supervisor called setsid and has
    // no controlling terminal.
    let stop_hint = match opts.detached {
        true => "Run `arig down` to stop.",
        false => "Press Ctrl+C to stop.",
    };
    let workspace = std::env::current_dir().context("read current dir")?;
    let supervisor = Supervisor::start(
        config,
        Options {
            config_path: Some(config_path),
            sinks: vec![Box::new(ConsoleSink)],
            stop_hint: Some(stop_hint.to_string()),
            build: !opts.no_build,
            build_timeout: opts.build_timeout,
            ..Options::new(workspace)
        },
    )?;

    let shutdown = supervisor.shutdown_handle();
    tokio::spawn(async move {
        asked_to_stop.await;
        shutdown.shutdown();
    });
    supervisor.wait().await
}

/// Resolves on the first signal asking the supervisor to stop: ctrl-c, and on
/// unix SIGTERM, which is what `timeout`, a CI runner cancelling a job and a
/// service manager all send.
///
/// The handlers are installed before this returns, not on first poll.
fn stop_signal() -> anyhow::Result<impl Future<Output = ()> + Send> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
        let mut terminate = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        })
    }
    #[cfg(windows)]
    {
        let mut interrupt = tokio::signal::windows::ctrl_c().context("install ctrl-c handler")?;
        Ok(async move {
            interrupt.recv().await;
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_asks_for_a_shutdown() {
        // The handler is in place once this returns, so the signal below is
        // caught rather than left to end the test process.
        let asked_to_stop = stop_signal().expect("install handlers");
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        tokio::time::timeout(Duration::from_secs(5), asked_to_stop)
            .await
            .expect("SIGTERM must resolve the stop signal");
    }
}
