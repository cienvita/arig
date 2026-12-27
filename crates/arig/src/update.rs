use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use ureq::Agent;

const RELEASES: &str = "https://github.com/cienvita/arig/releases";
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;

/// Replace the running executable with the latest release, if it is newer.
pub fn run() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let agent = agent(true);
    let tag = latest_tag(&agent, RELEASES)?;
    let latest = parse_version(&tag).with_context(|| format!("unexpected release tag '{tag}'"))?;
    if Some(latest) <= parse_version(current) {
        println!("arig {current} is up to date (latest release is {tag})");
        return Ok(());
    }
    let asset = asset_name(env::consts::OS, env::consts::ARCH)?;
    println!("downloading {asset} {tag}");
    let binary = download(&agent, RELEASES, &tag, &asset)?;
    // Resolve symlinks so the binary is replaced rather than the link.
    let exe = env::current_exe()?.canonicalize()?;
    replace_exe(&exe, &binary).with_context(|| format!("cannot replace {}", exe.display()))?;
    println!("updated {} from {current} to {tag}", exe.display());
    Ok(())
}

fn agent(https_only: bool) -> Agent {
    Agent::config_builder()
        .https_only(https_only)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .into()
}

/// The releases/latest page redirects to the newest published tag, which
/// avoids the rate limit on the GitHub API.
fn latest_tag(agent: &Agent, releases: &str) -> Result<String> {
    let resp = agent
        .get(format!("{releases}/latest"))
        .config()
        .max_redirects(0)
        .max_redirects_will_error(false)
        .build()
        .call()?;
    resp.headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .and_then(|url| url.rsplit_once("/tag/"))
        .map(|(_, tag)| tag.to_string())
        .context("no published release found")
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
    let mut next = || parts.next()?.parse().ok();
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn asset_name(os: &str, arch: &str) -> Result<String> {
    let target = match (os, arch) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc.exe",
        _ => bail!("no release binary for {os} {arch}"),
    };
    Ok(format!("arig-{target}"))
}

fn download(agent: &Agent, releases: &str, tag: &str, asset: &str) -> Result<Vec<u8>> {
    let url = format!("{releases}/download/{tag}/{asset}");
    let sums = fetch(agent, &format!("{url}.sha256"))?;
    let binary = fetch(agent, &url)?;
    verify(&binary, &String::from_utf8(sums)?)?;
    Ok(binary)
}

fn fetch(agent: &Agent, url: &str) -> Result<Vec<u8>> {
    let mut resp = agent.get(url).call().with_context(|| url.to_string())?;
    resp.body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()
        .with_context(|| url.to_string())
}

fn verify(data: &[u8], sums: &str) -> Result<()> {
    let expected = sums.split_whitespace().next().unwrap_or("");
    let actual: String = Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("checksum mismatch: expected '{expected}', got '{actual}'");
    }
    Ok(())
}

fn with_suffix(exe: &Path, suffix: &str) -> PathBuf {
    let mut path = exe.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn replace_exe(exe: &Path, binary: &[u8]) -> Result<()> {
    let new = with_suffix(exe, &format!(".new-{}", std::process::id()));
    let result = write_new(&new, binary).and_then(|()| swap(exe, &new));
    if result.is_err() {
        // The original error is the one worth reporting.
        let _ = fs::remove_file(&new);
    }
    result
}

fn write_new(path: &Path, binary: &[u8]) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o755);
    let mut file = opts.open(path)?;
    file.write_all(binary)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(not(windows))]
fn swap(exe: &Path, new: &Path) -> Result<()> {
    Ok(fs::rename(new, exe)?)
}

/// Windows cannot overwrite a running executable but can rename it. The old
/// file stays until the next update, when it is overwritten.
#[cfg(windows)]
fn swap(exe: &Path, new: &Path) -> Result<()> {
    let old = with_suffix(exe, ".old");
    fs::rename(exe, &old)?;
    if let Err(e) = fs::rename(new, exe) {
        fs::rename(&old, exe)
            .map_err(|undo| anyhow::anyhow!("{e}; restoring {} failed: {undo}", old.display()))?;
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    /// Serve one canned response per expected (path, response) pair.
    fn serve(responses: Vec<(&'static str, String)>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = thread::spawn(move || {
            for (path, response) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                assert_eq!(request, format!("GET {path} HTTP/1.1"));
                while !lines.next().unwrap().unwrap().is_empty() {}
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (base, handle)
    }

    fn ok(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn redirect(to: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(parse_version("v0.3.0"), Some((0, 3, 0)));
        assert!(parse_version("v0.10.0") > parse_version("0.9.9"));
        for bad in ["", "v1", "1.2", "1.2.3.4", "1.2.3-rc1", "v1.2.x"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert!(parse_version(env!("CARGO_PKG_VERSION")).is_some());
    }

    #[test]
    fn latest_tag_comes_from_redirect() {
        let (base, server) = serve(vec![(
            "/latest",
            redirect("https://example.com/releases/tag/v1.2.3"),
        )]);
        assert_eq!(latest_tag(&agent(false), &base).unwrap(), "v1.2.3");
        server.join().unwrap();
    }

    #[test]
    fn no_release_is_an_error() {
        let (base, server) = serve(vec![("/latest", redirect("https://example.com/releases"))]);
        assert!(latest_tag(&agent(false), &base).is_err());
        server.join().unwrap();
    }

    #[test]
    fn download_checks_the_checksum() {
        for (sum, good) in [(ABC_SHA256, true), ("00", false), ("", false)] {
            let (base, server) = serve(vec![
                ("/download/v1.2.3/x.sha256", ok(&format!("{sum}  x\n"))),
                ("/download/v1.2.3/x", ok("abc")),
            ]);
            let result = download(&agent(false), &base, "v1.2.3", "x");
            assert_eq!(result.is_ok(), good, "{sum}");
            server.join().unwrap();
        }
    }

    #[test]
    fn replace_exe_swaps_contents_and_cleans_up() {
        let dir = env::temp_dir().join(format!("arig-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("arig.exe");
        fs::write(&exe, "one").unwrap();
        // Twice, so that Windows also covers an existing .old file.
        for content in ["two", "three"] {
            replace_exe(&exe, content.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&exe).unwrap(), content);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(fs::metadata(&exe).unwrap().permissions().mode() & 0o100, 0);
        }
        let expected = if cfg!(windows) { 2 } else { 1 };
        assert_eq!(fs::read_dir(&dir).unwrap().count(), expected);
        fs::remove_dir_all(&dir).unwrap();
    }
}
