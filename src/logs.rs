//! `arig logs`: print what the file sink wrote for one service, or for the
//! supervisor itself. Reads the
//! files directly, so it works with no supervisor running and shows the last
//! session's output after a stack has gone down.

use crate::config::ArigConfig;
use crate::sink::file::SESSION_LOG;
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often a followed log is checked for more.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(200);

pub fn logs(
    config: &ArigConfig,
    service: Option<&str>,
    tail: Option<usize>,
    follow: bool,
) -> Result<()> {
    // Also what keeps the name from being anything but a file in the session
    // directory: it has to be a key in the config.
    if let Some(service) = service
        && !config.services.contains_key(service)
    {
        anyhow::bail!("no service '{service}' in this stack");
    }
    let session = latest_session(&config.dirs.logs)?;
    let path = session.join(format!("{}.log", service.unwrap_or(SESSION_LOG)));
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => anyhow::bail!(
            "{} has written no log in {}; it has not started in that session",
            service.map_or("the supervisor".to_string(), |name| format!("'{name}'")),
            session.display()
        ),
        Err(err) => return Err(err).with_context(|| format!("open {}", path.display())),
    };

    let mut seen = Vec::new();
    file.read_to_end(&mut seen)
        .with_context(|| format!("read {}", path.display()))?;
    let shown = match tail {
        Some(lines) => last_lines(&seen, lines),
        None => &seen[..],
    };
    let mut out = std::io::stdout().lock();
    if !emit(&mut out, shown)? || !follow {
        return Ok(());
    }

    // The file is opened for append by its writer and never truncated, so
    // reading on from where the last read ended picks up exactly what is new.
    let mut more = Vec::new();
    loop {
        std::thread::sleep(FOLLOW_INTERVAL);
        more.clear();
        file.read_to_end(&mut more)
            .with_context(|| format!("read {}", path.display()))?;
        if !more.is_empty() && !emit(&mut out, &more)? {
            return Ok(());
        }
    }
}

/// Write to the reader. `false` means the reader has gone away, which ends
/// the command without being a failure: `arig logs api | head` is ordinary.
fn emit(out: &mut impl Write, bytes: &[u8]) -> Result<bool> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err).context("write to stdout"),
    }
}

/// The most recent session directory under `base`. Sessions are named by a
/// timestamp of fixed width, so the greatest name is the newest. The `latest`
/// link beside them is not used: creating it can fail, on Windows without the
/// privilege for symlinks in particular, and that failure is not reported.
fn latest_session(base: &Path) -> Result<PathBuf> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            anyhow::bail!("no logs in {}; nothing has run here yet", base.display())
        }
        Err(err) => return Err(err).with_context(|| format!("read {}", base.display())),
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
        .max()
        .map(|name| base.join(name))
        .ok_or_else(|| anyhow::anyhow!("no logs in {}; nothing has run here yet", base.display()))
}

/// The last `count` lines of `bytes`. A final line with no newline yet, one
/// its writer is partway through, counts as a line.
fn last_lines(bytes: &[u8], count: usize) -> &[u8] {
    if count == 0 {
        return &[];
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let start = body
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(count - 1)
        .map(|(at, _)| at + 1)
        .unwrap_or(0);
    &bytes[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("arig-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn the_last_lines_are_cut_at_line_boundaries() {
        assert_eq!(last_lines(b"a\nb\nc\n", 2), b"b\nc\n");
        assert_eq!(last_lines(b"a\nb\nc\n", 1), b"c\n");
        assert_eq!(last_lines(b"a\nb\nc\n", 0), b"");
        assert_eq!(last_lines(b"a\nb\nc\n", 9), b"a\nb\nc\n");
        assert_eq!(last_lines(b"", 3), b"");
    }

    #[test]
    fn a_line_still_being_written_counts_as_a_line() {
        assert_eq!(last_lines(b"a\nb\npart", 2), b"b\npart");
    }

    #[test]
    fn the_newest_session_is_the_one_read() {
        let base = temp_dir("logs-latest");
        for name in [
            "20260101000000000",
            "20260301000000000",
            "20260201000000000",
        ] {
            std::fs::create_dir(base.join(name)).expect("create session");
        }
        // Not sessions: the link the supervisor leaves, and anything else
        // that ends up in the directory.
        std::fs::create_dir(base.join("latest")).expect("create latest");
        std::fs::write(base.join("notes.txt"), "").expect("write file");

        let session = latest_session(&base).expect("a session");

        assert_eq!(session, base.join("20260301000000000"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_workspace_that_never_ran_says_so() {
        let base = temp_dir("logs-none");

        let err = latest_session(&base).expect_err("no sessions");
        assert!(err.to_string().contains("nothing has run"), "got: {err}");

        let err = latest_session(&base.join("missing")).expect_err("no directory");
        assert!(err.to_string().contains("nothing has run"), "got: {err}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
