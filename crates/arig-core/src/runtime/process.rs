//! The built-in runtime: services are commands run through the system shell.

use super::{Exit, OutputStream, RunningService, Runtime, SpawnedService, StopOutcome};
use crate::config::{ServiceConfig, ServiceType};
use crate::event::{Bus, event};
use crate::probe::HostContext;
use async_trait::async_trait;
use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// The name this runtime registers under.
pub const NAME: &str = "process";

/// How long a service gets to exit after being signalled before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

pub struct ProcessRuntime {
    bus: Bus,
}

impl ProcessRuntime {
    pub fn new(bus: Bus) -> Self {
        Self { bus }
    }
}

#[async_trait]
impl Runtime for ProcessRuntime {
    fn name(&self) -> &'static str {
        NAME
    }

    fn validate(&self, name: &str, spec: &ServiceConfig) -> anyhow::Result<()> {
        if spec.command.is_none() {
            anyhow::bail!("service '{name}' has no command");
        }
        Ok(())
    }

    async fn spawn(&self, name: &str, spec: &ServiceConfig) -> anyhow::Result<SpawnedService> {
        let mut child = spawn_child(spec)?;
        #[cfg(windows)]
        let job = match win::Job::adopt(&child) {
            Ok(job) => Some(job),
            Err(err) => {
                event!(
                    self.bus,
                    "arig: cannot put '{name}' in a job ({err}); killing it will not reach what its shell launched"
                );
                None
            }
        };
        let stdout = child.stdout.take().map(|s| Box::new(s) as OutputStream);
        let stderr = child.stderr.take().map(|s| Box::new(s) as OutputStream);
        let hook = spec.shutdown.as_ref().map(|sd| ResolvedShutdown {
            command: sd.command.clone(),
            timeout: sd.timeout,
            working_dir: spec.working_dir.clone(),
            env: spec.env.clone(),
        });

        Ok(SpawnedService {
            handle: Box::new(ProcessChild {
                #[cfg(unix)]
                leader: None,
                name: name.to_string(),
                child,
                #[cfg(windows)]
                job,
                hook,
                bus: self.bus.clone(),
            }),
            stdout,
            stderr,
        })
    }
}

/// A shutdown hook with the service context it inherits, resolved at spawn
/// time so stopping does not need the config back.
struct ResolvedShutdown {
    command: String,
    timeout: Duration,
    working_dir: Option<String>,
    env: HashMap<String, String>,
}

pub struct ProcessChild {
    name: String,
    child: tokio::process::Child,
    /// The group being stopped, since the child has no id left to go by once
    /// it has ended. Only set for a stop: long after one, the number may be
    /// some other group's.
    #[cfg(unix)]
    leader: Option<u32>,
    /// The job the service runs in, which is how a kill reaches the whole
    /// tree. `None` if it could not be set up, and the kill then reaches the
    /// shell alone.
    #[cfg(windows)]
    job: Option<win::Job>,
    hook: Option<ResolvedShutdown>,
    bus: Bus,
}

#[async_trait]
impl RunningService for ProcessChild {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    async fn wait(&mut self) -> anyhow::Result<Exit> {
        Ok(self.child.wait().await?.into())
    }

    async fn try_exit(&mut self) -> Option<Exit> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.into()),
            Ok(None) => None,
            Err(e) => {
                event!(self.bus, "arig: cannot check on '{}' ({e})", self.name);
                None
            }
        }
    }

    fn begin_stop(&mut self) {
        // A hooked service is stopped by running its hook, which happens in
        // finish_stop; signalling it here would race that.
        if self.hook.is_none() {
            self.signal();
        }
    }

    async fn finish_stop(&mut self) -> StopOutcome {
        let Some(hook) = self.hook.take() else {
            // begin_stop already signalled it, so this is just the wait.
            return self.wait_or_kill(STOP_GRACE).await;
        };

        let mut cmd = Command::new(shell_program());
        cmd.args(shell_args(&hook.command))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ref dir) = hook.working_dir {
            cmd.current_dir(dir);
        }
        cmd.envs(&hook.env);
        configure_child(&mut cmd);

        event!(self.bus, "arig: running shutdown hook for '{}'", self.name);
        let mut hook_child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                event!(
                    self.bus,
                    "arig: shutdown hook for '{}' failed to spawn ({e}), signalling",
                    self.name
                );
                self.signal();
                // Use the configured hook timeout, not the default grace
                // period, since the operator set it expecting the service to
                // need that long to stop.
                return self.wait_or_kill(hook.timeout).await;
            }
        };

        let stopped = tokio::time::timeout(hook.timeout, self.child.wait()).await;
        // Kill the hook's whole process group, then reap it so it doesn't
        // become a zombie and its subprocesses don't become orphans. On
        // Windows the job object owns the tree, so the kill below covers it.
        if let Some(pid) = hook_child.id() {
            kill_process_group(pid);
        }
        let _ = hook_child.kill().await;
        let _ = hook_child.wait().await;

        if let Ok(Ok(status)) = stopped {
            return StopOutcome::Exited(status.into());
        }

        // The hook ran but the service is still up. Signal it and give it the
        // grace period before force-killing.
        event!(
            self.bus,
            "arig: {} did not stop after shutdown hook, signalling",
            self.name
        );
        self.signal();
        self.wait_or_kill(STOP_GRACE).await
    }

    async fn kill(&mut self) {
        // The command runs under a shell that may have forked rather than
        // exec'd, so killing the pid alone leaves the actual work running as
        // an orphan. The child leads its own process group; kill that.
        #[cfg(unix)]
        let pid = self.child.id().or(self.leader);
        #[cfg(windows)]
        let pid = self.child.id();
        if let Some(pid) = pid {
            kill_process_group(pid);
        }
        // The Windows counterpart of the group kill above.
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        // tokio's kill reaps the child as well as signalling it.
        let _ = self.child.kill().await;
        #[cfg(unix)]
        if let Some(pid) = pid {
            unix::kill_until_gone(pid).await;
        }
    }
}

impl ProcessChild {
    fn signal(&mut self) {
        #[cfg(unix)]
        {
            self.leader = self.child.id();
        }
        send_shutdown_signal(&self.child);
    }

    /// Wait out `grace` and kill whatever is left. This is where a service
    /// that ignores the shutdown signal ends up, and an ignored disposition is
    /// inherited across fork and exec, so the shell's children are as likely
    /// to still be there as the shell: kill through the same path `kill` takes
    /// rather than reaching for the pid.
    async fn wait_or_kill(&mut self, grace: Duration) -> StopOutcome {
        let stopped = async {
            let status = self.child.wait().await;
            // The shell going is not the service gone. What it launched may
            // take longer to shut down, or not know that it should: a child
            // being forked as the signal lands can miss it.
            #[cfg(unix)]
            if let Some(pid) = self.leader {
                unix::group_gone(pid).await;
            }
            #[cfg(windows)]
            if let Some(job) = &self.job {
                job.gone().await;
            }
            status
        };
        match tokio::time::timeout(grace, stopped).await {
            Ok(Ok(status)) => StopOutcome::Exited(status.into()),
            _ => {
                event!(
                    self.bus,
                    "arig: {} did not stop in time, force killing",
                    self.name
                );
                self.kill().await;
                StopOutcome::Killed
            }
        }
    }
}

fn spawn_child(service: &ServiceConfig) -> anyhow::Result<tokio::process::Child> {
    // `validate` has already rejected a service with no command; this keeps
    // spawn_child honest for callers that skip it.
    let command = service
        .command
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("service has no command"))?;

    let mut cmd = Command::new(shell_program());
    cmd.args(shell_args(command))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Oneshots get an empty stdin. A command that prompts sees EOF and takes
    // its non-interactive path (or fails loudly) instead of blocking on a read
    // that never resolves and stalling the wave. Long-running services keep the
    // inherited stdin, since the foreground service may legitimately want it.
    if service.service_type == ServiceType::Oneshot {
        cmd.stdin(Stdio::null());
    }

    if let Some(dir) = &service.working_dir {
        cmd.current_dir(dir);
    }
    cmd.envs(&service.env);
    configure_child(&mut cmd);

    Ok(cmd.spawn()?)
}

/// How much of a command's output `run_to_exit` keeps: the end of it.
const OUTPUT_TAIL: usize = 4096;

/// How long output may keep arriving after the command itself has exited.
/// Bounded because work left in the background holds the pipes open.
const OUTPUT_DRAIN: Duration = Duration::from_millis(200);

/// Run one shell line to its exit and hand back the end of what it printed.
/// Dropping the future before then kills the command and what it started, so
/// a caller may put a limit on it or abandon it.
pub async fn run_to_exit(command: &str, context: &HostContext) -> std::io::Result<(Exit, String)> {
    let mut cmd = Command::new(shell_program());
    cmd.args(shell_args(command))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = &context.working_dir {
        cmd.current_dir(dir);
    }
    cmd.envs(&context.env);
    configure_child(&mut cmd);

    let child = cmd.spawn()?;
    let mut tree = KillOnDrop {
        // A failure leaves the kill reaching the shell alone. One that has
        // exited already cannot be adopted and does not need to be.
        #[cfg(windows)]
        job: win::Job::adopt(&child).ok(),
        child,
    };
    let stdout = tree.child.stdout.take();
    let stderr = tree.child.stderr.take();

    let mut tail = Vec::new();
    let status = {
        let reading = read_tail(stdout, stderr, &mut tail);
        tokio::pin!(reading);
        let mut ended = false;
        let status = loop {
            tokio::select! {
                status = tree.child.wait() => break status?,
                _ = &mut reading, if !ended => ended = true,
            }
        };
        if !ended {
            let _ = tokio::time::timeout(OUTPUT_DRAIN, &mut reading).await;
        }
        status
    };
    Ok((status.into(), String::from_utf8_lossy(&tail).into_owned()))
}

/// Read both streams until they end, keeping the last `OUTPUT_TAIL` bytes.
async fn read_tail(
    mut stdout: Option<impl AsyncRead + Unpin>,
    mut stderr: Option<impl AsyncRead + Unpin>,
    tail: &mut Vec<u8>,
) {
    async fn read(stream: &mut Option<impl AsyncRead + Unpin>, buf: &mut [u8]) -> usize {
        match stream {
            // An error ends the stream as far as anyone here is concerned.
            Some(stream) => stream.read(buf).await.unwrap_or(0),
            None => 0,
        }
    }

    let (mut out, mut err) = ([0u8; 1024], [0u8; 1024]);
    while stdout.is_some() || stderr.is_some() {
        tokio::select! {
            n = read(&mut stdout, &mut out), if stdout.is_some() => match n {
                0 => stdout = None,
                n => tail.extend_from_slice(&out[..n]),
            },
            n = read(&mut stderr, &mut err), if stderr.is_some() => match n {
                0 => stderr = None,
                n => tail.extend_from_slice(&err[..n]),
            },
        }
        let excess = tail.len().saturating_sub(OUTPUT_TAIL);
        tail.drain(..excess);
    }
}

/// A command that must not outlive whoever is waiting on it.
struct KillOnDrop {
    child: tokio::process::Child,
    #[cfg(windows)]
    job: Option<win::Job>,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        // No pid once it has been reaped: it finished, and what it left
        // running in the background it left on purpose.
        let Some(pid) = self.child.id() else {
            return;
        };
        kill_process_group(pid);
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

/// Ask a child to stop: CTRL_BREAK on Windows, SIGTERM to its process group on
/// unix. Both rely on `configure_child` having given it its own group.
fn send_shutdown_signal(child: &tokio::process::Child) {
    let Some(pid) = child.id() else {
        return;
    };

    #[cfg(windows)]
    win::send_ctrl_break(pid);

    #[cfg(unix)]
    unix::send_sigterm(pid);
}

/// Kill a process group: a shutdown hook and whatever it started, or a
/// service whose shell forked. A no-op on Windows, which has no counterpart
/// addressed by pid: a service is killed through its job instead, and a
/// hook's tree goes when the supervisor's own job closes.
fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    unix::send_sigkill(pid);

    #[cfg(windows)]
    let _ = pid;
}

fn configure_child(cmd: &mut Command) {
    #[cfg(windows)]
    win::configure_child(cmd);

    #[cfg(unix)]
    unix::configure_child(cmd);
}

fn shell_program() -> &'static str {
    if cfg!(windows) { "cmd" } else { "sh" }
}

fn shell_args(command: &str) -> Vec<&str> {
    if cfg!(windows) {
        vec!["/C", command]
    } else {
        vec!["-c", command]
    }
}

// ---------------------------------------------------------------------------
// Windows: GenerateConsoleCtrlEvent
// ---------------------------------------------------------------------------
#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleWindow,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JobObjectBasicAccountingInformation, QueryInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

    const CREATE_NO_WINDOW: u32 = 0x08000000;

    /// A job holding one service: the shell that was spawned and everything
    /// it goes on to launch. Killing the shell's process leaves the rest
    /// running; terminating the job does not.
    ///
    /// The service is assigned after it has been spawned, so a process its
    /// shell launches before that lands is not in the job. Closing that gap
    /// means spawning suspended, which the spawn API here does not offer.
    pub struct Job(HANDLE);

    // The handle is only ever passed to the job calls below, which may be
    // made from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn adopt(child: &tokio::process::Child) -> std::io::Result<Self> {
            let process = child
                .raw_handle()
                .ok_or_else(|| std::io::Error::other("the process has already exited"))?;
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                if AssignProcessToJobObject(job, process as HANDLE) == 0 {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(job);
                    return Err(err);
                }
                Ok(Self(job))
            }
        }

        /// Wait until every process in the job has ended. No limit: the caller
        /// has one.
        pub async fn gone(&self) {
            const INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

            while self.active() > 0 {
                tokio::time::sleep(INTERVAL).await;
            }
        }

        /// How many processes are running in the job. None if it cannot be
        /// asked, which is no reason to hold up a stop.
        fn active(&self) -> u32 {
            // Plain counters, for which all zeroes is a value.
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            let answered = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                )
            };
            match answered {
                0 => 0,
                _ => info.ActiveProcesses,
            }
        }

        /// Kill everything in the job. Nothing to do about a failure: the
        /// caller goes on to kill the shell itself either way.
        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // Closing the handle ends nothing: a service that exited by
            // itself may have left work running on purpose.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn has_console() -> bool {
        unsafe { !GetConsoleWindow().is_null() }
    }

    pub fn configure_child(cmd: &mut tokio::process::Command) {
        // CREATE_NEW_PROCESS_GROUP: each child leads its own group so we can
        // target it individually with GenerateConsoleCtrlEvent. It also
        // detaches the child from the parent's Ctrl+C; we drive shutdown
        // explicitly via send_ctrl_break.
        // CREATE_NO_WINDOW: a detached supervisor has no console, and without
        // this flag Windows allocates a fresh console window for every cmd.exe
        // child. We only add it when we're console-less so the foreground
        // case keeps sharing a console (CTRL_BREAK_EVENT needs that).
        let mut flags = CREATE_NEW_PROCESS_GROUP;
        if !has_console() {
            flags |= CREATE_NO_WINDOW;
        }
        cmd.creation_flags(flags);
    }

    /// Send CTRL_BREAK_EVENT to a single child's process group.
    /// CTRL_C_EVENT cannot be addressed to a non-zero group on Windows;
    /// CTRL_BREAK_EVENT can, and shutdown handlers in .NET / NATS / docker-CLI
    /// treat it equivalently.
    pub fn send_ctrl_break(pid: u32) {
        unsafe {
            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid);
        }
    }
}

// ---------------------------------------------------------------------------
// Unix: process groups + SIGTERM/SIGKILL
// ---------------------------------------------------------------------------
#[cfg(unix)]
mod unix {
    pub fn configure_child(cmd: &mut tokio::process::Command) {
        unsafe {
            cmd.pre_exec(|| {
                // Put child in its own process group so we can signal it
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }

    pub fn send_sigterm(pid: u32) {
        unsafe {
            // Signal the whole process group
            libc::kill(-(pid as i32), libc::SIGTERM);
        }
    }

    pub fn send_sigkill(pid: u32) {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }

    /// Wait until every process in a group has ended. No limit: the caller has
    /// one.
    pub async fn group_gone(pid: u32) {
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

        while group_alive(pid as i32) {
            tokio::time::sleep(INTERVAL).await;
        }
    }

    fn group_alive(group: i32) -> bool {
        if unsafe { libc::kill(-group, 0) } != 0 {
            return false;
        }
        // A process that has ended stays in its group until it is reaped, and
        // in a container whose init does not do that, for good.
        #[cfg(target_os = "linux")]
        if let Ok(processes) = std::fs::read_dir("/proc") {
            return processes.flatten().any(|process| {
                std::fs::read_to_string(process.path().join("stat"))
                    .is_ok_and(|stat| runs_in(&stat, group))
            });
        }
        true
    }

    /// Whether a line of `/proc/<pid>/stat` is a process of this group that
    /// has not ended. The name in it is free text, in parentheses.
    #[cfg(target_os = "linux")]
    pub fn runs_in(stat: &str, group: i32) -> bool {
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            return false;
        };
        let mut fields = rest.split(' ');
        let ended = matches!(fields.next(), Some("Z" | "X"));
        let in_group = fields.nth(1).and_then(|field| field.parse().ok()) == Some(group);
        in_group && !ended
    }

    /// Keep killing a process group until nothing is left in it. One signal
    /// is not enough everywhere: on macOS a member that is forking as the
    /// signal is delivered can leave a child the signal never reached.
    ///
    /// Bounded, since a member that has been killed stays in the group until
    /// its parent reaps it, and that is not ours to hurry. The group id cannot
    /// be handed to anything else while a member remains, so the repeats land
    /// on this group or on nothing.
    pub async fn kill_until_gone(pid: u32) {
        const ATTEMPTS: u32 = 50;
        const INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

        for _ in 0..ATTEMPTS {
            if unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } != 0 {
                return;
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc(command: &str, service_type: ServiceType) -> ServiceConfig {
        ServiceConfig {
            runtime: NAME.to_string(),
            command: Some(command.to_string()),
            build: None,
            service_type,
            working_dir: None,
            env: HashMap::new(),
            depends_on: Vec::new(),
            ready: None,
            timeout: None,
            shutdown: None,
            restart: Default::default(),
            address: None,
            blocks: Default::default(),
        }
    }

    #[test]
    fn a_service_with_no_command_is_rejected_before_it_spawns() {
        let mut spec = svc("unused", ServiceType::Service);
        spec.command = None;

        let err = ProcessRuntime::new(Bus::new(1))
            .validate("api", &spec)
            .err()
            .expect("a process service must have a command");
        assert!(err.to_string().contains("api"), "got: {err}");
    }

    // A command that blocks on stdin until it sees EOF. `cat` copies stdin to
    // stdout; `set /p` is a cmd builtin that reads one line, chosen over `more`
    // because the pager waits on the console even when stdin is redirected.
    fn stdin_reader() -> &'static str {
        if cfg!(windows) { "set /p X=" } else { "cat" }
    }

    /// A service whose shell forks its command and ignores the shutdown
    /// signal, which an ignored disposition passes on to the fork. Returns it
    /// once the fork has announced itself: acting before it exists would prove
    /// nothing. The reader is on the service's stdout, which the fork holds
    /// open for as long as it lives.
    #[cfg(unix)]
    async fn forked_service() -> (SpawnedService, Output) {
        // Scoped to the fixture: everything using it is unix-only, and an
        // import at module level would be unused on Windows.
        use tokio::io::AsyncBufReadExt;

        let mut spawned = ProcessRuntime::new(Bus::new(1))
            .spawn(
                "api",
                &svc(
                    "trap '' TERM; sh -c 'echo forked; sleep 300'",
                    ServiceType::Service,
                ),
            )
            .await
            .expect("spawn");
        let mut lines =
            tokio::io::BufReader::new(spawned.stdout.take().expect("stdout is piped")).lines();
        tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the fork must announce itself")
            .expect("read stdout");

        (spawned, lines)
    }

    #[cfg(unix)]
    type Output = tokio::io::Lines<tokio::io::BufReader<super::super::OutputStream>>;

    /// Whether everything the service forked is dead. Each of them inherited
    /// the write end of its stdout, so the pipe ends when the last one does.
    /// Asking the process group with signal 0 does not answer this: a killed
    /// process stays in its group until it is reaped, and how soon an orphan
    /// is reaped is up to the host.
    #[cfg(unix)]
    async fn forks_gone(mut output: Output) -> bool {
        let drained = async { while let Ok(Some(_)) = output.next_line().await {} };
        tokio::time::timeout(Duration::from_secs(10), drained)
            .await
            .is_ok()
    }

    /// A oneshot that overruns its timeout, and a build cut short by a
    /// shutdown, both end here. Killing the shell alone leaves whatever it
    /// forked running with nothing to reap it.
    #[cfg(unix)]
    #[tokio::test]
    async fn killing_a_service_takes_the_rest_of_its_process_group() {
        let (mut spawned, output) = forked_service().await;

        spawned.handle.kill().await;

        assert!(
            forks_gone(output).await,
            "the process group outlived the service"
        );
    }

    /// The path an ordinary `arig stop` takes. The signal is ignored here, so
    /// the stop runs out its grace period and force-kills, which is the case
    /// that used to leave the forked work behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_service_that_ignores_the_signal_takes_its_group_too() {
        let (mut spawned, output) = forked_service().await;

        spawned.handle.begin_stop();
        match spawned.handle.finish_stop().await {
            StopOutcome::Killed => {}
            StopOutcome::Exited(status) => panic!("the trap must outlast the signal, got {status}"),
        }

        assert!(
            forks_gone(output).await,
            "the process group outlived the stop"
        );
    }

    #[cfg(unix)]
    async fn stop(command: &str) -> (StopOutcome, Duration, bool) {
        use tokio::io::AsyncBufReadExt;

        let mut spawned = ProcessRuntime::new(Bus::new(1))
            .spawn("api", &svc(command, ServiceType::Service))
            .await
            .expect("spawn");
        let mut lines =
            tokio::io::BufReader::new(spawned.stdout.take().expect("stdout is piped")).lines();
        lines.next_line().await.expect("read").expect("a line");

        let asked = std::time::Instant::now();
        spawned.handle.begin_stop();
        let outcome = spawned.handle.finish_stop().await;
        (outcome, asked.elapsed(), forks_gone(lines).await)
    }

    /// The shell dies of the signal at once here. A stop that took that for
    /// the end of it would leave the rest running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fork_that_outlives_its_shell_is_stopped_too() {
        let (outcome, _, gone) =
            stop("(trap '' TERM; echo up; while :; do sleep 0.1; done) & wait").await;

        assert!(matches!(outcome, StopOutcome::Killed));
        assert!(gone, "the fork outlived the stop");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_waits_for_what_is_still_shutting_down_after_its_shell() {
        let (outcome, took, _) =
            stop("(trap 'sleep 1; exit' TERM; echo up; while :; do sleep 0.1; done) & wait").await;

        assert!(matches!(outcome, StopOutcome::Exited(_)));
        assert!(took >= Duration::from_secs(1), "took {took:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_ended_does_not_count_as_running() {
        assert!(unix::runs_in("7 (a) b) S 1 42 42 0", 42));
        assert!(!unix::runs_in("7 (a) b) Z 1 42 42 0", 42));
        assert!(!unix::runs_in("7 (a) b) S 1 41 42 0", 42));
    }

    /// The shell is what the runtime spawned, and the program it launched is
    /// what has to go. That program holds the service's stderr for as long as
    /// it lives, so the pipe ending is the evidence that it did not.
    #[cfg(windows)]
    #[tokio::test]
    async fn killing_a_service_takes_what_its_shell_launched() {
        use tokio::io::AsyncReadExt;

        let mut spawned = ProcessRuntime::new(Bus::new(1))
            .spawn(
                "api",
                &svc("ping -n 60 127.0.0.1 > NUL", ServiceType::Service),
            )
            .await
            .expect("spawn");
        // Long enough for the shell to have launched it.
        tokio::time::sleep(Duration::from_secs(2)).await;

        spawned.handle.kill().await;

        let mut stderr = spawned.stderr.take().expect("stderr is piped");
        let mut rest = Vec::new();
        let ended =
            tokio::time::timeout(Duration::from_secs(10), stderr.read_to_end(&mut rest)).await;
        assert!(ended.is_ok(), "what the shell launched outlived the kill");
    }

    /// `start /b` leaves the program running and lets the shell exit, and ping
    /// carries on after a ctrl-break.
    #[cfg(windows)]
    async fn stop_what_the_shell_left(pings: u32) -> (StopOutcome, Duration, bool) {
        use tokio::io::AsyncReadExt;

        let command = format!("start /b ping -n {pings} 127.0.0.1 > NUL");
        let mut spawned = ProcessRuntime::new(Bus::new(1))
            .spawn("api", &svc(&command, ServiceType::Service))
            .await
            .expect("spawn");
        tokio::time::sleep(Duration::from_secs(1)).await;

        let asked = std::time::Instant::now();
        spawned.handle.begin_stop();
        let outcome = spawned.handle.finish_stop().await;
        let took = asked.elapsed();

        // Held by ping for as long as it runs.
        let mut stderr = spawned.stderr.take().expect("stderr is piped");
        let mut rest = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(1), stderr.read_to_end(&mut rest));
        (outcome, took, ended.await.is_ok())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_program_that_outlives_its_shell_is_stopped_too() {
        let (outcome, _, gone) = stop_what_the_shell_left(60).await;

        assert!(matches!(outcome, StopOutcome::Killed));
        assert!(gone, "the program outlived the stop");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_stop_waits_for_a_program_that_is_still_finishing() {
        let (outcome, took, gone) = stop_what_the_shell_left(4).await;

        assert!(matches!(outcome, StopOutcome::Exited(_)));
        assert!(took >= Duration::from_secs(1), "took {took:?}");
        assert!(gone, "the program outlived the stop");
    }

    #[tokio::test]
    async fn oneshot_stdin_is_closed() {
        let mut child =
            spawn_child(&svc(stdin_reader(), ServiceType::Oneshot)).expect("spawn oneshot");

        // The regression is a hang, so the assertion is that it terminates at
        // all. Exit status is up to the command's own EOF handling.
        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("oneshot stdin should be at EOF, not waiting on the terminal")
            .expect("wait on oneshot");
    }
}
