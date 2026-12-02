//! Turning a config `server` value into an endpoint, and starting this Mac's Rex server when it
//! isn't running.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use rex_client::{ControlClient, Endpoint, RexError};
use serde_json::{json, Value};

/// The config `server` value naming this Mac's Rex server, as resolution canonicalises it.
pub const LOCAL: &str = warden_config::resolve::LOCAL_SERVER;

/// Rex.app's bundle identifier, which Launch Services finds wherever the app is installed.
const REX_BUNDLE_ID: &str = "com.superlogical.rex";

/// The `rex` CLI inside Rex.app.
const REX_CLI: &str = "Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// The longest autostart waits for the CLI, however much time its caller has.
const AUTOSTART_DEADLINE: Duration = Duration::from_millis(2000);

/// `"local"` is this Mac's socket; anything else is a host label from the local server's
/// `hosts.list` (matched ignoring case, as Rex does), resolved to its first endpoint warden can
/// connect to.
#[cfg(test)]
pub fn resolve(server: &str, local: &ControlClient) -> Result<Endpoint, RexError> {
    resolve_until(server, local, Instant::now() + Duration::from_secs(10))
}

/// [`resolve`], waiting for `hosts.list` only until `deadline`.
pub fn resolve_until(
    server: &str,
    local: &ControlClient,
    deadline: Instant,
) -> Result<Endpoint, RexError> {
    if server == LOCAL {
        return Ok(Endpoint::local());
    }
    let (_, list) = local.call_seq_until("hosts.list", json!({}), deadline)?;
    let host = list["hosts"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|h| {
            h["label"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(server))
        })
        .ok_or_else(|| host_not_found(server))?;
    host["endpoints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(host_endpoint)
        .ok_or_else(|| {
            RexError::Protocol(format!("host {server:?} has no endpoint warden can reach"))
        })
}

/// A `hosts.list` endpoint (any form `rex -S` accepts) as an [`Endpoint`]: `unix:` and
/// `https://` forms parse as they are, and a bare `host[:port]` is HTTPS. Other schemes are
/// skipped.
fn host_endpoint(s: &str) -> Option<Endpoint> {
    if s.starts_with("unix:") || s.starts_with("https://") {
        s.parse().ok()
    } else if s.contains("://") {
        None
    } else {
        format!("https://{s}").parse().ok()
    }
}

/// Start this Mac's Rex server by running `rex server start` from Rex.app's bundle — idempotent,
/// and it returns once the server accepts connections. `rex server status` only reports a
/// stopped server. Bounded by [`AUTOSTART_DEADLINE`].
#[cfg(test)]
pub fn autostart_local() -> Result<(), RexError> {
    autostart_local_within(AUTOSTART_DEADLINE)
}

/// [`autostart_local`] waiting at most `limit` (and never more than [`AUTOSTART_DEADLINE`]) for
/// the CLI, so a caller with a budget passes what it has left.
pub fn autostart_local_within(limit: Duration) -> Result<(), RexError> {
    let cli = rex_app()?.join(REX_CLI);
    if !cli.is_file() {
        return Err(not_installed());
    }
    let mut child = Command::new(&cli)
        .args(["server", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| RexError::Protocol(format!("couldn't run {}: {e}", cli.display())))?;
    wait_bounded(&mut child, limit.min(AUTOSTART_DEADLINE));
    Ok(())
}

/// A Rex server build: its version and when it was built (RFC 3339 UTC, as Rex prints it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBuild {
    pub version: String,
    pub built_at: String,
}

/// The build `rex version` prints: its `rex <version>` and `built: <time>` lines.
pub fn parse_cli_version(out: &str) -> Option<ServerBuild> {
    let mut version = None;
    let mut built_at = None;
    for line in out.lines() {
        if let Some(v) = line.strip_prefix("rex ") {
            version.get_or_insert_with(|| v.trim().to_string());
        } else if let Some(t) = line.strip_prefix("built:") {
            built_at.get_or_insert_with(|| t.trim().to_string());
        }
    }
    Some(ServerBuild {
        version: version.filter(|v| !v.is_empty())?,
        built_at: built_at.filter(|t| !t.is_empty())?,
    })
}

/// The build a `server.version` reply names.
pub fn parse_server_version(reply: &Value) -> Option<ServerBuild> {
    Some(ServerBuild {
        version: reply["rex_version"].as_str()?.to_string(),
        built_at: reply["built_at"].as_str()?.to_string(),
    })
}

/// Whether `bundled` was built after `running`. Both are `Z` RFC 3339, so string order is time
/// order.
pub fn newer(running: &ServerBuild, bundled: &ServerBuild) -> bool {
    bundled.built_at > running.built_at
}

/// The last `rex version` answer, success or failure, keyed by the CLI's mtime.
static BUNDLED: Mutex<Option<(SystemTime, Result<ServerBuild, String>)>> = Mutex::new(None);

/// The answer `entry` holds for a CLI last modified at `mtime`, or `None` when it must be run.
fn cached(
    entry: Option<&(SystemTime, Result<ServerBuild, String>)>,
    mtime: SystemTime,
) -> Option<Result<ServerBuild, String>> {
    entry.filter(|(at, _)| *at == mtime).map(|(_, r)| r.clone())
}

/// The mtime of a CLI whose last `rex version` timed out, until one call has reported it.
static TIMED_OUT: Mutex<Option<SystemTime>> = Mutex::new(None);

/// What `rex version` timing out reads as, the once it is reported.
const DIDNT_FINISH: &str = "rex version didn't finish in time";

/// The answer for a CLI last modified at `mtime`: `entry`'s, else a timeout `timed_out` holds for
/// it — taken, so it is answered once and the next call runs the CLI again — else `None`: run it.
fn lookup(
    entry: Option<&(SystemTime, Result<ServerBuild, String>)>,
    timed_out: &mut Option<SystemTime>,
    mtime: SystemTime,
) -> Option<Result<ServerBuild, String>> {
    cached(entry, mtime).or_else(|| {
        timed_out
            .take()
            .filter(|at| *at == mtime)
            .map(|_| Err(DIDNT_FINISH.to_owned()))
    })
}

/// Whether a worker is running `rex version` now ([`bundled_build`]), so one runs at a time.
static READING: AtomicBool = AtomicBool::new(false);

/// The build of the `rex` CLI inside Rex.app as last read: `Ok(None)` while it is being read. It
/// never runs on the calling thread, so the main thread may ask: with no answer for the CLI as it
/// is now (its mtime), a worker runs it — at most one at a time, bounded by
/// [`AUTOSTART_DEADLINE`] — stores the answer and calls `read`. A run that times out is answered
/// as a failure once, uncached ([`lookup`]), so the call after that runs it again.
pub fn bundled_build(
    read: impl FnOnce() + Send + 'static,
) -> Result<Option<ServerBuild>, RexError> {
    let cli = rex_app()?.join(REX_CLI);
    let mtime = std::fs::metadata(&cli)
        .and_then(|m| m.modified())
        .map_err(|_| not_installed())?;
    let held = lookup(
        BUNDLED.lock().unwrap_or_else(|e| e.into_inner()).as_ref(),
        &mut TIMED_OUT.lock().unwrap_or_else(|e| e.into_inner()),
        mtime,
    );
    if let Some(answer) = held {
        return answer.map(Some).map_err(RexError::Protocol);
    }
    if READING.swap(true, Ordering::SeqCst) {
        return Ok(None);
    }
    let spawned = std::thread::Builder::new()
        .name("warden-rex-version".into())
        .spawn(move || {
            let ran = run_cli_version(&cli);
            match ran.cached() {
                Some(a) => *BUNDLED.lock().unwrap_or_else(|e| e.into_inner()) = Some((mtime, a)),
                None => {
                    log::warn!("Rex.app's {DIDNT_FINISH}");
                    *TIMED_OUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(mtime);
                }
            }
            READING.store(false, Ordering::SeqCst);
            read();
        });
    if let Err(e) = spawned {
        READING.store(false, Ordering::SeqCst);
        return Err(RexError::Protocol(format!("couldn't run rex version: {e}")));
    }
    Ok(None)
}

/// How one run of `rex version` ended.
#[derive(Debug)]
enum Ran {
    Build(ServerBuild),
    /// It couldn't run, exited non-zero or printed something unreadable.
    Failed(String),
    /// It didn't finish within [`AUTOSTART_DEADLINE`].
    TimedOut,
}

impl Ran {
    /// The answer [`BUNDLED`] keeps for this run: none for a timeout, which says nothing about
    /// the CLI.
    fn cached(self) -> Option<Result<ServerBuild, String>> {
        match self {
            Ran::Build(b) => Some(Ok(b)),
            Ran::Failed(why) => Some(Err(why)),
            Ran::TimedOut => None,
        }
    }
}

/// Run `cli version` and read the build it prints.
fn run_cli_version(cli: &std::path::Path) -> Ran {
    let mut child = match Command::new(cli)
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Ran::Failed(format!("couldn't run {}: {e}", cli.display())),
    };
    match wait_bounded(&mut child, AUTOSTART_DEADLINE) {
        None => return Ran::TimedOut,
        Some(st) if !st.success() => return Ran::Failed(format!("rex version {st}")),
        Some(_) => {}
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    match parse_cli_version(&out) {
        Some(b) => Ran::Build(b),
        None => Ran::Failed("couldn't read the output of rex version".into()),
    }
}

/// Where Launch Services has Rex.app. Asked through `NSWorkspace`, not `mdfind`: Spotlight's
/// index can be switched off, and then `mdfind` finds nothing while Launch Services still knows.
fn rex_app() -> Result<PathBuf, RexError> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;
    let path = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(REX_BUNDLE_ID))
        .and_then(|url| url.path());
    path.map(|p| PathBuf::from(p.to_string()))
        .ok_or_else(not_installed)
}

/// The error code for a `server` label missing from the host list — warden's own, so it can't be
/// mistaken for Rex's `not_found`, which methods such as `session.create` also answer.
pub const HOST_NOT_FOUND: &str = "host_not_found";

/// `server` isn't in the local server's host list.
pub fn host_not_found(server: &str) -> RexError {
    RexError::Api {
        code: HOST_NOT_FOUND.into(),
        message: format!("no host labelled {server:?} in Rex's host list"),
        status: 404,
    }
}

fn not_installed() -> RexError {
    RexError::Api {
        code: "not_installed".into(),
        message: "Rex isn't installed on this Mac".into(),
        status: 0,
    }
}

/// Wait for `child` until `deadline` passes, then kill it. Returns its exit status, or `None`
/// when it was killed. The server it starts is its own process, so killing a slow CLI leaves a
/// starting server running.
fn wait_bounded(child: &mut std::process::Child, deadline: Duration) -> Option<ExitStatus> {
    let until = Instant::now() + deadline;
    while Instant::now() < until {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_version_parses() {
        let out = "rex 0.1.0-preview.27\ncommit: e48af6d\nbuilt: 2026-12-01T21:29:44Z\napi: revision 31 (supports 0 to 31)\n";
        assert_eq!(
            parse_cli_version(out),
            Some(ServerBuild {
                version: "0.1.0-preview.27".into(),
                built_at: "2026-12-01T21:29:44Z".into()
            })
        );
        assert_eq!(parse_cli_version("garbage"), None);
    }

    #[test]
    fn a_cached_answer_holds_until_the_cli_changes() {
        let t0 = SystemTime::UNIX_EPOCH;
        let t1 = t0 + std::time::Duration::from_secs(1);
        let failed = (t0, Err::<ServerBuild, String>("rex version failed".into()));
        assert_eq!(
            cached(Some(&failed), t0),
            Some(Err("rex version failed".into())),
            "a failure is answered from the cache, never run again"
        );
        assert_eq!(cached(Some(&failed), t1), None, "a changed CLI runs again");
        assert_eq!(cached(None, t0), None);
        let build = ServerBuild {
            version: "v".into(),
            built_at: "b".into(),
        };
        assert_eq!(cached(Some(&(t0, Ok(build.clone()))), t0), Some(Ok(build)));
    }

    #[test]
    fn a_timeout_is_never_cached() {
        let build = ServerBuild {
            version: "v".into(),
            built_at: "b".into(),
        };
        assert!(Ran::TimedOut.cached().is_none(), "a timeout runs again");
        assert_eq!(
            Ran::Failed("rex version exited with 1".into()).cached(),
            Some(Err("rex version exited with 1".into()))
        );
        assert_eq!(Ran::Build(build.clone()).cached(), Some(Ok(build)));
    }

    #[test]
    fn a_timeout_is_answered_once_then_run_again() {
        let t0 = SystemTime::UNIX_EPOCH;
        let t1 = t0 + Duration::from_secs(1);
        let mut timed_out = Some(t0);
        assert_eq!(
            lookup(None, &mut timed_out, t0),
            Some(Err(DIDNT_FINISH.to_owned())),
            "the sync after the timeout reads it as a failure"
        );
        assert_eq!(lookup(None, &mut timed_out, t0), None, "the next runs it");
        let mut stale = Some(t0);
        assert_eq!(lookup(None, &mut stale, t1), None, "a changed CLI runs");
        let build = ServerBuild {
            version: "v".into(),
            built_at: "b".into(),
        };
        let mut timed_out = Some(t0);
        assert_eq!(
            lookup(Some(&(t0, Ok(build.clone()))), &mut timed_out, t0),
            Some(Ok(build)),
            "a cached answer wins"
        );
    }

    #[test]
    fn server_version_parses() {
        let v = json!({"rex_version":"0.1.0-preview.25","built_at":"2026-11-20T10:00:00Z","api_revision":30});
        assert_eq!(
            parse_server_version(&v).unwrap().version,
            "0.1.0-preview.25"
        );
        assert_eq!(parse_server_version(&json!({})), None);
    }

    #[test]
    fn only_a_later_build_is_newer() {
        let b = |t: &str| ServerBuild {
            version: t.into(),
            built_at: t.into(),
        };
        assert!(newer(
            &b("2026-11-20T10:00:00Z"),
            &b("2026-12-01T21:29:44Z")
        ));
        assert!(!newer(
            &b("2026-12-01T21:29:44Z"),
            &b("2026-12-01T21:29:44Z")
        ));
        assert!(!newer(
            &b("2026-12-02T00:00:00Z"),
            &b("2026-12-01T21:29:44Z")
        ));
    }

    #[test]
    fn host_endpoint_forms() {
        assert_eq!(
            host_endpoint("remote-host:7297"),
            Some(Endpoint::Https {
                host: "remote-host".into(),
                port: 7297
            })
        );
        assert_eq!(
            host_endpoint("unix:/tmp/s.sock"),
            Some(Endpoint::Unix("/tmp/s.sock".into()))
        );
        assert_eq!(host_endpoint("ssh://remote-host"), None);
    }

    /// Manual: finds Rex.app through Launch Services, starts its server, and connects to it
    /// (`cargo test -p warden-app autostart -- --ignored`). Leaves the server running.
    #[test]
    #[ignore = "needs Rex installed"]
    fn autostart_finds_rex() {
        assert!(rex_app().is_ok());
        assert_eq!(autostart_local(), Ok(()));
        let client = rex_client::ClientInfo {
            kind: "other",
            name: "warden-test".into(),
            version: "0".into(),
        };
        assert!(ControlClient::connect(&Endpoint::local(), &client).is_ok());
    }
}
