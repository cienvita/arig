#![doc = include_str!("../README.md")]

mod live;

use arig_core::config::ArigConfig;
use arig_core::ipc::AlreadyRunning;
use arig_core::supervisor::{Failure, Options, Supervisor};
use live::{Live, Turn, block};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use arig_core::Address;
pub use arig_core::protocol::{FailedService, Readiness, ServiceSnapshot};

/// How long a stack gets to be ready once it is built, unless told otherwise.
/// A test that hangs says less than one that fails.
const READY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How much of arig's own log a stack that did not come up is reported with.
const LOG_LINES: usize = 40;

pub type Result<T> = std::result::Result<T, Error>;

/// Debug prints what Display does, since a test that fails on an `unwrap`
/// shows the former, and the message may hold a log.
#[non_exhaustive]
pub enum Error {
    /// The config file cannot be read, or is not valid.
    Config { path: PathBuf, message: String },
    /// Something else has a stack up in this directory.
    AlreadyRunning { directory: PathBuf },
    /// The stack did not come up. It has been stopped again.
    NotReady {
        reason: String,
        /// The services responsible, and the phase each was in: `build`,
        /// `start`, `run` or `ready`. Empty when it was none in particular.
        failed: Vec<FailedService>,
        /// The end of arig's own log, which has the last output of a service
        /// that failed.
        log: String,
    },
    /// What was asked of a service, or of the stack, did not work.
    Failed { message: String },
    /// The service is not in the config, or declares no address.
    NoAddress { service: String },
}

impl Error {
    fn failed(err: impl std::fmt::Display) -> Self {
        Error::Failed {
            // The alternate form of an anyhow error is the whole chain.
            message: format!("{err:#}"),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Config { path, message } => write!(f, "{}: {message}", path.display()),
            Error::AlreadyRunning { directory } => write!(
                f,
                "a stack is already up in {}; stop it with `arig down`",
                directory.display()
            ),
            Error::NotReady { reason, log, .. } => {
                write!(f, "the stack did not come up: {reason}\n{log}")
            }
            Error::Failed { message } => f.write_str(message),
            Error::NoAddress { service } => write!(
                f,
                "'{service}' has no address; it needs an address, a ready.tcp, a ready.http or a published docker port"
            ),
        }
    }
}

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl std::error::Error for Error {}

/// How to bring a stack up. Made by [`Stack::from_file`].
#[derive(Debug, Clone)]
pub struct Builder {
    config: PathBuf,
    timeout: Duration,
    build: bool,
    signals: bool,
}

impl Builder {
    /// How long the stack gets to be ready, counted from when its builds are
    /// done. Five minutes by default.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Start the services as they are, without running any `build:` first.
    pub fn no_build(mut self) -> Self {
        self.build = false;
        self
    }

    /// Leave ctrl-c and SIGTERM alone, for a process that handles them itself.
    /// It has to drop the stack, or exit normally, for the services to stop.
    ///
    /// The handlers are the process's: they are there once any stack has been
    /// brought up without this.
    pub fn without_signal_handlers(mut self) -> Self {
        self.signals = false;
        self
    }

    /// Build and start the stack, and wait until it is ready. One that does
    /// not get there is stopped again before this returns.
    pub fn up(self) -> Result<Stack> {
        let bad_config = |message: String| Error::Config {
            path: self.config.clone(),
            message,
        };
        let path = std::path::absolute(&self.config).map_err(|e| bad_config(e.to_string()))?;
        let config = ArigConfig::load(&path).map_err(|e| bad_config(format!("{e:#}")))?;
        let directory = path
            .parent()
            .ok_or_else(|| bad_config("not a file".to_string()))?;
        let already_running = || Error::AlreadyRunning {
            directory: directory.to_path_buf(),
        };

        // Two names for one directory have to wait for the same turn.
        let canonical = directory
            .canonicalize()
            .map_err(|e| bad_config(e.to_string()))?;
        let turn = Turn::take(&canonical).ok_or_else(already_running)?;
        let options = Options {
            config_path: Some(path.clone()),
            build: self.build,
            ..Options::new(directory)
        };
        let (supervisor, live) =
            live::start(self.signals, || Supervisor::start(config.clone(), options)).map_err(
                |err| match err.is::<AlreadyRunning>() {
                    true => already_running(),
                    false => Error::failed(err),
                },
            )?;

        let mut stack = Stack {
            supervisor: Some(Arc::new(supervisor)),
            config,
            _live: live,
            _turn: turn,
        };
        let timeout = self.timeout;
        let ready = stack.ask(async move |supervisor| {
            supervisor.built().await?;
            match tokio::time::timeout(timeout, supervisor.ready()).await {
                Ok(ready) => ready,
                Err(_) => Err(Failure {
                    reason: format!("not ready within {}", humantime::format_duration(timeout)),
                    services: supervisor.pending().await,
                }),
            }
        })?;
        let Err(failure) = ready else {
            return Ok(stack);
        };
        // Read once it has stopped, by when the log has the last output of
        // what failed. Stopping cannot add to what is wrong already.
        let log = stack.log_after_stopping();
        Err(Error::NotReady {
            reason: failure.reason,
            failed: failure.services,
            log,
        })
    }
}

/// A stack that is up. Dropping it stops it.
pub struct Stack {
    /// `None` once it has been stopped.
    supervisor: Option<Arc<Supervisor>>,
    config: ArigConfig,
    // In this order: the next in line may start once this is stopped.
    _live: Live,
    _turn: Turn,
}

impl Stack {
    /// The stack a config file describes. A relative path is taken from the
    /// current directory, which cargo sets to the package a test belongs to.
    pub fn from_file(path: impl AsRef<Path>) -> Builder {
        Builder {
            config: path.as_ref().to_path_buf(),
            timeout: READY_TIMEOUT,
            build: true,
            signals: true,
        }
    }

    /// Where a service is reached, as its block in the config declares it: the
    /// target of its `ready.tcp` or `ready.http`, or else its first published
    /// port.
    pub fn address(&self, service: &str) -> Result<Address> {
        self.known(service)
            .ok()
            .and_then(|()| self.config.address(service))
            .ok_or_else(|| Error::NoAddress {
                service: service.to_string(),
            })
    }

    /// The state of every service: the rows of `arig ps`.
    pub fn services(&self) -> Vec<ServiceSnapshot> {
        self.ask(async move |supervisor| supervisor.services().await)
            .unwrap_or_default()
    }

    /// What a service has written since the stack came up.
    pub fn logs(&self, service: &str) -> Result<String> {
        self.known(service)?;
        let service = service.to_string();
        self.ask(async move |supervisor| supervisor.log(Some(&service)).await)?
            .map_err(Error::failed)
    }

    /// Run a oneshot again, to its end.
    pub fn run(&self, oneshot: &str) -> Result<()> {
        let service = oneshot.to_string();
        self.ask(async move |supervisor| supervisor.run_oneshot(&service).await)?
            .map_err(Error::failed)
    }

    /// Stop one service and leave the rest running.
    pub fn stop(&self, service: &str) -> Result<()> {
        let service = service.to_string();
        self.ask(async move |supervisor| supervisor.stop_service(&service).await)?
            .map_err(Error::failed)
    }

    /// Start a service that was stopped, and wait until it is ready.
    pub fn start(&self, service: &str) -> Result<()> {
        let service = service.to_string();
        self.ask(async move |supervisor| supervisor.start_service(&service).await)?
            .map_err(Error::failed)
    }

    /// Stop and start a service, and wait until it is ready.
    pub fn restart(&self, service: &str) -> Result<()> {
        let service = service.to_string();
        self.ask(async move |supervisor| supervisor.restart_service(&service).await)?
            .map_err(Error::failed)
    }

    /// Stop the stack. An error is a stack that had already failed: a service
    /// that exited while it was up takes the rest down. Dropping the stack
    /// does the same but can only print what went wrong.
    pub fn down(mut self) -> Result<()> {
        self.finish()
    }

    fn known(&self, service: &str) -> Result<()> {
        match self.config.services.contains_key(service) {
            true => Ok(()),
            false => Err(Error::Failed {
                message: format!("no service '{service}' in this stack"),
            }),
        }
    }

    /// Run something against the supervisor, on the runtime it lives on.
    fn ask<T, F>(&self, f: impl FnOnce(Arc<Supervisor>) -> F + Send + 'static) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let Some(supervisor) = self.supervisor.clone() else {
            return Err(Error::Failed {
                message: "the stack has been stopped".to_string(),
            });
        };
        Ok(block(f(supervisor)))
    }

    fn finish(&mut self) -> Result<()> {
        let Some(supervisor) = self.supervisor.take() else {
            return Ok(());
        };
        supervisor.shutdown_handle().shutdown();
        // Nothing else holds it: `ask` has let go of its own by the time it
        // returns, and it borrows the stack until then.
        match Arc::into_inner(supervisor) {
            Some(supervisor) => block(supervisor.wait()).map_err(Error::failed),
            None => Ok(()),
        }
    }

    fn log_after_stopping(&mut self) -> String {
        let log = self.ask(async move |supervisor| {
            let shutdown = supervisor.shutdown_handle();
            shutdown.shutdown();
            shutdown.finished().await;
            supervisor.log(None).await.unwrap_or_default()
        });
        let _ = self.finish();
        let log = log.unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(LOG_LINES)..].join("\n")
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Err(err) = self.finish() {
            eprintln!("arig-test: the stack had failed: {err}");
        }
    }
}
