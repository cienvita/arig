//! Where the kernel hands a service over to something that can actually run
//! it. The kernel keeps the scheduling policy - what starts in which wave,
//! how long a oneshot may take, what order things stop in - and a runtime
//! owns the mechanics of one service: spawning it, waiting on it, and getting
//! it to stop.

pub mod docker;
pub mod process;

use crate::config::{ServiceConfig, ServiceType};
use crate::refs::Address;
use async_trait::async_trait;
use std::fmt;
use std::process::ExitStatus;
use tokio::io::AsyncRead;

/// A service's output, handed to the kernel to pipe into the logs.
pub type OutputStream = Box<dyn AsyncRead + Send + Unpin>;

pub struct SpawnedService {
    pub handle: Box<dyn RunningService>,
    pub stdout: Option<OutputStream>,
    pub stderr: Option<OutputStream>,
}

/// How a service ended. The kernel asks only whether it succeeded and how to
/// name it in a log line, so a runtime whose services are not local processes
/// has no `ExitStatus` to invent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exit {
    success: bool,
    /// How the runtime words this exit. Repeated verbatim in log lines, so it
    /// keeps whatever detail the runtime has: a signal name, a docker status.
    description: String,
}

impl Exit {
    /// An exit the runtime describes by a status code alone.
    pub fn from_code(code: i64) -> Self {
        Self {
            success: code == 0,
            description: format!("exit code {code}"),
        }
    }

    pub fn success(&self) -> bool {
        self.success
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.description)
    }
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        Self {
            success: status.success(),
            // Keeps the platform wording, including the signal on unix.
            description: status.to_string(),
        }
    }
}

/// How a service ended once it was asked to stop.
pub enum StopOutcome {
    /// It exited on its own, after whatever the runtime does to ask nicely.
    Exited(Exit),
    /// It outlasted every graceful path and was killed.
    Killed,
}

#[async_trait]
pub trait Runtime: Send + Sync {
    /// The name services select this runtime by, and its key in the registry.
    fn name(&self) -> &'static str;

    /// Check a service block this runtime has been selected for. Called for
    /// every service before the first one spawns, so a block naming keys this
    /// runtime cannot use fails while there is still nothing to stop.
    fn validate(&self, _name: &str, _spec: &ServiceConfig) -> anyhow::Result<()> {
        Ok(())
    }

    /// Where a service on this runtime is reached from the host, if its
    /// block says. Asked when the config is loaded, before anything runs, so
    /// the answer can only come from the block.
    fn address(&self, _spec: &ServiceConfig) -> Option<Address> {
        None
    }

    /// The JSON schema of this runtime's block, for a runtime that has one.
    fn block_schema(&self) -> Option<schemars::Schema> {
        None
    }

    async fn spawn(&self, name: &str, spec: &ServiceConfig) -> anyhow::Result<SpawnedService>;

    /// How this runtime rebuilds a service, as something the kernel runs the
    /// way it runs a oneshot. `None` means the service has no build step.
    ///
    /// The default is the service's `build:` line on the host shell, whatever
    /// the runtime, so a runtime that has a build of its own (a docker image)
    /// overrides this rather than the kernel learning about runtimes.
    fn build(&self, spec: &ServiceConfig) -> Option<ServiceConfig> {
        spec.build.as_ref().map(|command| ServiceConfig {
            runtime: process::NAME.to_string(),
            command: Some(command.clone()),
            build: None,
            service_type: ServiceType::Oneshot,
            working_dir: spec.working_dir.clone(),
            env: spec.env.clone(),
            depends_on: Vec::new(),
            ready: None,
            timeout: spec.timeout,
            shutdown: None,
            restart: Default::default(),
            address: None,
            blocks: Default::default(),
        })
    }
}

#[async_trait]
pub trait RunningService: Send {
    fn pid(&self) -> Option<u32>;

    async fn wait(&mut self) -> anyhow::Result<Exit>;

    /// Whether the service has already exited, without blocking on it. The
    /// kernel spawns a wave and then goes on to wait out the next one's
    /// probes, so a service that died in between is not noticed until it is
    /// asked about. `None` means still running, or not answerable - a runtime
    /// that cannot tell reports the service as running rather than inventing
    /// an exit.
    async fn try_exit(&mut self) -> Option<Exit>;

    /// Set the service on its way out without blocking. The kernel calls this
    /// for every service in a wave before it waits on any of them, so a wave
    /// stops concurrently rather than one service at a time.
    fn begin_stop(&mut self);

    /// Wait for the service to actually be gone, escalating as far as a kill
    /// if it will not go. Always preceded by `begin_stop`.
    async fn finish_stop(&mut self) -> StopOutcome;

    /// Kill it outright, no grace period. Used when a oneshot overruns its
    /// timeout; reaps the process before returning.
    async fn kill(&mut self);
}
