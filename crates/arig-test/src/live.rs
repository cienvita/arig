//! What the stacks of one process share: the runtime they run on, whose turn
//! it is in a directory, and stopping them all when the process ends.

use arig_core::supervisor::{ShutdownHandle, Supervisor};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, Once, PoisonError};
use std::thread::ThreadId;
use std::time::Duration;
use tokio::runtime::Runtime;

/// How long the stacks get to stop when the process is exiting. Longer than
/// the grace period of a service, short of what a CI job is given.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Never dropped, so a stack in a static can still be stopped at exit.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("arig-test")
        .enable_all()
        .build()
        .expect("start the runtime stacks run on")
});

/// Run a future on the shared runtime and wait for it on this thread. Unlike
/// `Runtime::block_on` this may be called from within another runtime, which
/// is where an async test calls it from.
pub fn block<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task = RUNTIME.spawn(async move {
        // The future is gone before its answer is out, and what it held with
        // it, which `Stack::finish` relies on.
        let answer = future.await;
        let _ = tx.send(answer);
    });
    match rx.recv() {
        Ok(answer) => answer,
        Err(_) => panic!(
            "a call into arig panicked (task finished: {})",
            task.is_finished()
        ),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A test that panicked while holding it left nothing half done.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The stacks to stop when the process ends.
#[derive(Default)]
struct Stacks {
    next: u64,
    up: HashMap<u64, ShutdownHandle>,
    /// The process is ending, and nothing is to be started anymore.
    closing: bool,
}

static STACKS: LazyLock<Mutex<Stacks>> = LazyLock::new(Default::default);

/// A stack's place among those to stop, given up on drop.
pub struct Live(u64);

impl Drop for Live {
    fn drop(&mut self) {
        lock(&STACKS).up.remove(&self.0);
    }
}

/// Start a supervisor on the shared runtime, and see to it that it is stopped
/// when the process ends.
pub fn start(
    signals: bool,
    start: impl FnOnce() -> anyhow::Result<Supervisor>,
) -> anyhow::Result<(Supervisor, Live)> {
    static AT_EXIT: Once = Once::new();
    AT_EXIT.call_once(|| {
        // Fails only for want of memory. The stack is still stopped on drop.
        unsafe { libc::atexit(stop_at_exit) };
    });
    let _runtime = RUNTIME.enter();
    if signals {
        handle_signals()?;
    }

    // Held throughout, so a stack is either among the ones that are stopped
    // or not started at all.
    let mut stacks = lock(&STACKS);
    if stacks.closing {
        drop(stacks);
        // The process is about to go, taking this thread with it. Returning
        // would report a failure that is not one.
        loop {
            std::thread::park();
        }
    }
    let supervisor = start()?;
    let id = stacks.next;
    stacks.next += 1;
    stacks.up.insert(id, supervisor.shutdown_handle());
    Ok((supervisor, Live(id)))
}

/// Stop every stack, and let no other start.
async fn stop_all() {
    let handles: Vec<ShutdownHandle> = {
        let mut stacks = lock(&STACKS);
        stacks.closing = true;
        stacks.up.values().cloned().collect()
    };
    for handle in &handles {
        handle.shutdown();
    }
    let stopped = async {
        for handle in &handles {
            handle.finished().await;
        }
    };
    if tokio::time::timeout(EXIT_TIMEOUT, stopped).await.is_err() {
        eprintln!("arig-test: gave up on stopping the stacks; services may be left running");
    }
}

/// Runs once `main` has returned or `exit` was called, which is the only
/// notice a stack in a static gets.
extern "C" fn stop_at_exit() {
    if lock(&STACKS).up.is_empty() {
        return;
    }
    // On a thread of its own: this one has had its thread locals destroyed,
    // which the runtime cannot do without.
    let _ = std::thread::spawn(|| block(stop_all())).join();
}

/// Have the signals that ask a process to end stop the stacks first. The
/// services lead process groups of their own, so a ctrl-c does not reach them.
fn handle_signals() -> anyhow::Result<()> {
    static INSTALLED: Mutex<bool> = Mutex::new(false);
    let mut installed = lock(&INSTALLED);
    if *installed {
        return Ok(());
    }

    #[cfg(unix)]
    let asked_to_end = {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        async move {
            // What a shell reports for a process the signal ended.
            tokio::select! {
                _ = interrupt.recv() => 128 + libc::SIGINT,
                _ = terminate.recv() => 128 + libc::SIGTERM,
            }
        }
    };
    #[cfg(windows)]
    let asked_to_end = {
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        async move {
            interrupt.recv().await;
            // STATUS_CONTROL_C_EXIT, as the default handler exits with.
            0xC000013Au32 as i32
        }
    };
    RUNTIME.spawn(async move {
        let code = asked_to_end.await;
        eprintln!("arig-test: stopping the stacks");
        stop_all().await;
        // They are all gone, so the exit handler must not wait for them on
        // the runtime this is a thread of.
        lock(&STACKS).up.clear();
        std::process::exit(code);
    });
    *installed = true;
    Ok(())
}

/// The directories this process has a stack in, and the thread that has it.
static TURNS: LazyLock<(Mutex<HashMap<PathBuf, ThreadId>>, Condvar)> =
    LazyLock::new(Default::default);

/// The right to have a stack in a directory, given up on drop.
pub struct Turn(PathBuf);

impl Turn {
    /// Wait for the directory to be free. `None` if this very thread has it,
    /// which waiting would never change.
    pub fn take(directory: &Path) -> Option<Self> {
        let (turns, freed) = &*TURNS;
        let me = std::thread::current().id();
        let mut held = lock(turns);
        while let Some(holder) = held.get(directory) {
            if *holder == me {
                return None;
            }
            held = freed.wait(held).unwrap_or_else(PoisonError::into_inner);
        }
        held.insert(directory.to_path_buf(), me);
        Some(Self(directory.to_path_buf()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let (turns, freed) = &*TURNS;
        lock(turns).remove(&self.0);
        freed.notify_all();
    }
}
