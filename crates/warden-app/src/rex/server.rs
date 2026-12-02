//! Turning a config `server` value into an endpoint, and starting this Mac's Rex server when it
//! isn't running.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
    let child = Command::new(&cli)
        .args(["server", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| RexError::Protocol(format!("couldn't run {}: {e}", cli.display())))?;
    wait_bounded(child, limit.min(AUTOSTART_DEADLINE));
    Ok(())
}

/// A Rex server build: its version and when it was built (RFC 3339 UTC, as Rex prints it).
#[allow(dead_code)] // consumed by the Update Rex Server menu item
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBuild {
    pub version: String,
    pub built_at: String,
}

/// The build `rex version` prints: its `rex <version>` and `built: <time>` lines.
#[allow(dead_code)] // consumed by the Update Rex Server menu item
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
#[allow(dead_code)] // consumed by the Update Rex Server menu item
pub fn parse_server_version(reply: &Value) -> Option<ServerBuild> {
    Some(ServerBuild {
        version: reply["rex_version"].as_str()?.to_string(),
        built_at: reply["built_at"].as_str()?.to_string(),
    })
}

/// Whether `bundled` was built after `running`. Both are `Z` RFC 3339, so string order is time
/// order.
#[allow(dead_code)] // consumed by the Update Rex Server menu item
pub fn newer(running: &ServerBuild, bundled: &ServerBuild) -> bool {
    bundled.built_at > running.built_at
}

/// The last `rex version` answer, keyed by the CLI's mtime.
#[allow(dead_code)] // consumed by the Update Rex Server menu item
static BUNDLED: Mutex<Option<(SystemTime, ServerBuild)>> = Mutex::new(None);

/// The build of the `rex` CLI inside Rex.app. Repeat calls cost one `stat` until the CLI file
/// changes. Bounded by [`AUTOSTART_DEADLINE`].
#[allow(dead_code)] // consumed by the Update Rex Server menu item
pub fn bundled_build() -> Result<ServerBuild, RexError> {
    let cli = rex_app()?.join(REX_CLI);
    let mtime = std::fs::metadata(&cli)
        .and_then(|m| m.modified())
        .map_err(|_| not_installed())?;
    if let Some((at, build)) = BUNDLED.lock().ok().and_then(|g| g.clone()) {
        if at == mtime {
            return Ok(build);
        }
    }
    let mut child = Command::new(&cli)
        .arg("version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| RexError::Protocol(format!("couldn't run {}: {e}", cli.display())))?;
    let until = Instant::now() + AUTOSTART_DEADLINE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RexError::Protocol("rex version didn't finish".into()));
            }
        }
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    let build = parse_cli_version(&out)
        .ok_or_else(|| RexError::Protocol("couldn't read the output of rex version".into()))?;
    if let Ok(mut g) = BUNDLED.lock() {
        *g = Some((mtime, build.clone()));
    }
    Ok(build)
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

/// Wait for `child` until `deadline` passes, then kill it. The server it starts is its own
/// process, so killing a slow CLI leaves a starting server running.
fn wait_bounded(mut child: std::process::Child, deadline: Duration) {
    let until = Instant::now() + deadline;
    while Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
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
