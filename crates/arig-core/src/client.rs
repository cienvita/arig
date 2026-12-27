use crate::ipc;
use crate::protocol::{self, FailedService, Readiness, Request, ServiceSnapshot};
use anyhow::{Context, Result};
use std::path::Path;
use std::time::{Duration, Instant};

const DOWN_POLL: Duration = Duration::from_millis(200);

/// What a command has to show once it has worked. Printing is left to the
/// caller, which knows what format was asked for.
pub enum Done {
    /// A line saying what happened, for a reader. Carries nothing a script
    /// could not get from the exit status.
    Message(String),
    /// The rows of `ps`, and the config file the stack was started from.
    Services {
        rows: Vec<ServiceSnapshot>,
        config: Option<String>,
    },
    /// One service's row, with the rest of the stack for what its row says
    /// about its dependencies.
    Service {
        row: ServiceSnapshot,
        all: Vec<ServiceSnapshot>,
    },
}

pub async fn down(workspace: &Path, timeout: Duration) -> Result<Done> {
    let deadline = Instant::now() + timeout;
    let endpoint = ipc::Endpoint::for_workspace(workspace)?;
    let stream = ipc::connect(&endpoint)
        .await
        .with_context(|| format!("no supervisor at {}", endpoint.address))?;

    let resp = protocol::exchange(stream, &Request::Down)
        .await
        .context("exchange down")?;
    if !resp.ok {
        anyhow::bail!("down: {}", resp.error.unwrap_or_else(|| "unknown".into()));
    }

    while ipc::probe(&endpoint).await {
        if Instant::now() >= deadline {
            anyhow::bail!(
                "the stack did not stop within {}; it is still stopping",
                humantime::format_duration(timeout)
            );
        }
        tokio::time::sleep(DOWN_POLL).await;
    }
    Ok(Done::Message("stopped".to_string()))
}

/// A stack that did not come up, or not in time, with the services that is
/// down to. An error of its own so the json can carry them as data.
#[derive(Debug)]
pub struct NotReady {
    message: String,
    pub failed: Vec<FailedService>,
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NotReady {}

/// How long to spend finding out what a `wait` that ran out was waiting for.
const PENDING_TIMEOUT: Duration = Duration::from_secs(2);

/// What a stack that is still coming up is waiting for, read off its rows. A
/// service it has not got to yet has none, and one whose image is being pulled
/// does not either, so there may be nothing to name.
pub(crate) fn still_pending(rows: &[ServiceSnapshot]) -> Vec<FailedService> {
    rows.iter()
        .filter_map(|row| {
            let phase = match row.status.as_str() {
                "building" => protocol::PHASE_BUILD,
                "starting" => protocol::PHASE_START,
                protocol::RUNNING if row.kind == "oneshot" => protocol::PHASE_RUN,
                protocol::RUNNING if row.ready == Readiness::Pending => protocol::PHASE_READY,
                _ => return None,
            };
            Some(FailedService::new(&row.name, phase))
        })
        .collect()
}

/// Block until the supervisor reports every wave up and every probe passed.
pub async fn wait(workspace: &Path, timeout: Duration) -> Result<Done> {
    let endpoint = ipc::Endpoint::for_workspace(workspace)?;
    let stream = ipc::connect(&endpoint)
        .await
        .with_context(|| format!("no supervisor at {}", endpoint.address))?;

    // The supervisor holds the connection until it is up, so the timeout is
    // on the exchange rather than on a poll loop.
    let log = supervisor_log(workspace);
    let resp = match tokio::time::timeout(timeout, protocol::exchange(stream, &Request::Wait)).await
    {
        // A supervisor that dies outright answers nothing, so the reason for
        // it is only in its log.
        Ok(resp) => resp.with_context(|| format!("check {} for details", log.display()))?,
        Err(_) => {
            let failed = match tokio::time::timeout(PENDING_TIMEOUT, ps(workspace)).await {
                Ok(Ok(Done::Services { rows, .. })) => still_pending(&rows),
                _ => Vec::new(),
            };
            let mut message = format!(
                "services were not ready within {}",
                humantime::format_duration(timeout)
            );
            if !failed.is_empty() {
                let names: Vec<String> = failed
                    .iter()
                    .map(|f| format!("'{}' ({})", f.service, f.phase))
                    .collect();
                message.push_str(&format!("; still waiting on {}", names.join(", ")));
            }
            return Err(NotReady { message, failed }.into());
        }
    };
    if !resp.ok {
        let reason = resp.error.unwrap_or_else(|| "unknown".into());
        // Nothing in the log explains a supervisor that is merely older.
        if predates(&reason) {
            anyhow::bail!("wait: {}", explain(Some(reason), "wait"));
        }
        return Err(NotReady {
            message: format!("wait: {reason}. check {} for details", log.display()),
            failed: resp.failed,
        }
        .into());
    }
    Ok(Done::Message("ready".to_string()))
}

pub async fn stop(workspace: &Path, service: &str, timeout: Duration) -> Result<Done> {
    let req = Request::Stop {
        service: service.to_string(),
    };
    lifecycle(
        workspace,
        req,
        timeout,
        "stop",
        &format!("'{service}' stopped"),
    )
    .await
}

pub async fn start(
    workspace: &Path,
    service: &str,
    no_wait: bool,
    timeout: Duration,
) -> Result<Done> {
    let req = Request::Start {
        service: service.to_string(),
        no_wait,
    };
    lifecycle(workspace, req, timeout, "start", &started(service)).await
}

pub async fn restart(
    workspace: &Path,
    service: &str,
    build: bool,
    no_wait: bool,
    timeout: Duration,
) -> Result<Done> {
    let req = Request::Restart {
        service: service.to_string(),
        build,
        no_wait,
    };
    lifecycle(
        workspace,
        req,
        timeout,
        "restart",
        &format!("'{service}' restarted"),
    )
    .await
}

pub async fn build(workspace: &Path, service: &str, timeout: Duration) -> Result<Done> {
    let req = Request::Build {
        service: service.to_string(),
    };
    lifecycle(
        workspace,
        req,
        timeout,
        "build",
        &format!("'{service}' built"),
    )
    .await
}

pub async fn run(workspace: &Path, service: &str, timeout: Duration) -> Result<Done> {
    let req = Request::Run {
        service: service.to_string(),
    };
    lifecycle(
        workspace,
        req,
        timeout,
        "run",
        &format!("'{service}' completed"),
    )
    .await
}

/// What a start got as far as. The supervisor reports success either way and
/// does not say whether a probe was involved, so the client cannot claim the
/// service is ready: a service with no `ready:` block never was checked. What
/// the exit code means is in the README.
fn started(service: &str) -> String {
    format!("'{service}' started")
}

/// Send a lifecycle command and report what the supervisor made of it. The
/// supervisor holds the connection until the command settles, so the timeout
/// covers the whole operation rather than the round trip.
async fn lifecycle(
    workspace: &Path,
    req: Request,
    timeout: Duration,
    verb: &str,
    done: &str,
) -> Result<Done> {
    let endpoint = ipc::Endpoint::for_workspace(workspace)?;
    let stream = ipc::connect(&endpoint)
        .await
        .with_context(|| format!("no supervisor at {}", endpoint.address))?;

    let resp = match tokio::time::timeout(timeout, protocol::exchange(stream, &req)).await {
        Ok(resp) => resp.with_context(|| format!("exchange {verb}"))?,
        Err(_) => anyhow::bail!(
            "{verb} did not finish within {}",
            humantime::format_duration(timeout)
        ),
    };
    if !resp.ok {
        anyhow::bail!("{verb}: {}", explain(resp.error, verb));
    }
    Ok(Done::Message(done.to_string()))
}

/// A supervisor too old for a command rejects it as a malformed request,
/// which reads like a bug rather than the version skew it is.
fn explain(error: Option<String>, verb: &str) -> String {
    let reason = error.unwrap_or_else(|| "unknown".into());
    if predates(&reason) {
        return format!(
            "this supervisor predates `arig {verb}`; bounce the stack to pick up the new binary"
        );
    }
    reason
}

/// Whether a refusal is the supervisor failing to parse the request at all,
/// which from a client it accepted a connection from means it is older.
fn predates(reason: &str) -> bool {
    reason.contains("parse request")
}

/// Where a detached supervisor's own output goes. Fixed rather than read from
/// the config, since it holds whatever a supervisor printed before its
/// configured logging was up.
fn supervisor_log(workspace: &Path) -> std::path::PathBuf {
    workspace.join(".arig/var/supervisor.log")
}

pub async fn ps(workspace: &Path) -> Result<Done> {
    let endpoint = ipc::Endpoint::for_workspace(workspace)?;
    let stream = ipc::connect(&endpoint)
        .await
        .with_context(|| format!("no supervisor at {}", endpoint.address))?;

    let resp = protocol::exchange(stream, &Request::Ps)
        .await
        .context("exchange ps")?;
    if !resp.ok {
        anyhow::bail!("ps: {}", resp.error.unwrap_or_else(|| "unknown".into()));
    }
    Ok(Done::Services {
        rows: resp.services.unwrap_or_default(),
        config: resp.config,
    })
}

/// One service's row out of what `ps` reports.
pub async fn status(workspace: &Path, service: &str) -> Result<Done> {
    let Done::Services { rows: all, .. } = ps(workspace).await? else {
        unreachable!("ps answers with services");
    };
    let Some(row) = all.iter().find(|s| s.name == service).cloned() else {
        anyhow::bail!("status: no service '{service}' in this stack");
    };
    Ok(Done::Service { row, all })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Readiness;

    fn row(name: &str, status: &str, depends_on: &[&str]) -> ServiceSnapshot {
        ServiceSnapshot {
            name: name.to_string(),
            kind: "service".to_string(),
            wave: 0,
            pid: Some(1),
            status: status.to_string(),
            ready: Readiness::Unchecked,
            desired: Some("up".to_string()),
            restarts: 0,
            uptime_secs: None,
            depends_on: depends_on.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn a_request_the_supervisor_cannot_parse_is_explained_as_version_skew() {
        let older = "parse request: unknown variant `wait`, expected `ps` or `down`";
        let explained = explain(Some(older.to_string()), "wait");
        assert!(
            explained.contains("predates `arig wait`"),
            "got: {explained}"
        );

        let refusal = "'api' is already running";
        assert_eq!(explain(Some(refusal.to_string()), "start"), refusal);
    }

    #[test]
    fn a_stack_still_coming_up_says_what_it_is_waiting_for() {
        let mut probing = row("db", "running", &[]);
        probing.ready = Readiness::Pending;
        let mut migrating = row("migrate", "running", &[]);
        migrating.kind = "oneshot".to_string();
        let rows = [
            probing,
            migrating,
            row("api", "building", &[]),
            row("up", "running", &[]),
            row("done", "completed", &[]),
        ];

        assert_eq!(
            still_pending(&rows),
            [("db", "ready"), ("migrate", "run"), ("api", "build")]
                .map(|(name, phase)| FailedService::new(name, phase))
        );
    }
}
