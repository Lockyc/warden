use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use rex_client::fake::{FakeServer, Reply};
use rex_client::{ClientInfo, Endpoint, RexError};
use serde_json::{json, Value};

use super::column::StackSide;
use super::layout::Layout;
use super::store::{PaneRecord, RexStore};
use super::windows::{AgentState, AgentWindow, BlockStatus};
use super::{HubEvent, RexHub};

const WAIT: Duration = Duration::from_secs(3);

fn info() -> ClientInfo {
    ClientInfo {
        kind: "app",
        name: "warden-test".into(),
        version: "0.0.0".into(),
    }
}

fn hub_on(endpoint: Endpoint, dir: &tempfile::TempDir) -> (RexHub, PathBuf) {
    let path = dir.path().join("rex-sessions.json");
    (RexHub::for_test(path.clone(), info(), endpoint), path)
}

fn view(session_id: &str, block_id: &str, owner: Option<&str>) -> Value {
    let mut block = json!({
        "block_id": block_id,
        "creator_name": "com.superlogical.terminal",
        "flavor": "com.superlogical.terminal.shell",
    });
    if let Some(o) = owner {
        block["owner"] = json!(o);
    }
    json!({"client_id": "client:fake-1", "view": {
        "revision": 1, "session_id": session_id, "windows": [{
            "window_id": "window:1",
            "layers": [{"layer_id": "layer:1", "kind": "tiled", "bounds": [0, 0, 1, 1],
                        "layout": {"rect": [0, 0, 1, 1], "block_id": block_id},
                        "blocks": [block]}],
        }],
    }})
}

/// A fake that lists `sessions`, creates `session:new` / `block:new`, and attaches any session
/// with a single terminal block named after it.
fn scripted(sessions: Value) -> FakeServer {
    let fake = FakeServer::start();
    fake.reply("session.attach_all", json!({ "sessions": sessions }));
    fake.reply(
        "session.create",
        json!({"session_id": "session:new", "initial_windows": [
            {"window_id": "window:1", "block_ids": ["block:new"], "revision": 1}
        ]}),
    );
    fake.on("session.attach", |p, _| {
        let id = p["session_id"].as_str().unwrap_or_default();
        Reply::ok(view(id, &format!("block-of-{id}"), None))
    });
    fake
}

fn seed(path: &Path, pane: &str, server: &str, session_id: &str) {
    RexStore::load(path.to_path_buf()).set(
        pane,
        Some(PaneRecord {
            server: server.into(),
            session_id: session_id.into(),
            instance: None,
        }),
    );
}

fn next_event(rx: &Receiver<HubEvent>, want: impl Fn(&HubEvent) -> bool) -> HubEvent {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(ev) if want(&ev) => return ev,
            Ok(_) => continue,
            Err(e) => panic!("no matching hub event: {e}"),
        }
    }
}

#[test]
fn ensure_session_creates_when_unmapped() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);

    let t = hub
        .ensure_session(
            "tab-a",
            "local",
            Path::new("/work/proj"),
            Some("amux"),
            "proj · main",
        )
        .expect("ensure_session");
    assert_eq!(t.endpoint, fake.endpoint());
    assert_eq!(t.session_id, "session:new");
    assert_eq!(t.block_id, "block:new");

    let creates = fake.requests_for("session.create");
    assert_eq!(creates.len(), 1);
    let p = &creates[0].payload;
    assert_eq!(p["label"], "proj · main");
    let block = &p["initial_windows"][0]["layout"]["block"];
    assert_eq!(block["flavor"], "com.superlogical.terminal.shell");
    assert_eq!(block["options"]["cwd"], "/work/proj");
    assert_eq!(block["options"]["initial_input"], "amux\n");

    assert_eq!(
        RexStore::load(path).get("tab-a"),
        Some(&PaneRecord {
            server: "local".into(),
            session_id: "session:new".into(),
            instance: None,
        })
    );
    assert!(hub.claimed_session_ids(["tab-a"]).contains("session:new"));
}

#[test]
fn ensure_session_without_startup_types_nothing() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    let creates = fake.requests_for("session.create");
    let options = &creates[0].payload["initial_windows"][0]["layout"]["block"]["options"];
    assert!(options.get("initial_input").is_none(), "{options}");
}

#[test]
fn ensure_session_reattaches_when_mapped_and_alive() {
    let fake = scripted(json!([{"session_id": "session:old", "label": "proj · main"}]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "tab-a", "local", "session:old");
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    let t = hub
        .ensure_session(
            "tab-a",
            "local",
            Path::new("/work/proj"),
            Some("amux"),
            "proj · main",
        )
        .expect("ensure_session");
    assert!(fake.requests_for("session.create").is_empty());
    let attaches = fake.requests_for("session.attach");
    assert_eq!(attaches[0].payload["session_id"], "session:old");
    assert_eq!(t.session_id, "session:old");
    assert_eq!(t.block_id, "block-of-session:old");
}

#[test]
fn ensure_session_opens_a_terminal_in_an_empty_mapped_session() {
    let fake = scripted(json!([{"session_id": "session:old", "label": "proj · main"}]));
    // Its last window closed (its last agent tab): Rex keeps it, empty.
    fake.on("session.attach", |p, _| {
        let id = p["session_id"].as_str().unwrap_or_default();
        Reply::ok(windows_view(id, 3, &[]))
    });
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["block:9"], "revision": 4}),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "tab-a", "local", "session:old");
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    let t = hub
        .ensure_session(
            "tab-a",
            "local",
            Path::new("/work/proj"),
            Some("amux"),
            "proj · main",
        )
        .expect("ensure_session");
    assert!(fake.requests_for("session.create").is_empty(), "no orphan");
    let made = fake.requests_for("session.new_window");
    assert_eq!(made.len(), 1);
    assert_eq!(made[0].payload["session_id"], "session:old");
    assert_eq!(t.session_id, "session:old");
    assert_eq!(t.block_id, "block:9");
    assert_eq!(
        RexStore::load(path)
            .get("tab-a")
            .map(|r| r.session_id.clone()),
        Some("session:old".into())
    );
}

#[test]
fn stale_session_id_recreates() {
    let fake = scripted(json!([]));
    fake.on("session.attach", |p, _| {
        let id = p["session_id"].as_str().unwrap_or_default();
        if id == "session:old" {
            Reply::error("session_not_found", "no such session", 404)
        } else {
            Reply::ok(view(id, "block:new", None))
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "tab-a", "local", "session:old");
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    let t = hub
        .ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(fake.requests_for("session.create").len(), 1);
    assert_eq!(t.session_id, "session:new");
    assert_eq!(
        RexStore::load(path)
            .get("tab-a")
            .map(|r| r.session_id.as_str()),
        Some("session:new")
    );
}

#[test]
fn ensure_session_reports_unreachable_server() {
    let dir = tempfile::tempdir().unwrap();
    let missing = Endpoint::Unix(dir.path().join("no-server.sock"));
    let (hub, _) = hub_on(missing, &dir);
    let started = Instant::now();
    let r = hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main");
    assert_eq!(r.err(), Some(RexError::Unreachable));
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn destroy_removes_mapping_and_calls_session_destroy() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    hub.destroy("tab-a").expect("destroy");
    let destroys = fake.requests_for("session.destroy");
    assert_eq!(destroys.len(), 1);
    assert_eq!(destroys[0].payload["session_id"], "session:new");
    assert!(RexStore::load(path).get("tab-a").is_none());
    assert!(hub.claimed_session_ids(["tab-a"]).is_empty());
    hub.destroy("tab-a")
        .expect("destroying an unmapped pane is a no-op");
    assert_eq!(fake.requests_for("session.destroy").len(), 1);
}

#[test]
fn session_events_emit_sessions_changed() {
    let fake = scripted(json!([{"session_id": "session:a", "label": "a"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    let ids = |hub: &RexHub| -> Vec<String> {
        hub.live_sessions("local")
            .into_iter()
            .map(|s| s.id)
            .collect()
    };
    assert_eq!(ids(&hub), ["session:a"]);

    fake.push_event(
        "session_created",
        json!({"session": {"session_id": "session:b", "label": "b"}}),
    );
    next_event(
        &rx,
        |e| matches!(e, HubEvent::SessionsChanged { server } if server == "local"),
    );
    assert_eq!(ids(&hub), ["session:a", "session:b"]);
    let b = hub
        .live_sessions("local")
        .into_iter()
        .find(|s| s.id == "session:b");
    assert_eq!(b.map(|s| s.label), Some("b".to_string()));

    fake.push_event("session_destroyed", json!({"session_id": "session:a"}));
    next_event(&rx, |e| matches!(e, HubEvent::SessionsChanged { .. }));
    assert_eq!(ids(&hub), ["session:b"]);
}

#[test]
fn owner_changes_emit_owner_changed() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    fake.push_session_event(
        "session:new",
        "block_owner_changed",
        json!({"block_id": "block:new", "owner": "client:phone", "reason": "take"}),
    );
    let ev = next_event(&rx, |e| matches!(e, HubEvent::OwnerChanged { .. }));
    assert_eq!(
        ev,
        HubEvent::OwnerChanged {
            session_id: "session:new".into(),
            block_id: "block:new".into(),
            owner: Some("client:phone".into()),
        }
    );
    assert_eq!(
        hub.owner("session:new", "block:new"),
        Some("client:phone".into())
    );
}

#[test]
fn dropped_connection_resumes_and_rereads_sessions() {
    let fake = scripted(json!([{"session_id": "session:a", "label": "a"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    // While the connection is down, session:a goes away and session:c appears.
    fake.reply(
        "session.list",
        json!({"sessions": [{"session_id": "session:c", "label": "c"}]}),
    );
    fake.drop_control();
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Disconnected { server } if server == "local"),
    );
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Reconnected { server } if server == "local"),
    );

    let ids = fake.client_ids();
    assert_eq!(ids.len(), 2, "one reconnect");
    assert_eq!(ids[0], ids[1], "the reconnect resumed the same client");
    assert_eq!(fake.requests_for("session.list").len(), 1);
    let live: Vec<String> = hub
        .live_sessions("local")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(live, ["session:c"]);
    // The claimed session is attached again on the new connection.
    let attaches = fake.requests_for("session.attach");
    assert_eq!(
        attaches.last().map(|r| r.payload["session_id"].clone()),
        Some(json!("session:new"))
    );
}

#[test]
fn block_exited_reads_terminal_process() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    fake.reply(
        "com.superlogical.terminal.process",
        json!({"last_exit": null}),
    );
    assert!(!hub.block_exited("tab-a"), "still running");
    let req = fake.requests_for("com.superlogical.terminal.process");
    assert_eq!(req[0].payload["session_id"], "session:new");
    assert_eq!(req[0].payload["block_id"], "block:new");

    fake.reply(
        "com.superlogical.terminal.process",
        json!({"last_exit": {"exit_code": 0}}),
    );
    assert!(hub.block_exited("tab-a"), "exited");

    fake.fail(
        "com.superlogical.terminal.process",
        "session_not_found",
        "gone",
        404,
    );
    assert!(hub.block_exited("tab-a"), "session gone");
    assert!(!hub.block_exited("never-mapped"));
}

/// Manual, against this Mac's running Rex server (`cargo test -p warden-app real_server --
/// --ignored`): create, reattach, read the process, destroy. Touches only sessions labelled
/// `warden-hub-test`.
#[test]
#[ignore = "needs a running Rex server"]
fn real_server_ensure_reattach_destroy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    let hub = RexHub::new(path.clone(), info());
    let label = "warden-hub-test";
    let first = hub
        .ensure_session("t", "local", dir.path(), Some("echo hub-$((6*7))"), label)
        .expect("create");
    assert!(hub
        .live_sessions("local")
        .iter()
        .all(|s| s.id != first.session_id || s.label == label));
    let again = RexHub::new(path, info())
        .ensure_session("t", "local", dir.path(), None, label)
        .expect("reattach");
    assert_eq!(
        again, first,
        "a second hub reattaches the persisted session"
    );
    assert!(!hub.block_exited("t"), "the shell is still running");
    hub.destroy("t").expect("destroy");
    assert!(hub.block_exited("t") || hub.claimed_session_ids(["t"]).is_empty());
}

#[test]
fn resolve_reads_host_endpoints_from_hosts_list() {
    use rex_client::ControlClient;
    let fake = FakeServer::start();
    fake.reply(
        "hosts.list",
        json!({"hash": "h", "hosts": [
            {"label": "Remote-Host", "endpoints": ["remote-host.example.ts.net"]},
            {"label": "other", "endpoints": ["https://other.example:7297"]},
        ]}),
    );
    let c = ControlClient::connect(&fake.endpoint(), &info()).expect("connect");
    assert_eq!(super::server::resolve("local", &c), Ok(Endpoint::local()));
    assert_eq!(
        super::server::resolve("remote-host", &c),
        Ok(Endpoint::Https {
            host: "remote-host.example.ts.net".into(),
            port: 443
        })
    );
    assert_eq!(
        super::server::resolve("other", &c),
        Ok(Endpoint::Https {
            host: "other.example".into(),
            port: 7297
        })
    );
    assert!(matches!(
        super::server::resolve("nowhere", &c),
        Err(RexError::Api { .. })
    ));
}

/// A listener that accepts and never answers, holding each connection open; every accept is
/// reported on the returned receiver.
fn silent<L: Send + 'static, S: Send + 'static>(
    listener: L,
    accept: fn(&L) -> std::io::Result<S>,
) -> Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        while let Ok(s) = accept(&listener) {
            held.push(s);
            let _ = tx.send(());
        }
    });
    rx
}

#[test]
fn unreachable_remote_answers_within_budget() {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    let _accepts = silent(tcp, |l| l.accept().map(|(s, _)| s));
    let fake = scripted(json!([]));
    fake.reply(
        "hosts.list",
        json!({"hash": "h", "hosts": [
            {"label": "remote-host", "endpoints": [format!("127.0.0.1:{port}")]}
        ]}),
    );
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    let started = Instant::now();
    let r = hub.ensure_session("p", "remote-host", Path::new("/w"), None, "w · main");
    assert_eq!(r.err(), Some(RexError::Unreachable));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn reconnect_in_flight_never_holds_up_a_caller() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    // The server goes silent: the socket accepts but never answers, so the watcher's resume
    // hangs in its handshake.
    let sock = fake.socket_path().to_path_buf();
    drop(fake);
    next_event(&rx, |e| matches!(e, HubEvent::Disconnected { .. }));
    let _ = std::fs::create_dir_all(sock.parent().unwrap());
    let _ = std::fs::remove_file(&sock);
    let accepts = silent(
        std::os::unix::net::UnixListener::bind(&sock).unwrap(),
        |l| l.accept().map(|(s, _)| s),
    );
    accepts
        .recv_timeout(WAIT)
        .expect("the watcher's reconnect reached the server");

    let started = Instant::now();
    let r = hub.ensure_session("tab-b", "local", Path::new("/w"), None, "w · main");
    assert_eq!(r.err(), Some(RexError::Unreachable));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    let _ = std::fs::remove_dir_all(sock.parent().unwrap());
}

/// A local server that takes longer to start than anyone waits: sleeps its whole allowance.
fn slow_autostart(limit: Duration) -> Result<(), RexError> {
    std::thread::sleep(limit.min(Duration::from_secs(2)));
    Ok(())
}

#[test]
fn autostart_stays_within_each_callers_budget() {
    let dir = tempfile::tempdir().unwrap();
    let missing = Endpoint::Unix(dir.path().join("no-server.sock"));
    let hub = RexHub::for_test_autostart(
        dir.path().join("rex-sessions.json"),
        info(),
        missing,
        slow_autostart,
    );
    // Two tabs open together: the second waits behind the first caller's connect + autostart.
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|s| {
        let callers: Vec<_> = ["tab-a", "tab-b"]
            .into_iter()
            .map(|pane| {
                let (hub, barrier) = (&hub, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    let started = Instant::now();
                    let r = hub.ensure_session(pane, "local", Path::new("/w"), None, "w · main");
                    (r.err(), started.elapsed())
                })
            })
            .collect();
        for c in callers {
            let (err, took) = c.join().unwrap();
            assert_eq!(err, Some(RexError::Unreachable));
            assert!(took < Duration::from_secs(3), "a caller took {took:?}");
        }
    });
}

#[test]
fn ensure_session_calls_share_the_open_budget() {
    // A remote whose connection comes up but which never answers `session.attach`: the open
    // must give up inside the tab-open budget, not wait out the 10 s call default.
    let remote = scripted(json!([]));
    let local = scripted(json!([]));
    local.reply(
        "hosts.list",
        json!({"hash": "h", "hosts": [
            {"label": "remote-host", "endpoints": [remote.endpoint().to_string()]}
        ]}),
    );
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(local.endpoint(), &dir);
    hub.ensure_session("p", "remote-host", Path::new("/w"), None, "w · main")
        .expect("first open");
    remote.on("session.attach", |_, _| {
        Reply::ok(json!({})).after(Duration::from_secs(10))
    });

    let started = Instant::now();
    let r = hub.ensure_session("p", "remote-host", Path::new("/w"), None, "w · main");
    assert_eq!(r.err(), Some(RexError::Unreachable));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn concurrent_opens_of_one_pane_make_one_session() {
    let fake = scripted(json!([]));
    fake.on("session.create", |_, _| {
        Reply::ok(json!({"session_id": "session:new", "initial_windows": [
            {"window_id": "window:1", "block_ids": ["block:new"], "revision": 1}
        ]}))
        .after(Duration::from_millis(300))
    });
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let barrier = std::sync::Barrier::new(2);
    let targets: Vec<_> = std::thread::scope(|s| {
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (hub, barrier) = (&hub, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
                })
            })
            .collect();
        callers.into_iter().map(|c| c.join().unwrap()).collect()
    });
    assert_eq!(fake.requests_for("session.create").len(), 1);
    let sessions: Vec<_> = targets
        .into_iter()
        .map(|t| t.expect("both opens answer").session_id)
        .collect();
    assert_eq!(sessions, ["session:new", "session:new"]);
}

#[test]
fn destroy_if_exited_ends_only_a_finished_block() {
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    fake.reply(
        "com.superlogical.terminal.process",
        json!({"last_exit": null}),
    );
    assert!(!hub.destroy_if_exited("tab-a"));
    assert!(fake.requests_for("session.destroy").is_empty());
    assert!(hub.session_alive("tab-a") || hub.live_sessions("local").is_empty());

    fake.reply(
        "com.superlogical.terminal.process",
        json!({"last_exit": {"exit_code": 0}}),
    );
    fake.reply("session.list_blocks", blocks(&["block:new"]));
    assert!(hub.destroy_if_exited("tab-a"));
    assert_eq!(
        fake.requests_for("session.destroy").len(),
        1,
        "the pane's block was the session's last"
    );
    assert!(hub.claimed_session_ids(["tab-a"]).is_empty());
}

/// `session.list_blocks`' answer: one block per id.
fn blocks(ids: &[&str]) -> Value {
    let blocks: Vec<Value> = ids
        .iter()
        .map(|id| json!({"block_id": id, "label": "shell", "placement": "placed"}))
        .collect();
    json!({ "blocks": blocks })
}

#[test]
fn an_exited_pane_leaves_a_session_with_other_blocks() {
    let fake = scripted(json!([]));
    // A second window, made elsewhere, holds block:phone.
    fake.reply("session.list_blocks", blocks(&["block:new", "block:phone"]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    fake.reply(
        "com.superlogical.terminal.process",
        json!({"last_exit": {"exit_code": 0}}),
    );

    assert!(hub.destroy_if_exited("tab-a"), "the pane is done");
    assert!(
        fake.requests_for("session.destroy").is_empty(),
        "a window made elsewhere keeps the session"
    );
    assert!(RexStore::load(path).get("tab-a").is_none(), "forgotten");
    assert!(
        hub.claimed_session_ids(["tab-a"]).is_empty(),
        "so it lists as unclaimed"
    );
}

#[test]
fn session_alive_holds_while_the_server_is_disconnected() {
    let fake = scripted(json!([{"session_id": "session:new", "label": "w · main"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert!(hub.session_alive("tab-a"));
    drop(fake);
    next_event(&rx, |e| matches!(e, HubEvent::Disconnected { .. }));
    assert!(
        hub.session_alive("tab-a"),
        "a session isn't gone because warden's control link is"
    );
}

#[test]
fn session_alive_reads_the_live_list() {
    let fake = scripted(json!([{"session_id": "session:new", "label": "w · main"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    assert!(!hub.session_alive("tab-a"), "unmapped");
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert!(hub.session_alive("tab-a"));
    let rx = hub.subscribe();
    fake.push_event("session_destroyed", json!({"session_id": "session:new"}));
    next_event(&rx, |e| matches!(e, HubEvent::SessionsChanged { .. }));
    assert!(!hub.session_alive("tab-a"));
}

#[test]
fn tab_alive_counts_the_scratch_column_without_the_main_session() {
    let fake = scripted(json!([{"session_id": "session:new", "label": "w · scratch"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    assert!(!hub.tab_alive("tab-a"), "neither pane mapped");
    let column = crate::registry::secondary_id("tab-a");
    hub.ensure_session(&column, "local", Path::new("/w"), None, "w · scratch")
        .expect("ensure_session");
    assert!(
        !hub.session_alive("tab-a"),
        "no main-pane session (no agents)"
    );
    assert!(
        hub.tab_alive("tab-a"),
        "the column's terminals keep the tab live"
    );
}

/// [`scripted`] whose `session.attach` shows each block owned by `owner(fake)` (read when the
/// attach arrives, so a test can name the hub's own client id), and whose `session.own_block`
/// hands every asked-for block to the caller.
fn owned_by(owner: fn(&rex_client::fake::FakeHandle) -> Option<String>) -> FakeServer {
    let fake = scripted(json!([]));
    fake.on("session.attach", move |p, h| {
        let id = p["session_id"].as_str().unwrap_or_default();
        Reply::ok(view(id, "block:new", owner(h).as_deref()))
    });
    fake.on("session.own_block", |p, h| {
        let me = h.client_ids().last().cloned().unwrap_or_default();
        let blocks: Vec<Value> = p["block_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|b| json!({"block_id": b, "owner": me}))
            .collect();
        Reply::ok(json!({ "blocks": blocks }))
    });
    fake
}

fn me(h: &rex_client::fake::FakeHandle) -> Option<String> {
    h.client_ids().last().cloned()
}

fn nobody(_: &rex_client::fake::FakeHandle) -> Option<String> {
    None
}

fn phone(_: &rex_client::fake::FakeHandle) -> Option<String> {
    Some("client:phone".into())
}

const RESIZE: &str = "com.superlogical.terminal.resize";

#[test]
fn claim_takes_and_resizes_when_not_owner() {
    let fake = owned_by(nobody);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    assert_eq!(hub.claim("tab-a", 120, 40, Some((16, 32))), Ok(true));
    let methods: Vec<String> = fake
        .requests()
        .into_iter()
        .map(|r| r.method)
        .filter(|m| m == "session.own_block" || m == RESIZE)
        .collect();
    assert_eq!(methods, ["session.own_block", RESIZE], "take, then resize");
    let own = &fake.requests_for("session.own_block")[0].payload;
    assert_eq!(own["session_id"], "session:new");
    assert_eq!(own["block_ids"], json!(["block:new"]));
    assert_eq!(own["mode"], "take");
    let resize = &fake.requests_for(RESIZE)[0].payload;
    assert_eq!(resize["session_id"], "session:new");
    assert_eq!(resize["block_id"], "block:new");
    assert_eq!(
        resize["args"],
        json!({"columns": 120, "rows": 40, "cell_width_px": 16, "cell_height_px": 32})
    );

    // Without a cell size the resize leaves both cell fields out.
    let fake = owned_by(phone);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(hub.claim("tab-a", 80, 24, None), Ok(true));
    assert_eq!(fake.requests_for("session.own_block").len(), 1);
    assert_eq!(
        fake.requests_for(RESIZE)[0].payload["args"],
        json!({"columns": 80, "rows": 24})
    );
}

#[test]
fn claim_is_noop_when_already_owner() {
    // The attach shows warden's own client owning the block (it created it).
    let fake = owned_by(me);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    // Owning it already, warden still sends the size it has never asked for — but no take.
    assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(true));
    assert!(fake.requests_for("session.own_block").is_empty());
    assert_eq!(fake.requests_for(RESIZE).len(), 1);

    // Owner, at this size: every later claim costs no request at all. (The attach's status pull
    // runs alongside, on its own worker.)
    let sizing = || {
        fake.requests()
            .iter()
            .filter(|r| r.method != PROGRAM_STATUS && r.method != TITLE)
            .count()
    };
    let before = sizing();
    for _ in 0..5 {
        assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(false));
    }
    assert_eq!(sizing(), before, "no requests");

    // An unmapped pane has nothing to claim.
    assert_eq!(hub.claim("never-opened", 120, 40, None), Ok(false));
    assert_eq!(sizing(), before);
}

#[test]
fn owner_changed_event_rearms_claim() {
    let fake = owned_by(nobody);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(true));
    assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(false));

    fake.push_session_event(
        "session:new",
        "block_owner_changed",
        json!({"block_id": "block:new", "owner": "client:phone", "reason": "take"}),
    );
    next_event(
        &rx,
        |e| matches!(e, HubEvent::OwnerChanged { owner: Some(o), .. } if o == "client:phone"),
    );

    assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(true));
    assert_eq!(fake.requests_for("session.own_block").len(), 2);
    assert_eq!(fake.requests_for(RESIZE).len(), 2);
}

#[test]
fn resize_if_owner_skips_when_other_client_owns() {
    let fake = owned_by(phone);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    assert_eq!(hub.resize_if_owner("tab-a", 100, 30, None), Ok(false));
    assert!(fake.requests_for(RESIZE).is_empty());
    assert!(fake.requests_for("session.own_block").is_empty());

    // Once warden owns it, a new size goes out, and the same size again doesn't.
    assert_eq!(hub.claim("tab-a", 120, 40, None), Ok(true));
    assert_eq!(hub.resize_if_owner("tab-a", 100, 30, None), Ok(true));
    let last = fake
        .requests_for(RESIZE)
        .last()
        .map(|r| r.payload["args"].clone());
    assert_eq!(last, Some(json!({"columns": 100, "rows": 30})));
    assert_eq!(hub.resize_if_owner("tab-a", 100, 30, None), Ok(false));
    assert_eq!(fake.requests_for(RESIZE).len(), 2);
}

/// Manual, against this Mac's running Rex server (`cargo test -p warden-app real_server_claim --
/// --ignored`): a second client takes the block, warden claims it back at its own size, and the
/// terminal reports that size and warden as owner. Touches only sessions labelled
/// `warden-size-test`.
#[test]
#[ignore = "needs a running Rex server"]
fn real_server_claim_takes_the_size() {
    use rex_client::ControlClient;
    let dir = tempfile::tempdir().unwrap();
    let hub = RexHub::new(dir.path().join("rex-sessions.json"), info());
    let t = hub
        .ensure_session("t", "local", dir.path(), None, "warden-size-test")
        .expect("create");
    let other = ControlClient::connect(&Endpoint::local(), &info()).expect("second client");
    other
        .call("session.attach", json!({ "session_id": t.session_id }))
        .expect("attach");
    let size = |c: &ControlClient| {
        c.block_call(&t.session_id, &t.block_id, "size", Value::Null)
            .expect("terminal.size")
    };
    let result = (|| {
        other.call(
            "session.own_block",
            json!({"session_id": t.session_id, "block_ids": [t.block_id], "mode": "take"}),
        )?;
        other.block_call(
            &t.session_id,
            &t.block_id,
            "resize",
            json!({"columns": 50, "rows": 10}),
        )?;
        std::thread::sleep(Duration::from_millis(300));
        let before = size(&other);
        let claimed = hub.claim("t", 123, 37, Some((14, 28)))?;
        std::thread::sleep(Duration::from_millis(300));
        let again = hub.claim("t", 123, 37, Some((14, 28)))?;
        Ok::<_, RexError>((before, claimed, again, size(&other)))
    })();
    hub.destroy("t").expect("destroy");
    let list = other.call("session.list", json!({})).expect("session.list");
    assert!(
        !list.to_string().contains(&t.session_id),
        "the test session is gone"
    );
    let (before, claimed, again, after) = result.expect("claim round trip");
    eprintln!("before: {before}\nafter: {after}");
    assert_eq!(
        (before["columns"].clone(), before["rows"].clone()),
        (json!(50), json!(10))
    );
    assert!(claimed, "the claim sent");
    assert!(!again, "a second claim at the same size sends nothing");
    assert_eq!(
        (after["columns"].clone(), after["rows"].clone()),
        (json!(123), json!(37))
    );
}

#[test]
fn synthesized_tab_attaches_existing_session() {
    let fake = scripted(json!([{"session_id": "session:orphan", "label": "made elsewhere"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    hub.connect("local").expect("connect");

    let claimed = hub.claimed_session_ids(["tab-a", "tab-a::2"]);
    let tabs = super::unclaimed::synthesize("local", &hub.live_sessions("local"), &claimed);
    assert_eq!(tabs.len(), 1);
    let tab = &tabs[0];
    hub.adopt(&tab.key, "local", "session:orphan");
    let t = hub
        .ensure_session(&tab.key, "local", &tab.dir, None, &tab.title)
        .expect("attach the unclaimed session");
    assert_eq!(t.session_id, "session:orphan");
    assert_eq!(t.block_id, "block-of-session:orphan");
    assert!(fake.requests_for("session.create").is_empty());
    assert!(
        RexStore::load(path).get(&tab.key).is_none(),
        "an adoption is never persisted"
    );
    assert!(
        hub.claimed_session_ids([tab.key.as_str()]).is_empty(),
        "an open unclaimed session stays in the list it was opened from"
    );
    assert!(hub.session_alive(&tab.key));
}

#[test]
fn destroying_an_unopened_unclaimed_row_ends_its_session() {
    let fake = scripted(json!([{"session_id": "session:orphan", "label": "proj · main"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.connect("local").expect("connect");
    let key = "rex:session:orphan";
    assert!(hub.session_alive(key), "the row's dot is lit");
    hub.destroy(key).expect("destroy");
    let sent: Vec<_> = fake
        .requests_for("session.destroy")
        .iter()
        .map(|r| r.payload["session_id"].clone())
        .collect();
    assert_eq!(sent, [json!("session:orphan")]);
}

#[test]
fn an_adopted_session_that_ended_is_never_recreated() {
    let fake = scripted(json!([]));
    fake.on("session.attach", |_, _| {
        Reply::error("session_not_found", "no such session", 404)
    });
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.adopt("rex:session:gone", "local", "session:gone");
    let r = hub.ensure_session("rex:session:gone", "local", Path::new(""), None, "gone");
    assert!(
        matches!(r, Err(RexError::Api { ref code, .. }) if code == "session_not_found"),
        "{r:?}"
    );
    assert!(fake.requests_for("session.create").is_empty());
}

#[test]
fn old_session_becomes_unclaimed() {
    let remote = scripted(json!([]));
    let local = scripted(json!([{"session_id": "session:old", "label": "proj · main"}]));
    local.reply(
        "hosts.list",
        json!({"hash": "h", "hosts": [
            {"label": "remote-host", "endpoints": [remote.endpoint().to_string()]}
        ]}),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "t", "local", "session:old");
    let (hub, _) = hub_on(local.endpoint(), &dir);
    let unclaimed = |hub: &RexHub| -> Vec<String> {
        let claimed = hub.claimed_session_ids(["t", "t::2"]);
        super::unclaimed::synthesize("local", &hub.live_sessions("local"), &claimed)
            .into_iter()
            .map(|t| t.key)
            .collect()
    };

    hub.ensure_session("t", "local", Path::new("/w"), None, "w · main")
        .expect("open on local");
    assert!(unclaimed(&hub).is_empty(), "the tab claims it");

    // The tab's `server` changes: its pane now maps to a session on the remote.
    hub.ensure_session("t", "remote-host", Path::new("/w"), None, "w · main")
        .expect("open on the remote");
    assert_eq!(unclaimed(&hub), ["rex:session:old"]);
}

#[test]
fn a_session_whose_tab_left_the_config_is_unclaimed() {
    let fake = scripted(json!([{"session_id": "session:old", "label": "proj · main"}]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "deleted-tab", "local", "session:old");
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    assert!(hub.claimed_session_ids(["kept-tab"]).is_empty());
    assert_eq!(
        hub.claimed_session_ids(["deleted-tab"]),
        HashSet::from(["session:old".to_string()])
    );
}

#[test]
fn a_dropped_servers_sessions_stay_listed() {
    let fake = scripted(json!([{"session_id": "session:a", "label": "a"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.connect("local").expect("connect");
    drop(fake);
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Disconnected { server } if server == "local"),
    );
    let ids: Vec<String> = hub
        .live_sessions("local")
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(
        ids,
        ["session:a"],
        "a session isn't gone because its server is"
    );
}

/// Manual, against this Mac's running Rex server (`cargo test -p warden-app real_server_unclaimed
/// -- --ignored`): a session made outside warden lists as unclaimed, and its tab's pane attaches
/// it without making another. Touches only a session labelled `warden-unclaimed-test`, made and
/// destroyed here; reads the others' list and nothing more.
#[test]
#[ignore = "needs a running Rex server"]
fn real_server_unclaimed_session_attaches() {
    use rex_client::ControlClient;
    let label = "warden-unclaimed-test";
    let other = ControlClient::connect(&Endpoint::local(), &info()).expect("connect");
    let made = other
        .call(
            "session.create",
            json!({"label": label, "initial_windows": [{"layout": {"block": {
                "flavor": "com.superlogical.terminal.shell", "options": {"cwd": "/tmp"}}}}]}),
        )
        .expect("create the test session");
    let id = made["session_id"].as_str().expect("session id").to_owned();
    struct Cleanup<'a>(&'a ControlClient, String);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = self
                .0
                .call("session.destroy", json!({ "session_id": self.1 }));
        }
    }
    let _cleanup = Cleanup(&other, id.clone());
    let count = || -> usize {
        let list = other.call("session.list", json!({})).expect("list");
        list["sessions"]
            .as_array()
            .map(|a| a.iter().filter(|s| s["label"] == label).count())
            .unwrap_or(0)
    };
    assert_eq!(count(), 1);

    let dir = tempfile::tempdir().unwrap();
    let hub = RexHub::new(dir.path().join("rex-sessions.json"), info());
    hub.connect("local").expect("hub connects");
    let tabs = super::unclaimed::synthesize(
        "local",
        &hub.live_sessions("local"),
        &hub.claimed_session_ids(["t"]),
    );
    let tab = tabs
        .iter()
        .find(|t| super::unclaimed::session_of(&t.key) == Some(id.as_str()))
        .expect("the test session lists as unclaimed");
    assert_eq!(tab.title, label);
    assert_eq!(tab.group.as_deref(), Some("Rex · local"));
    hub.adopt(&tab.key, "local", &id);
    let t = hub
        .ensure_session(&tab.key, "local", &tab.dir, None, &tab.title)
        .expect("attach");
    assert_eq!(t.session_id, id);
    assert_eq!(count(), 1, "attaching made no session");
    assert!(hub.claimed_session_ids([tab.key.as_str()]).is_empty());

    hub.destroy(&tab.key).expect("☠ ends it");
    assert_eq!(count(), 0, "the test session is gone");
}

static AUTOSTARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_autostart(_: Duration) -> Result<(), RexError> {
    AUTOSTARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[test]
fn the_launch_connect_never_starts_rex() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let missing = Endpoint::Unix(dir.path().join("no-server.sock"));
    let hub = RexHub::for_test_autostart(
        dir.path().join("rex-sessions.json"),
        info(),
        missing,
        counting_autostart,
    );
    assert_eq!(hub.connect("local"), Err(RexError::Unreachable));
    assert_eq!(
        AUTOSTARTS.load(Ordering::SeqCst),
        0,
        "a Rex the user quit stays quit"
    );
    // Opening a Rex tab still starts it.
    let _ = hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main");
    assert_eq!(AUTOSTARTS.load(Ordering::SeqCst), 1);
}

static END_AUTOSTARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_end_autostart(_: Duration) -> Result<(), RexError> {
    END_AUTOSTARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[test]
fn ending_or_checking_a_session_never_starts_rex() {
    use std::sync::atomic::Ordering;
    let fake = scripted(json!([]));
    let dir = tempfile::tempdir().unwrap();
    let hub = RexHub::for_test_autostart(
        dir.path().join("rex-sessions.json"),
        info(),
        fake.endpoint(),
        counting_end_autostart,
    );
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    // The user quits Rex: the socket is gone.
    drop(fake);
    next_event(&rx, |e| matches!(e, HubEvent::Disconnected { .. }));

    assert!(!hub.block_exited("tab-a"), "unreachable can't tell");
    assert_eq!(hub.destroy("tab-a"), Err(RexError::Unreachable));
    assert_eq!(
        END_AUTOSTARTS.load(Ordering::SeqCst),
        0,
        "a Rex the user quit stays quit"
    );
}

#[test]
fn an_unopened_unclaimed_row_reads_alive_while_listed() {
    let fake = scripted(json!([{"session_id": "session:orphan", "label": "o"}]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.connect("local").expect("connect");
    assert!(
        hub.session_alive("rex:session:orphan"),
        "never opened, still a live session"
    );
    assert!(!hub.session_alive("rex:session:other"));
    let rx = hub.subscribe();
    fake.push_event("session_destroyed", json!({"session_id": "session:orphan"}));
    next_event(&rx, |e| matches!(e, HubEvent::SessionsChanged { .. }));
    assert!(!hub.session_alive("rex:session:orphan"));
}

// ── agent windows and block status ──

const PROGRAM_STATUS: &str = "com.superlogical.terminal.program_status";
const TITLE: &str = "com.superlogical.terminal.title";

/// A `session.view` of `session_id` with one window per `(window_id, label, block_id)`, each
/// holding a single terminal block, at `revision`.
fn windows_view(session_id: &str, revision: u64, windows: &[(&str, &str, &str)]) -> Value {
    let windows: Vec<Value> = windows
        .iter()
        .map(|(w, label, b)| {
            json!({"window_id": w, "label": label, "layers": [{
                "layer_id": format!("layer-of-{w}"), "kind": "tiled", "bounds": [0, 0, 1, 1],
                "layout": {"rect": [0, 0, 1, 1], "block_id": b},
                "blocks": [{"block_id": b, "creator_name": "com.superlogical.terminal",
                            "flavor": "com.superlogical.terminal.shell"}],
            }]})
        })
        .collect();
    json!({"revision": revision, "session_id": session_id, "windows": windows})
}

/// [`windowed`]'s session: its revision and its windows as (window, label, block).
type HeldWindows = std::sync::Mutex<(u64, Vec<(String, String, String)>)>;

/// A fake whose `session:new` holds the windows in the returned list: `session.attach` and
/// `session.view` read it, so a test changes the session by editing the list and pushing the
/// events Rex would send.
fn windowed(windows: &[(&str, &str, &str)]) -> (FakeServer, std::sync::Arc<HeldWindows>) {
    let fake = scripted(json!([]));
    let held = std::sync::Arc::new(std::sync::Mutex::new((
        1u64,
        windows
            .iter()
            .map(|(w, l, b)| (w.to_string(), l.to_string(), b.to_string()))
            .collect::<Vec<_>>(),
    )));
    let render = |h: &HeldWindows| {
        let h = h.lock().unwrap();
        let ws: Vec<(&str, &str, &str)> =
            h.1.iter()
                .map(|(w, l, b)| (w.as_str(), l.as_str(), b.as_str()))
                .collect();
        windows_view("session:new", h.0, &ws)
    };
    let h = held.clone();
    fake.on("session.attach", move |_, _| {
        Reply::ok(json!({"client_id": "client:fake-1", "view": render(&h)}))
    });
    let h = held.clone();
    fake.on("session.view", move |_, _| Reply::ok(render(&h)));
    (fake, held)
}

fn agent(window_id: &str, block_id: Option<&str>, label: &str) -> AgentWindow {
    AgentWindow {
        window_id: window_id.into(),
        block_id: block_id.map(str::to_owned),
        label: label.into(),
        layout: None,
    }
}

/// A window as `windows_view` shows it: its one block fills the window.
fn viewed(window_id: &str, block_id: &str, label: &str) -> AgentWindow {
    AgentWindow {
        layout: Layout::parse(&json!({"rect": [0, 0, 1, 1], "block_id": block_id})),
        ..agent(window_id, Some(block_id), label)
    }
}

/// Waits until `f` holds, or panics after [`WAIT`].
fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_view_on_a_new_connection_replaces_a_higher_revision() {
    let (fake, held) = windowed(&[("window:1", "main", "block:new")]);
    held.lock().unwrap().0 = 7;
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(
        hub.windows("local", "session:new"),
        [viewed("window:1", "block:new", "main")]
    );
    // A restarted Rex counts the restored session's revisions from zero again.
    *held.lock().unwrap() = (
        0,
        vec![("window:1".into(), "after".into(), "block:new".into())],
    );
    fake.drop_control();
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Reconnected { server } if server == "local"),
    );
    eventually("the new connection's view", || {
        hub.windows("local", "session:new") == [viewed("window:1", "block:new", "after")]
    });
}

#[test]
fn windows_follow_created_and_closed() {
    let (fake, held) = windowed(&[("window:1", "main", "block:new")]);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(
        hub.windows("local", "session:new"),
        [viewed("window:1", "block:new", "main")]
    );
    // Subscribed after the attach, so its own view isn't what the next event matches.
    let rx = hub.subscribe();

    // Another client opens a window: Rex sends window_created, then session_view_changed.
    {
        let mut h = held.lock().unwrap();
        h.0 = 2;
        h.1.push(("window:2".into(), "review".into(), "block:2".into()));
    }
    fake.push_session_event(
        "session:new",
        "window_created",
        json!({"window_id": "window:2", "label": "review"}),
    );
    next_event(&rx, |e| {
        matches!(e, HubEvent::WindowsChanged { server, session_id }
            if server == "local" && session_id == "session:new")
    });
    assert_eq!(
        hub.windows("local", "session:new"),
        [
            viewed("window:1", "block:new", "main"),
            agent("window:2", None, "review"),
        ],
        "listed from the event alone, its block unknown until the view"
    );
    fake.push_session_event(
        "session:new",
        "session_view_changed",
        json!({"revision": 2}),
    );
    eventually("the new window's block", || {
        hub.windows("local", "session:new")
            == [
                viewed("window:1", "block:new", "main"),
                viewed("window:2", "block:2", "review"),
            ]
    });

    // A relabel, then the first window closes.
    fake.push_session_event(
        "session:new",
        "window_label_changed",
        json!({"window_id": "window:2", "label": "tests"}),
    );
    eventually("the relabel", || {
        hub.windows("local", "session:new")[1].label == "tests"
    });
    {
        let mut h = held.lock().unwrap();
        h.0 = 4;
        h.1.remove(0);
        h.1[0].1 = "tests".into();
    }
    fake.push_session_event(
        "session:new",
        "window_closed",
        json!({"window_id": "window:1"}),
    );
    fake.push_session_event(
        "session:new",
        "session_view_changed",
        json!({"revision": 4}),
    );
    eventually("the closed window to go", || {
        hub.windows("local", "session:new") == [viewed("window:2", "block:2", "tests")]
    });

    // A session no pane shows is never tracked.
    assert!(hub.windows("local", "session:other").is_empty());
}

#[test]
fn status_from_program_status_changed() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    // A child record is ignored.
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        json!({"id": "build/test", "record": {"id": "build/test", "state": "error",
               "updated_at": "2026-10-28T00:00:00Z"}, "reason": "report"}),
    );
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        json!({"id": "", "record": {"state": "blocked", "kind": "permission",
               "msg": "Allow edit?", "updated_at": "2026-10-28T00:00:01Z"}, "reason": "report"}),
    );
    next_event(
        &rx,
        |e| matches!(e, HubEvent::StatusChanged { block_id } if block_id == "block:new"),
    );
    assert_eq!(
        hub.block_status("block:new"),
        Some(BlockStatus {
            state: AgentState::Blocked,
            kind: Some(crate::rex::windows::BlockedKind::Permission),
            msg: Some("Allow edit?".into()),
            title: None,
            asked: None,
            answered: None,
            said: None,
            topic: None,
            story: None,
            needs: None,
            background: None,
            cache: None,
            prompt: None,
            at: Some("2026-10-28T00:00:01Z".into()),
        })
    );

    for (state, want) in [
        ("working", AgentState::Working),
        ("done", AgentState::Done),
        ("error", AgentState::Error),
        ("idle", AgentState::Idle),
        ("pondering", AgentState::Idle),
    ] {
        fake.push_block_event(
            "session:new",
            "block:new",
            "program_status_changed",
            json!({"id": "", "record": {"state": state, "updated_at": "2026-10-28T00:00:02Z"},
                   "reason": "report"}),
        );
        eventually(state, || {
            hub.block_status("block:new").map(|s| (s.state, s.msg)) == Some((want, None))
        });
    }

    // `kind` means something only with `blocked`, and an unknown one is none.
    for (state, kind, want) in [
        ("working", "permission", (AgentState::Working, None)),
        (
            "blocked",
            "question",
            (
                AgentState::Blocked,
                Some(crate::rex::windows::BlockedKind::Question),
            ),
        ),
        ("blocked", "mystery", (AgentState::Blocked, None)),
    ] {
        fake.push_block_event(
            "session:new",
            "block:new",
            "program_status_changed",
            json!({"id": "", "record": {"state": state, "kind": kind,
                   "updated_at": "2026-10-28T00:00:02Z"}, "reason": "report"}),
        );
        eventually(kind, || {
            hub.block_status("block:new").map(|s| (s.state, s.kind)) == Some(want)
        });
    }

    // Removing only a child keeps the root's status; a new prompt removes the root too.
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        json!({"id": "", "record": {"state": "working", "updated_at": "2026-10-28T00:00:03Z"},
               "reason": "report"}),
    );
    eventually("working", || {
        hub.block_status("block:new").map(|s| s.state) == Some(AgentState::Working)
    });
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_removed",
        json!({"ids": ["build/test"], "reason": "clear"}),
    );
    fake.push_block_event(
        "session:new",
        "block:new",
        "title_changed",
        json!({"title": "after the child", "owner": {"pid": 1, "name": "sh"}}),
    );
    eventually("the title after the child's removal", || {
        hub.block_status("block:new").and_then(|s| s.title) == Some("after the child".into())
    });
    assert_eq!(
        hub.block_status("block:new").map(|s| s.state),
        Some(AgentState::Working)
    );
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_removed",
        json!({"ids": ["", "build/test"], "reason": "prompt"}),
    );
    eventually("the removal", || {
        hub.block_status("block:new").map(|s| s.state) == Some(AgentState::Idle)
            && hub.block_status("block:new").and_then(|s| s.msg).is_none()
    });
}

#[test]
fn status_pulled_on_attach() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    fake.on(PROGRAM_STATUS, |p, _| {
        assert_eq!(p["block_id"], "block:new");
        Reply::ok(json!({"records": [
            {"state": "done", "msg": "Tests pass", "updated_at": "2026-10-28T00:00:00Z"},
            {"id": "sub", "state": "blocked", "updated_at": "2026-10-28T00:00:00Z"},
        ]}))
    });
    fake.reply(TITLE, json!({"title": "fix the parser"}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    eventually("the pulled status", || {
        hub.block_status("block:new")
            == Some(BlockStatus {
                state: AgentState::Done,
                kind: None,
                msg: Some("Tests pass".into()),
                title: Some("fix the parser".into()),
                asked: None,
                answered: None,
                said: None,
                topic: None,
                story: None,
                needs: None,
                background: None,
                cache: None,
                prompt: None,
                at: Some("2026-10-28T00:00:00Z".into()),
            })
    });
    assert_eq!(
        fake.requests_for(PROGRAM_STATUS)[0].payload["session_id"],
        "session:new"
    );
}

#[test]
fn summary_from_the_hook_child_records() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    let summary = || {
        hub.block_status("block:new")
            .map(|s| (s.asked, s.said))
            .unwrap_or_default()
    };
    let answered = || hub.block_status("block:new").and_then(|s| s.answered);
    let child = |id: &str, msg: &str| {
        json!({"id": id, "record": {"id": id, "state": "idle", "msg": msg,
               "updated_at": "2026-11-07T00:00:00Z"}, "reason": "report"})
    };

    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        child("warden/asked", "fix the parser"),
    );
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        child("warden/said", "Fixed: the parser keeps quotes."),
    );
    eventually("both rows", || {
        summary()
            == (
                Some("fix the parser".into()),
                Some("Fixed: the parser keeps quotes.".into()),
            )
    });
    // The rows sit beside the root record without becoming its status.
    assert_eq!(
        hub.block_status("block:new").map(|s| (s.state, s.msg)),
        Some((AgentState::Idle, None))
    );

    // A short reply sits beside the ask, and clearing it alone leaves the ask.
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        child("warden/answered", "b"),
    );
    eventually("the answer", || answered() == Some("b".into()));
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_removed",
        json!({"ids": ["warden/answered"], "reason": "clear"}),
    );
    eventually("the answer cleared", || answered().is_none());
    assert_eq!(summary().0, Some("fix the parser".into()));

    // Clearing `warden` names each child it removed.
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        child("warden/answered", "b"),
    );
    eventually("the answer back", || answered() == Some("b".into()));
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_removed",
        json!({"ids": ["warden/asked", "warden/answered", "warden/said"], "reason": "clear"}),
    );
    eventually("the clear", || {
        summary() == (None, None) && answered().is_none()
    });

    // A removal without `ids` takes every record.
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        child("warden/asked", "again"),
    );
    eventually("the row back", || summary().0 == Some("again".into()));
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_removed",
        json!({"reason": "reset"}),
    );
    eventually("the reset", || summary() == (None, None));
}

#[test]
fn summary_pulled_on_attach() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    fake.on(PROGRAM_STATUS, |_, _| {
        Reply::ok(json!({"records": [
            {"state": "working", "msg": "Reading src/lib.rs", "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/asked", "state": "idle", "msg": "fix the parser",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/answered", "state": "idle", "msg": "b",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/said", "state": "idle", "msg": "Looking now.",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/topic", "state": "idle", "msg": "Parser quoting",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/story", "state": "idle", "msg": "Parser quoting ✓ · Lexer errors …",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/needs", "state": "idle", "msg": "Pick a or b",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/background", "state": "idle", "msg": "2 shells",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/cache", "state": "idle", "msg": "1794445729",
             "updated_at": "2026-11-07T00:00:00Z"},
        ]}))
    });
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    eventually("the pulled rows", || {
        hub.block_status("block:new")
            == Some(BlockStatus {
                // Working with a background count: the turn ended with work still running.
                state: AgentState::Done,
                kind: None,
                msg: Some("Reading src/lib.rs".into()),
                title: None,
                asked: Some("fix the parser".into()),
                answered: Some("b".into()),
                said: Some("Looking now.".into()),
                topic: Some("Parser quoting".into()),
                story: Some("Parser quoting ✓ · Lexer errors …".into()),
                needs: Some("Pick a or b".into()),
                background: Some("2 shells".into()),
                cache: Some("1794445729".into()),
                prompt: None,
                at: Some("2026-11-07T00:00:00Z".into()),
            })
    });
}

#[test]
fn background_turn_without_needs_reads_idle() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    fake.on(PROGRAM_STATUS, |_, _| {
        Reply::ok(json!({"records": [
            {"state": "working", "msg": "Running subagents", "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/said", "state": "idle", "msg": "Wave 1 dispatched.",
             "updated_at": "2026-11-07T00:00:00Z"},
            {"id": "warden/background", "state": "idle", "msg": "2 agents",
             "updated_at": "2026-11-07T00:00:00Z"},
        ]}))
    });
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    eventually("the pulled rows", || {
        hub.block_status("block:new")
            .is_some_and(|s| s.background.is_some())
    });
    // A status message ending a turn while its subagents run: the turn is over, and it asks
    // nothing of you.
    assert_eq!(
        hub.block_status("block:new").map(|s| s.state),
        Some(AgentState::Idle)
    );
}

#[test]
fn title_change_updates_status_title() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    fake.push_block_event(
        "session:new",
        "block:new",
        "title_changed",
        json!({"title": "refactor auth", "owner": {"pid": 42, "name": "claude"}}),
    );
    next_event(
        &rx,
        |e| matches!(e, HubEvent::StatusChanged { block_id } if block_id == "block:new"),
    );
    assert_eq!(
        hub.block_status("block:new"),
        Some(BlockStatus {
            state: AgentState::Idle,
            kind: None,
            msg: None,
            title: Some("refactor auth".into()),
            asked: None,
            answered: None,
            said: None,
            topic: None,
            story: None,
            needs: None,
            background: None,
            cache: None,
            prompt: None,
            at: None,
        })
    );
    fake.push_block_event(
        "session:new",
        "block:new",
        "program_status_changed",
        json!({"record": {"state": "working", "updated_at": "2026-10-28T00:00:00Z"}}),
    );
    eventually("the title kept beside the state", || {
        hub.block_status("block:new")
            == Some(BlockStatus {
                state: AgentState::Working,
                kind: None,
                msg: None,
                title: Some("refactor auth".into()),
                asked: None,
                answered: None,
                said: None,
                topic: None,
                story: None,
                needs: None,
                background: None,
                cache: None,
                prompt: None,
                at: Some("2026-10-28T00:00:00Z".into()),
            })
    });
}

#[test]
fn new_window_types_startup() {
    let (fake, _) = windowed(&[("window:1", "main", "block:new")]);
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["block:9"], "revision": 2}),
    );
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    let w = hub
        .new_window(
            "local",
            "session:new",
            Path::new("/work/proj"),
            Some("agent --go"),
            "second",
        )
        .expect("new_window");
    assert_eq!(w, agent("window:9", Some("block:9"), "second"));
    let calls = fake.requests_for("session.new_window");
    assert_eq!(calls.len(), 1);
    let p = &calls[0].payload;
    assert_eq!(p["session_id"], "session:new");
    assert_eq!(p["window_label"], "second");
    let block = &p["layout"]["block"];
    assert_eq!(block["flavor"], "com.superlogical.terminal.shell");
    assert_eq!(block["options"]["cwd"], "/work/proj");
    assert_eq!(block["options"]["initial_input"], "agent --go\n");
    assert_eq!(
        hub.windows("local", "session:new"),
        [
            viewed("window:1", "block:new", "main"),
            agent("window:9", Some("block:9"), "second"),
        ]
    );

    // Without a startup command nothing is typed.
    hub.new_window("local", "session:new", Path::new("/w"), None, "third")
        .expect("new_window");
    let options = &fake.requests_for("session.new_window")[1].payload["layout"]["block"]["options"];
    assert!(options.get("initial_input").is_none(), "{options}");
}

#[test]
fn close_window_removes_it() {
    let (fake, _) = windowed(&[
        ("window:1", "main", "block:new"),
        ("window:2", "second", "block:2"),
    ]);
    fake.reply("session.close_window", json!({"revision": 3}));
    fake.reply("session.set_window_label", json!({"revision": 4}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");

    hub.close_window("local", "session:new", "window:2")
        .expect("close_window");
    let close = &fake.requests_for("session.close_window")[0].payload;
    assert_eq!(close["session_id"], "session:new");
    assert_eq!(close["window_id"], "window:2");
    assert_eq!(
        hub.windows("local", "session:new"),
        [viewed("window:1", "block:new", "main")]
    );

    // A window already gone closes cleanly.
    fake.fail("session.close_window", "not_found", "no such window", 404);
    hub.close_window("local", "session:new", "window:2")
        .expect("closing a closed window");

    let deadline = Instant::now() + Duration::from_secs(5);
    hub.set_window_label_until("local", "session:new", "window:1", "renamed", deadline)
        .expect("set_window_label");
    let set = &fake.requests_for("session.set_window_label")[0].payload;
    assert_eq!(set["window_id"], "window:1");
    assert_eq!(set["label"], "renamed");
    assert_eq!(hub.windows("local", "session:new")[0].label, "renamed");
}

#[test]
fn a_window_on_rex_label_takes_its_programs_title_once() {
    const W: &str = "window:01a1b04c-d382-7f26-a1fa-2118273b5815";
    let (fake, _) = windowed(&[
        (W, "Window 273b5815", "block:new"),
        ("window:2", "main", "block:2"),
    ]);
    fake.reply("session.set_window_label", json!({"revision": 4}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    // The agent is pid 1; its shell, pid 7.
    let titled = |block: &str, title: &str, pid: u64| {
        fake.push_block_event(
            "session:new",
            block,
            "title_changed",
            json!({"title": title, "owner": {"pid": pid, "name": "x"}}),
        );
    };
    let title = |block: &str, title: &str| titled(block, title, 1);
    let status = |block: &str| {
        fake.push_block_event(
            "session:new",
            block,
            "program_status_changed",
            json!({"id": "", "record": {"state": "working", "app": "claude-code",
                   "updated_at": "2026-11-06T00:00:00Z", "owner": {"pid": 1, "name": "x"}},
                   "reason": "report"}),
        );
    };

    // The shell's title names nothing, even once the agent reports; nor does the agent's own
    // name.
    titled("block:new", "~/w", 7);
    status("block:new");
    title("block:new", "✳ Claude Code");
    eventually("the program's name as title", || {
        hub.block_status("block:new").and_then(|s| s.title) == Some("✳ Claude Code".into())
    });
    // A window someone named keeps its name.
    title("block:2", "fix the parser");
    status("block:2");
    title("block:new", "✳ refactor auth");
    eventually("the window named for its conversation", || {
        hub.windows("local", "session:new")[0].label == "refactor auth"
    });
    let set = fake.requests_for("session.set_window_label");
    assert_eq!(set.len(), 1, "only the Rex-labelled window, once");
    assert_eq!(set[0].payload["window_id"], W);
    assert_eq!(set[0].payload["label"], "refactor auth");

    // A later title leaves the name it was given.
    title("block:new", "something else");
    eventually("the later title", || {
        hub.block_status("block:new").and_then(|s| s.title) == Some("something else".into())
    });
    assert_eq!(fake.requests_for("session.set_window_label").len(), 1);
}

#[test]
fn a_window_named_for_its_program_takes_its_conversation() {
    let (fake, _) = windowed(&[("window:1", "✳ Claude Code", "block:1")]);
    fake.reply("session.set_window_label", json!({"revision": 4}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    fake.push_block_event(
        "session:new",
        "block:1",
        "program_status_changed",
        json!({"id": "", "record": {"state": "working", "app": "claude-code",
               "updated_at": "2026-11-06T00:00:00Z", "owner": {"pid": 1, "name": "x"}},
               "reason": "report"}),
    );
    fake.push_block_event(
        "session:new",
        "block:1",
        "title_changed",
        json!({"title": "✶ Cheap laser printer", "owner": {"pid": 1, "name": "x"}}),
    );
    eventually("the window named for its conversation", || {
        hub.windows("local", "session:new")[0].label == "Cheap laser printer"
    });
}

/// The server instance a restartable fake reports from `server.status`: change it, then drop the
/// control connection, to stand in for Rex restarting with its sessions restored.
type Instance = std::sync::Arc<std::sync::Mutex<String>>;

/// [`scripted`] whose `server.status` reports the instance in the returned handle.
fn restartable(sessions: Value, instance: &str) -> (FakeServer, Instance) {
    let fake = scripted(sessions.clone());
    fake.reply("session.list", json!({ "sessions": sessions }));
    let inst: Instance = std::sync::Arc::new(std::sync::Mutex::new(instance.to_owned()));
    let held = inst.clone();
    fake.on("server.status", move |_, _| {
        Reply::ok(json!({"instance_id": held.lock().unwrap().clone()}))
    });
    (fake, inst)
}

/// Rex restarting as `next`: the instance changes and the connection drops; returns once the hub
/// has reconnected.
fn restart(fake: &FakeServer, inst: &Instance, rx: &Receiver<HubEvent>, next: &str) {
    *inst.lock().unwrap() = next.to_owned();
    fake.drop_control();
    next_event(
        rx,
        |e| matches!(e, HubEvent::Reconnected { server } if server == "local"),
    );
}

#[test]
fn a_record_from_another_instance_is_not_alive() {
    let (fake, inst) = restartable(json!([{"session_id": "session:new", "label": "w"}]), "a");
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert!(hub.session_alive("tab-a"));
    restart(&fake, &inst, &rx, "b");
    assert!(!hub.session_alive("tab-a"), "restored by a later instance");
}

#[test]
fn a_record_from_this_instance_is_alive() {
    let (fake, inst) = restartable(json!([{"session_id": "session:new", "label": "w"}]), "a");
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    restart(&fake, &inst, &rx, "a");
    assert!(hub.session_alive("tab-a"));
}

#[test]
fn an_unstamped_record_is_stamped_not_restored() {
    let (fake, _inst) = restartable(json!([{"session_id": "session:old", "label": "w"}]), "a");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "tab-a", "local", "session:old");
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.connect("local").expect("connect");
    assert!(hub.session_alive("tab-a"));
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    assert_eq!(
        RexStore::load(path)
            .get("tab-a")
            .and_then(|r| r.instance.clone()),
        Some("a".to_owned())
    );
}

#[test]
fn no_instance_id_means_nothing_is_restored() {
    let fake = scripted(json!([{"session_id": "session:new", "label": "w"}]));
    fake.reply(
        "session.list",
        json!({"sessions": [{"session_id": "session:new", "label": "w"}]}),
    );
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    fake.drop_control();
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Reconnected { server } if server == "local"),
    );
    assert!(hub.session_alive("tab-a"));
}

/// The text typed into terminals, in order (`terminal.write`'s `data`).
fn typed(fake: &FakeServer) -> Vec<String> {
    fake.requests_for("com.superlogical.terminal.write")
        .iter()
        .map(|r| {
            r.payload["args"]["data"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// A hub with `tab-a` opened under instance `"a"` (making `session:new`), then Rex restarted as
/// `"b"` with that session restored.
fn opened_then_restarted() -> (FakeServer, RexHub, tempfile::TempDir) {
    let (fake, inst) = restartable(json!([{"session_id": "session:new", "label": "w"}]), "a");
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.ensure_session(
        "tab-a",
        "local",
        Path::new("/w"),
        Some("echo hi"),
        "w · main",
    )
    .expect("first open");
    restart(&fake, &inst, &rx, "b");
    (fake, hub, dir)
}

#[test]
fn a_restored_pane_reopens_its_session_typing_startup() {
    let (fake, hub, _dir) = opened_then_restarted();
    let t = hub
        .ensure_session(
            "tab-a",
            "local",
            Path::new("/w"),
            Some("echo hi"),
            "w · main",
        )
        .expect("reopen");
    assert_eq!(t.session_id, "session:new", "the restored session is kept");
    assert_eq!(
        fake.requests_for("session.create").len(),
        1,
        "no second session"
    );
    assert_eq!(typed(&fake), ["echo hi\n"]);
    let write = &fake.requests_for("com.superlogical.terminal.write")[0].payload;
    assert_eq!(write["block_id"], t.block_id.as_str());
    assert!(hub.session_alive("tab-a"));
}

#[test]
fn a_restored_pane_without_startup_types_nothing() {
    let (fake, hub, _dir) = opened_then_restarted();
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("reopen");
    assert!(typed(&fake).is_empty());
    assert!(hub.session_alive("tab-a"));
}

#[test]
fn a_second_open_of_a_restored_pane_types_once() {
    let (fake, hub, _dir) = opened_then_restarted();
    for _ in 0..2 {
        hub.ensure_session(
            "tab-a",
            "local",
            Path::new("/w"),
            Some("echo hi"),
            "w · main",
        )
        .expect("reopen");
    }
    assert_eq!(typed(&fake), ["echo hi\n"]);
}

#[test]
fn a_reconnect_to_a_new_instance_reports_a_restart() {
    let (fake, inst) = restartable(json!([]), "a");
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.connect("local").expect("connect");
    *inst.lock().unwrap() = "b".to_owned();
    fake.drop_control();
    next_event(
        &rx,
        |e| matches!(e, HubEvent::Restarted { server } if server == "local"),
    );
}

#[test]
fn a_reconnect_to_the_same_instance_reports_no_restart() {
    let (fake, inst) = restartable(json!([]), "a");
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.connect("local").expect("connect");
    restart(&fake, &inst, &rx, "a");
    while let Ok(ev) = rx.try_recv() {
        assert!(!matches!(ev, HubEvent::Restarted { .. }), "{ev:?}");
    }
}

/// `windows_view` with a caller-supplied `layers[0].layout` for one window.
fn windows_view_with_layout(
    session_id: &str,
    revision: u64,
    layout: Value,
    blocks: &[&str],
) -> Value {
    let blocks: Vec<Value> = blocks
        .iter()
        .map(|b| {
            json!({"block_id": b, "creator_name": "com.superlogical.terminal",
                   "flavor": "com.superlogical.terminal.shell"})
        })
        .collect();
    json!({"revision": revision, "session_id": session_id, "windows": [{
    "window_id": "window:1", "label": "main", "layers": [{
        "layer_id": "layer-of-window:1", "kind": "tiled", "bounds": [0, 0, 1, 1],
        "layout": layout, "blocks": blocks,
    }]}]})
}

#[test]
fn windows_carry_their_layout() {
    let fake = scripted(json!([]));
    let view = windows_view_with_layout(
        "session:new",
        1,
        json!({"rect": [0, 0, 1, 1], "split": {
            "split_id": "s1", "direction": "vertical", "ratio": 0.5,
            "before": {"rect": [0, 0, 1, 0.5], "block_id": "b1"},
            "after": {"rect": [0, 0.5, 1, 0.5], "block_id": "b2"},
        }}),
        &["b1", "b2"],
    );
    let v = view.clone();
    fake.on("session.attach", move |_, _| {
        Reply::ok(json!({"client_id": "client:fake-1", "view": v}))
    });
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.ensure_session("tab-a", "local", Path::new("/w"), None, "w · main")
        .expect("ensure_session");
    let windows = hub.windows("local", "session:new");
    assert_eq!(windows[0].block_id.as_deref(), Some("b1"));
    assert_eq!(windows[0].layout.as_ref().unwrap().blocks(), ["b1", "b2"]);
}

// ── the scratch column ──

/// A column's three-pane stack as Rex lays it out: `b1` over `b2` over `b3`.
fn three_stack() -> Value {
    json!({"rect": [0, 0, 1, 1], "split": {
        "split_id": "s1", "direction": "vertical", "ratio": 0.2,
        "before": {"rect": [0, 0, 1, 0.2], "block_id": "b1"},
        "after": {"rect": [0, 0.2, 1, 0.8], "split": {
            "split_id": "s2", "direction": "vertical", "ratio": 0.375,
            "before": {"rect": [0, 0.2, 1, 0.3], "block_id": "b2"},
            "after": {"rect": [0, 0.5, 1, 0.5], "block_id": "b3"},
        }},
    }})
}

/// The view a column fake serves, held so a test can change the session.
type HeldView = std::sync::Arc<std::sync::Mutex<Value>>;

/// [`restartable`] (instance `"a"`, listing `session:new`) whose `session.attach` and
/// `session.view` serve the returned view, first `view`.
fn column_fake(view: Value) -> (FakeServer, Instance, HeldView) {
    let (fake, inst) = restartable(json!([{"session_id": "session:new", "label": "w"}]), "a");
    let held: HeldView = std::sync::Arc::new(std::sync::Mutex::new(view));
    let h = held.clone();
    fake.on("session.attach", move |_, _| {
        Reply::ok(json!({"client_id": "client:fake-1", "view": h.lock().unwrap().clone()}))
    });
    let h = held.clone();
    fake.on("session.view", move |_, _| {
        Reply::ok(h.lock().unwrap().clone())
    });
    (fake, inst, held)
}

/// One window holding `layout` over terminal `blocks`, the session's active window.
fn column_view(revision: u64, layout: Value, blocks: &[&str]) -> Value {
    let mut v = windows_view_with_layout("session:new", revision, layout, blocks);
    v["active_window_id"] = json!("window:1");
    v
}

fn stack_pane(size: f64, startup: Option<&str>) -> warden_config::StackPane {
    warden_config::StackPane {
        size,
        startup: startup.map(str::to_owned),
    }
}

/// Tab `t`'s column open, with `stack`.
fn column_req(stack: Vec<warden_config::StackPane>) -> crate::registry::RexOpen {
    crate::registry::RexOpen {
        pane_key: crate::registry::secondary_id("t"),
        server: "local".into(),
        dir: PathBuf::from("/work/t"),
        startup: None,
        label: "t · split".into(),
        token: 0,
        agents: false,
        resume: None,
        stack,
    }
}

fn abc_stack() -> Vec<warden_config::StackPane> {
    vec![
        stack_pane(0.2, Some("a")),
        stack_pane(0.3, None),
        stack_pane(0.5, Some("c")),
    ]
}

fn block_bound(hub: &RexHub, block: &str) -> bool {
    let key = super::column::block_key("t::2", block);
    hub.inner.lock().blocks.get(&key).map(String::as_str) == Some(block)
}

#[test]
fn column_creates_session_with_stack() {
    let (fake, _inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    let req = column_req(abc_stack());

    let opened = hub.open_column(&req).expect("open_column");
    let creates = fake.requests_for("session.create");
    assert_eq!(creates.len(), 1);
    let p = &creates[0].payload;
    assert_eq!(p["label"], "t · split");
    assert_eq!(
        p["initial_windows"][0]["layout"],
        super::layout::stack_layout(&req.stack, &req.dir)
    );
    assert_eq!(opened.session_id, "session:new");
    assert_eq!(opened.windows.len(), 1);
    assert_eq!(opened.windows[0].window_id, "window:1");
    assert_eq!(opened.windows[0].layout.tiles().len(), 3);
    assert_eq!(opened.active.as_deref(), Some("window:1"));
    assert_eq!(
        RexStore::load(path)
            .get("t::2")
            .map(|r| r.session_id.clone()),
        Some("session:new".into()),
        "the column's pane key keeps its mapping"
    );
    for b in ["b1", "b2", "b3"] {
        assert!(block_bound(&hub, b), "{b} bound for size claims");
    }
    assert!(
        typed(&fake).is_empty(),
        "a new session types through its layout"
    );
}

#[test]
fn column_reattaches_without_creating() {
    let (fake, _inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "t::2", "local", "session:new");
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    let opened = hub
        .open_column(&column_req(abc_stack()))
        .expect("open_column");
    assert!(fake.requests_for("session.create").is_empty());
    assert_eq!(opened.session_id, "session:new");
    assert_eq!(opened.windows[0].layout.blocks(), ["b1", "b2", "b3"]);
    assert_eq!(hub.column("local", "session:new"), Some(opened));
    assert!(typed(&fake).is_empty(), "reattaching types nothing");
}

#[test]
fn column_reattaching_an_empty_session_fills_it() {
    let (fake, _inst, _) = column_fake(windows_view("session:new", 1, &[]));
    fake.reply("session.list_blocks", blocks(&[]));
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["b9"], "revision": 2}),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    seed(&path, "t::2", "local", "session:new");
    let (hub, _) = hub_on(fake.endpoint(), &dir);

    hub.open_column(&column_req(abc_stack()))
        .expect("open_column");
    assert!(fake.requests_for("session.create").is_empty());
    let made = fake.requests_for("session.new_window");
    assert_eq!(made.len(), 1);
    assert_eq!(
        made[0].payload["layout"],
        super::layout::stack_layout(&abc_stack(), Path::new("/work/t")),
        "an empty column is refilled in its stack's shape"
    );
    assert!(block_bound(&hub, "b9"));
}

#[test]
fn column_restored_retypes_stack_cmds() {
    let (fake, inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.open_column(&column_req(abc_stack()))
        .expect("first open");
    restart(&fake, &inst, &rx, "b");

    hub.open_column(&column_req(abc_stack())).expect("reopen");
    assert_eq!(
        fake.requests_for("session.create").len(),
        1,
        "no second session"
    );
    let writes: Vec<(String, String)> = fake
        .requests_for("com.superlogical.terminal.write")
        .iter()
        .map(|r| {
            (
                r.payload["block_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                r.payload["args"]["data"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        writes,
        [("b1".into(), "a\n".into()), ("b3".into(), "c\n".into())]
    );
    hub.open_column(&column_req(abc_stack()))
        .expect("third open");
    assert_eq!(typed(&fake).len(), 2, "typed once per restore");
}

#[test]
fn column_restored_with_another_shape_types_nothing() {
    let (fake, inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let rx = hub.subscribe();
    hub.open_column(&column_req(abc_stack()))
        .expect("first open");
    restart(&fake, &inst, &rx, "b");

    // The stack was edited to two panes; Rex still holds three blocks.
    let two = vec![stack_pane(0.5, Some("a")), stack_pane(0.5, Some("c"))];
    hub.open_column(&column_req(two)).expect("reopen");
    assert!(typed(&fake).is_empty());
}

/// A column opened on a one-block view, for the drive tests.
fn opened_column() -> (FakeServer, RexHub, HeldView, tempfile::TempDir) {
    let (fake, _inst, held) = column_fake(column_view(
        1,
        json!({"rect": [0, 0, 1, 1], "block_id": "b1"}),
        &["b1"],
    ));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    hub.open_column(&column_req(Vec::new()))
        .expect("open_column");
    (fake, hub, held, dir)
}

#[test]
fn column_new_tab_makes_one_shell_window() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["b9"], "revision": 2}),
    );
    let w = hub
        .column_new_tab("t::2", Path::new("/work/t"))
        .expect("column_new_tab");
    assert_eq!(w, "window:9");
    let calls = fake.requests_for("session.new_window");
    assert_eq!(calls.len(), 1);
    let p = &calls[0].payload;
    assert_eq!(p["session_id"], "session:new");
    assert_eq!(
        p["layout"],
        super::layout::stack_layout(&[], Path::new("/work/t"))
    );
    assert!(p.get("window_label").is_none(), "Rex names it: {p}");
    assert!(block_bound(&hub, "b9"));
}

#[test]
fn column_split_stacks_vertically_on_the_chosen_side() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply(
        "session.new_split",
        json!({"anchor_id": "b1", "block_ids": ["b2"], "split_ids": ["s1"], "revision": 2}),
    );
    let b = hub
        .column_split("t::2", "b1", StackSide::Below, Path::new("/work/t"))
        .expect("column_split");
    assert_eq!(b, "b2");
    fake.reply(
        "session.new_split",
        json!({"anchor_id": "b2", "block_ids": ["b3"], "split_ids": ["s2"], "revision": 3}),
    );
    hub.column_split("t::2", "b2", StackSide::Above, Path::new("/work/t"))
        .expect("column_split above");
    let reqs = fake.requests_for("session.new_split");
    assert_eq!(reqs[1].payload["side"], "before");
    let p = &reqs[0].payload;
    assert_eq!(p["session_id"], "session:new");
    assert_eq!(p["anchor_id"], "b1");
    assert_eq!(p["direction"], "vertical");
    assert_eq!(p["side"], "after");
    assert_eq!(p["ratio"], 0.5);
    assert_eq!(p["focus"], true);
    assert_eq!(
        p["layout"],
        super::layout::stack_layout(&[], Path::new("/work/t"))
    );
    assert!(block_bound(&hub, "b2"));
}

#[test]
fn column_split_waits_out_a_slow_server() {
    let (fake, hub, _, _dir) = opened_column();
    fake.on("session.new_split", |_, _| {
        Reply::ok(
            json!({"anchor_id": "b1", "block_ids": ["b2"], "split_ids": ["s1"], "revision": 2}),
        )
        .after(super::OPEN_BUDGET + Duration::from_secs(1))
    });
    let b = hub
        .column_split("t::2", "b1", StackSide::Below, Path::new("/work/t"))
        .expect("a split Rex answers late is made, not reported unreachable");
    assert_eq!(b, "b2");
    assert!(block_bound(&hub, "b2"));
}

#[test]
fn column_resize_names_first_leaves() {
    let (fake, _inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    fake.reply("session.resize_pane", json!({"revision": 2}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let opened = hub
        .open_column(&column_req(abc_stack()))
        .expect("open_column");
    let d = &opened.windows[0].layout.dividers()[0];

    hub.column_resize("t::2", d, 0.4).expect("column_resize");
    let p = &fake.requests_for("session.resize_pane")[0].payload;
    assert_eq!(
        *p,
        json!({"session_id": "session:new", "direction": "vertical",
               "before_block_id": "b1", "after_block_id": "b2", "ratio": 0.4})
    );
}

#[test]
fn resize_sends_every_split_in_order() {
    let (fake, _inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    fake.reply("session.resize_pane", json!({"revision": 2}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let opened = hub
        .open_column(&column_req(abc_stack()))
        .expect("open_column");
    let dividers = opened.windows[0].layout.dividers();
    let op = crate::ScratchOp::Resize {
        splits: vec![("s2".into(), 0.6), ("s1".into(), 0.3)],
        sizes: None,
    };
    let picked = vec![dividers[1].clone(), dividers[0].clone()];

    let turn = crate::registry::ResizeQueue::default().next();
    crate::scratch_work(
        &hub,
        "t::2",
        Path::new("/work/t"),
        &op,
        &picked,
        Some(&turn),
    )
    .expect("resize");
    let sent: Vec<Value> = fake
        .requests_for("session.resize_pane")
        .into_iter()
        .map(|r| r.payload)
        .collect();
    assert_eq!(
        sent,
        vec![
            json!({"session_id": "session:new", "direction": "vertical",
                   "before_block_id": "b2", "after_block_id": "b3", "ratio": 0.6}),
            json!({"session_id": "session:new", "direction": "vertical",
                   "before_block_id": "b1", "after_block_id": "b2", "ratio": 0.3}),
        ]
    );
}

#[test]
fn superseded_resize_sends_nothing() {
    let (fake, _inst, _) = column_fake(column_view(1, three_stack(), &["b1", "b2", "b3"]));
    fake.reply("session.resize_pane", json!({"revision": 2}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub_on(fake.endpoint(), &dir);
    let opened = hub
        .open_column(&column_req(abc_stack()))
        .expect("open_column");
    let dividers = opened.windows[0].layout.dividers();
    let op = crate::ScratchOp::Resize {
        splits: vec![("s1".into(), 0.3)],
        sizes: None,
    };
    let queue = crate::registry::ResizeQueue::default();
    let first = queue.next();
    let latest = queue.next();

    crate::scratch_work(
        &hub,
        "t::2",
        Path::new("/work/t"),
        &op,
        &dividers[..1],
        Some(&first),
    )
    .expect("a superseded resize is no error");
    assert!(fake.requests_for("session.resize_pane").is_empty());
    assert!(!first.is_latest() && latest.is_latest());

    crate::scratch_work(
        &hub,
        "t::2",
        Path::new("/work/t"),
        &op,
        &dividers[..1],
        Some(&latest),
    )
    .expect("resize");
    assert_eq!(fake.requests_for("session.resize_pane").len(), 1);
}

#[test]
fn close_block_sends_block_close() {
    let (fake, _inst, _) = column_fake(column_view(
        1,
        json!({"rect": [0, 0, 1, 1], "split": {
            "split_id": "s1", "direction": "vertical", "ratio": 0.5,
            "before": {"rect": [0, 0, 1, 0.5], "block_id": "b1"},
            "after": {"rect": [0, 0.5, 1, 0.5], "block_id": "b2"},
        }}),
        &["b1", "b2"],
    ));
    fake.reply("session.list_blocks", blocks(&["b1", "b2"]));
    fake.reply("block.close", json!({"revision": 2}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    hub.open_column(&column_req(Vec::new()))
        .expect("open_column");

    hub.column_close_block("t::2", "b2").expect("close");
    assert!(fake.requests_for("session.new_window").is_empty());
    let p = &fake.requests_for("block.close")[0].payload;
    assert_eq!(*p, json!({"session_id": "session:new", "block_id": "b2"}));
    assert!(fake.requests_for("session.destroy").is_empty());
    assert!(!block_bound(&hub, "b2"), "the closed block's key goes");
    assert!(
        RexStore::load(path).get("t::2").is_some(),
        "the column stays mapped"
    );
}

#[test]
fn closing_a_block_of_an_ended_column_is_already_closed() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply("session.destroy", json!({}));
    hub.destroy("t::2").expect("☠ ends it");
    // Its relay's exit races in after: nothing is left to close.
    hub.column_close_block("t::2", "b1")
        .expect("already closed");
    assert!(fake.requests_for("block.close").is_empty());
    assert!(fake.requests_for("session.new_window").is_empty());
}

#[test]
fn close_scratch_tab_sends_close_window() {
    let (fake, _inst, _) = column_fake(windows_view(
        "session:new",
        1,
        &[("window:1", "one", "b1"), ("window:2", "two", "b2")],
    ));
    fake.reply("session.list_blocks", blocks(&["b1", "b2"]));
    fake.reply("session.close_window", json!({"revision": 2}));
    let dir = tempfile::tempdir().unwrap();
    let (hub, path) = hub_on(fake.endpoint(), &dir);
    hub.open_column(&column_req(Vec::new()))
        .expect("open_column");

    hub.column_close_tab("t::2", "window:2").expect("close");
    assert!(fake.requests_for("session.new_window").is_empty());
    let p = &fake.requests_for("session.close_window")[0].payload;
    assert_eq!(
        *p,
        json!({"session_id": "session:new", "window_id": "window:2"})
    );
    assert!(fake.requests_for("session.destroy").is_empty());
    assert!(!block_bound(&hub, "b2"), "its blocks' keys go");
    assert!(block_bound(&hub, "b1"));
    let column = hub.column("local", "session:new").expect("still viewed");
    assert_eq!(
        column
            .windows
            .iter()
            .map(|w| w.window_id.as_str())
            .collect::<Vec<_>>(),
        ["window:1"]
    );
    assert!(RexStore::load(path).get("t::2").is_some());
}

#[test]
fn closing_the_last_scratch_tab_keeps_the_session() {
    let (fake, hub, _, dir) = opened_column();
    fake.reply("session.close_window", json!({"revision": 3}));
    hub.column_close_tab("t::2", "window:1").expect("close");
    let closed = &fake.requests_for("session.close_window")[0].payload;
    assert_eq!(closed["window_id"], "window:1");
    assert!(fake.requests_for("session.destroy").is_empty());
    let path = dir.path().join("rex-sessions.json");
    assert!(RexStore::load(path).get("t::2").is_some(), "still mapped");
    assert!(!block_bound(&hub, "b1"));
}

#[test]
fn column_fill_opens_a_shell_in_an_empty_session() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply("session.list_blocks", blocks(&[]));
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["b9"], "revision": 2}),
    );
    let made = hub
        .column_fill("t::2", Path::new("/work/t"), &[])
        .expect("fill");
    assert_eq!(made.as_deref(), Some("window:9"));
    let calls = fake.requests_for("session.new_window");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].payload["layout"],
        super::layout::stack_layout(&[], Path::new("/work/t"))
    );
    assert!(block_bound(&hub, "b9"));
}

#[test]
fn column_fill_rebuilds_the_configured_stack() {
    // A column Rex lost (a restart that didn't keep its blocks) comes back in its config shape,
    // each pane's `cmd` typed in, not as one bare shell.
    let (fake, hub, _, _dir) = opened_column();
    fake.reply("session.list_blocks", blocks(&[]));
    fake.reply(
        "session.new_window",
        json!({"window_id": "window:9", "block_ids": ["b9", "b10"], "revision": 2}),
    );
    let stack = [stack_pane(0.4, Some("make watch")), stack_pane(0.6, None)];
    let made = hub
        .column_fill("t::2", Path::new("/work/t"), &stack)
        .expect("fill");
    assert_eq!(made.as_deref(), Some("window:9"));
    let calls = fake.requests_for("session.new_window");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].payload["layout"],
        super::layout::stack_layout(&stack, Path::new("/work/t"))
    );
}

#[test]
fn column_fill_leaves_a_session_holding_a_block() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply("session.list_blocks", blocks(&["b1"]));
    let made = hub
        .column_fill("t::2", Path::new("/work/t"), &[])
        .expect("fill");
    assert_eq!(made, None);
    assert!(fake.requests_for("session.new_window").is_empty());
}

#[test]
fn column_fill_answers_within_the_open_budget() {
    // A Rex slow to list the session's blocks: the fill can't tell, so it leaves the column
    // alone, inside the open budget rather than the 10 s call default.
    let (fake, hub, _, _dir) = opened_column();
    fake.on("session.list_blocks", |_, _| {
        Reply::ok(blocks(&[])).after(Duration::from_secs(10))
    });
    let started = Instant::now();
    let made = hub.column_fill("t::2", Path::new("/work/t"), &[]);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
    assert!(!matches!(made, Ok(Some(_))), "made a tab: {made:?}");
    assert!(fake.requests_for("session.new_window").is_empty());
}

#[test]
fn column_fill_of_an_ended_column_does_nothing() {
    let (fake, hub, _, _dir) = opened_column();
    fake.reply("session.destroy", json!({}));
    hub.destroy("t::2").expect("☠ ends it");
    assert_eq!(
        hub.column_fill("t::2", Path::new("/w"), &[]).expect("fill"),
        None
    );
    assert!(fake.requests_for("session.new_window").is_empty());
}

#[test]
fn column_exit_of_last_block_keeps_the_session() {
    let (fake, hub, _, dir) = opened_column();
    fake.reply("block.close", json!({"revision": 3}));
    hub.column_close_block("t::2", "b1").expect("exit");
    assert_eq!(
        fake.requests_for("block.close")[0].payload["block_id"],
        "b1"
    );
    assert!(fake.requests_for("session.destroy").is_empty());
    let path = dir.path().join("rex-sessions.json");
    assert!(RexStore::load(path).get("t::2").is_some(), "still mapped");
    assert!(!block_bound(&hub, "b1"));
}

#[test]
fn column_follows_rex_app_split() {
    let (fake, hub, held, _dir) = opened_column();
    let rx = hub.subscribe();
    *held.lock().unwrap() = column_view(
        2,
        json!({"rect": [0, 0, 1, 1], "split": {
            "split_id": "s1", "direction": "vertical", "ratio": 0.5,
            "before": {"rect": [0, 0, 1, 0.5], "block_id": "b1"},
            "after": {"rect": [0, 0.5, 1, 0.5], "block_id": "b2"},
        }}),
        &["b1", "b2"],
    );
    fake.push_session_event(
        "session:new",
        "session_view_changed",
        json!({"revision": 2}),
    );
    next_event(&rx, |e| {
        matches!(e, HubEvent::WindowsChanged { server, session_id }
            if server == "local" && session_id == "session:new")
    });
    let column = hub.column("local", "session:new").expect("column");
    assert_eq!(column.windows[0].layout.tiles().len(), 2);
    assert!(
        block_bound(&hub, "b2"),
        "a block made in Rex.app is bound too"
    );
}

#[test]
fn watch_project_attaches_a_stored_session_without_creating_one() {
    use super::agent_open::tests::{fake, hub, map, open};
    let f = fake(Some("s1"), vec![("window:1", "block:1", "a")]);
    let dir = tempfile::tempdir().unwrap();
    map(&dir.path().join("rex-sessions.json"), "s1");
    let (hub, _) = hub(f.endpoint(), &dir);

    assert_eq!(hub.watch_project(&open(None)), Ok(true));
    let attached = f.requests_for("session.attach");
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].payload["session_id"], "s1");
    assert!(f.requests_for("session.create").is_empty());
    assert_eq!(hub.agent_panes("local", "s1"), ["t"]);
}

#[test]
fn watch_project_with_no_stored_session_does_nothing() {
    use super::agent_open::tests::{fake, hub, open};
    let f = fake(None, vec![]);
    let dir = tempfile::tempdir().unwrap();
    let (hub, _) = hub(f.endpoint(), &dir);

    assert_eq!(hub.watch_project(&open(None)), Ok(false));
    assert!(f.requests_for("session.attach").is_empty());
    assert!(f.requests_for("session.create").is_empty());
}

#[test]
fn watch_project_of_an_ended_session_does_nothing() {
    use super::agent_open::tests::{fake, hub, map, open};
    let f = fake(None, vec![]);
    let dir = tempfile::tempdir().unwrap();
    map(&dir.path().join("rex-sessions.json"), "s1");
    let (hub, _) = hub(f.endpoint(), &dir);

    assert_eq!(hub.watch_project(&open(None)), Ok(false));
    assert!(f.requests_for("session.create").is_empty());
    assert!(hub.agent_panes("local", "s1").is_empty());
}

static WATCH_AUTOSTARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_watch_autostart(_: Duration) -> Result<(), RexError> {
    WATCH_AUTOSTARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[test]
fn watch_project_never_starts_rex() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    super::agent_open::tests::map(&path, "s1");
    let missing = Endpoint::Unix(dir.path().join("no-server.sock"));
    let hub = RexHub::for_test_autostart(path, info(), missing, counting_watch_autostart);

    let req = super::agent_open::tests::open(None);
    assert_eq!(hub.watch_project(&req), Err(RexError::Unreachable));
    assert_eq!(
        WATCH_AUTOSTARTS.load(Ordering::SeqCst),
        0,
        "a Rex the user quit stays quit"
    );
}

#[test]
fn a_watched_cold_tab_stays_cold_after_refresh() {
    use super::agent_open::tests::{fake, hub, map, open, store};
    use super::lifecycle::AgentOp;
    use crate::registry::Registry;
    use crate::surface::{PixelRect, TabSpec};

    let f = fake(Some("s1"), vec![("window:1", "block:1", "a")]);
    let dir = tempfile::tempdir().unwrap();
    map(&dir.path().join("rex-sessions.json"), "s1");
    let (hub, _) = hub(f.endpoint(), &dir);
    let s = store(vec![]);
    let req = open(None);
    assert_eq!(hub.watch_project(&req), Ok(true));
    let found = hub
        .agent_op(&s, &req, &AgentOp::Refresh, 7)
        .expect("refresh");
    assert_eq!(
        found.agents.len(),
        1,
        "the watched session's agent is followed"
    );

    let rect = PixelRect {
        x: 0.0,
        y: 0.0,
        width: 100.0,
        height: 100.0,
    };
    let mut r = Registry::new(std::ptr::null_mut(), rect);
    r.set_rex_opener(Box::new(|_| Ok(())));
    let spec = TabSpec {
        colour: None,
        id: "t".into(),
        title: "t".into(),
        dir: PathBuf::from("/work/t"),
        shell: "fish".into(),
        startup: Some("agent".into()),
        group: None,
        probe: None,
        kill: None,
        suspend: None,
        tree: false,
        tree_path: Vec::new(),
        split: None,
        server: Some("local".into()),
        resume: None,
    };
    r.add(&spec, false).unwrap();
    // On screen, its own open still in flight: nothing live yet.
    let _ = r.activate("t");
    assert!(r.is_connecting("t"));

    // An answer with nothing live mustn't settle the pane over its open either.
    r.sync_agents("t", Default::default(), false).unwrap();
    assert!(r.is_connecting("t"), "its own open still lands");
    r.sync_agents("t", found, false).unwrap();
    let dto = r.tab_dtos().into_iter().find(|d| d.id == "t").unwrap();
    assert!(!dto.spawned, "a followed answer brings no cold tab live");
    assert!(r.agent_keys("t").is_empty(), "no agent slot to spawn");
    assert!(r.is_connecting("t"));
}

static FOLLOW_AUTOSTARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn counting_follow_autostart(_: Duration) -> Result<(), RexError> {
    FOLLOW_AUTOSTARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[test]
fn a_watched_projects_refresh_never_starts_rex() {
    use super::agent_open::tests::{fake, map, open, store};
    use super::lifecycle::AgentOp;
    use std::sync::atomic::Ordering;
    let f = fake(Some("s1"), vec![("window:1", "block:1", "a")]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rex-sessions.json");
    map(&path, "s1");
    let hub = RexHub::for_test_autostart(path, info(), f.endpoint(), counting_follow_autostart);
    let rx = hub.subscribe();
    let req = open(None);
    assert_eq!(hub.watch_project(&req), Ok(true));

    // The user quits Rex before the watch's Refresh runs.
    drop(f);
    next_event(&rx, |e| matches!(e, HubEvent::Disconnected { .. }));
    let s = store(vec![]);
    assert!(hub.agent_op(&s, &req, &AgentOp::Refresh, 7).is_err());
    assert_eq!(
        FOLLOW_AUTOSTARTS.load(Ordering::SeqCst),
        0,
        "a Rex the user quit stays quit"
    );
}

/// The All Agents tab's wiring across windows: which windows' projects it lists, where a row's
/// op runs, and what its combined surfaces follow.
mod all_agents_wiring {
    use super::super::agent_open::tests::{fake, hub, map, record, state_of, store};
    use super::super::agents::RecordState;
    use super::super::all_agents::{all_agents_list, awake_keys};
    use super::super::attention::Attention;
    use super::super::lifecycle::AgentOp;
    use crate::manager::{WindowManager, WindowState, INITIAL_RECT};
    use crate::registry::{agent_key, Registry};
    use crate::rex::{PaneTarget, RexHub};
    use crate::surface::TabSpec;

    fn rex_tab(id: &str) -> TabSpec {
        TabSpec {
            colour: None,
            id: id.into(),
            title: id.into(),
            dir: std::path::PathBuf::from("/work").join(id),
            shell: "sh".into(),
            startup: Some("agent".into()),
            group: None,
            probe: None,
            kill: None,
            suspend: None,
            tree: false,
            tree_path: Vec::new(),
            split: None,
            server: Some("local".into()),
            resume: None,
        }
    }

    fn registry(tabs: &[&str]) -> Registry {
        let mut r = Registry::new(std::ptr::null_mut(), INITIAL_RECT);
        for t in tabs {
            r.add(&rex_tab(t), false).unwrap();
        }
        r
    }

    fn window(title: &str, registry: Registry) -> WindowState {
        WindowState {
            registry,
            title: title.into(),
            colour: "#000000".into(),
            open_tabs_section: false,
            background_tabs_section: false,
            spawn_error: None,
            session_key: title.into(),
            chrome_ready: false,
            pending_focus: None,
            origin: None,
        }
    }

    fn manager(windows: Vec<(&str, Registry)>) -> WindowManager {
        let mut m = WindowManager::new();
        let src: String = windows
            .iter()
            .map(|(t, _)| format!("[[window]]\ntitle = \"{t}\"\n"))
            .collect();
        let c = warden_config::resolve::resolve(warden_config::raw::parse(&src).unwrap())
            .unwrap()
            .0;
        m.adopt(c.clone(), c);
        for (t, r) in windows {
            m.windows.insert(t.into(), window(t, r));
        }
        m
    }

    fn target(block: &str) -> PaneTarget {
        PaneTarget {
            endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
            session_id: "session:s".into(),
            block_id: block.into(),
        }
    }

    /// The agent window `label`'s All Agents tab shows.
    fn shown(m: &WindowManager, label: &str) -> Option<String> {
        let dtos = m.windows[label].registry.tab_dtos();
        dtos.into_iter().find(|d| d.all_agents)?.agents_selected
    }

    #[test]
    fn an_op_from_a_window_not_holding_the_project_runs_on_it() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _): (RexHub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let m = manager(vec![("A", registry(&["t"])), ("B", registry(&[]))]);

        let req = m.agent_request(Some("B"), "t").expect("found in window A");
        assert_eq!(req.pane_key, "t");
        hub.agent_op(&s, &req, &AgentOp::Rename("a".into(), "review".into()), 7)
            .expect("rename");
        assert_eq!(state_of(&s, "a").unwrap().name, "review");
        assert_eq!(m.agent_request(Some("B"), "missing"), None);
    }

    #[test]
    fn a_released_combined_slot_stays_until_the_list_drops_it_and_leans() {
        let mut project = registry(&["t"]);
        project.force_ready_agents("t", &["a", "b"], Some("a"));
        let mut combined = registry(&[]);
        combined.add_all_agents();
        let (a, b) = (agent_key("t", "a"), agent_key("t", "b"));
        combined.retain_all_agents(&[a.clone(), b.clone()]);
        combined.select_all_agent(&a, target("block:a")).unwrap();
        let mut m = manager(vec![("A", project), ("B", combined)]);

        // A spawned surface closing can't be seen here: the null test window never spawns one.
        m.release_agent("t", "a");
        assert_eq!(
            shown(&m, "B"),
            Some(a.clone()),
            "its slot stays for the list to drop"
        );
        // The list without `a` drops its combined slot and leans to `b`.
        assert_eq!(
            m.retain_all_agents(std::slice::from_ref(&b)),
            [("B".to_string(), Some(b))]
        );
    }

    #[test]
    fn removing_a_project_from_the_config_drops_its_rows() {
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let mut reg = registry(&["t"]);
        reg.add_all_agents();
        let a = agent_key("t", "a");
        reg.select_all_agent(&a, target("block:1")).unwrap();
        let mut m = manager(vec![("A", reg)]);
        let list = |m: &WindowManager| {
            all_agents_list(
                &m.rex_projects(),
                |_| true,
                &s.lock().unwrap(),
                &Attention::default(),
                |_| None,
            )
        };
        assert_eq!(awake_keys(&list(&m)), std::slice::from_ref(&a));

        // The hot-reload's reconcile removes `t` from the window.
        m.windows.get_mut("A").unwrap().registry.remove("t");
        let after = list(&m);
        assert!(after.rows.is_empty() && after.projects.is_empty());
        assert_eq!(
            m.retain_all_agents(&awake_keys(&after)),
            [("A".to_string(), None)]
        );
        assert_eq!(shown(&m, "A"), None);
    }

    /// The rows `t`'s stored Live record `a` gives once the hub has tried to watch `t`.
    fn rows_after_watch(
        alive: Option<&'static str>,
    ) -> (Result<bool, rex_client::RexError>, Vec<String>) {
        use super::super::agent_open::tests::open;
        let f = fake(alive, vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "s1");
        let (hub, _): (RexHub, _) = hub(f.endpoint(), &dir);
        let watched = hub.watch_project(&open(None));
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let m = manager(vec![("A", registry(&["t"]))]);
        let list = all_agents_list(
            &m.rex_projects(),
            |p| hub.is_followed(p),
            &s.lock().unwrap(),
            &Attention::default(),
            |_| None,
        );
        (watched, awake_keys(&list))
    }

    #[test]
    fn a_stored_live_record_of_a_project_the_hub_doesnt_follow_gives_no_row() {
        // Rex no longer has the stored session: last launch's Live record stays in the store.
        assert_eq!(rows_after_watch(None), (Ok(false), Vec::new()));
    }

    #[test]
    fn a_followed_projects_live_record_gives_its_row() {
        assert_eq!(
            rows_after_watch(Some("s1")),
            (Ok(true), vec![agent_key("t", "a")])
        );
    }

    #[test]
    fn projects_come_from_every_window_once_in_window_order() {
        let m = manager(vec![
            ("one", registry(&["p", "q"])),
            ("two", registry(&["q", "r"])),
        ]);
        let ids: Vec<String> = m.rex_projects().into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["p", "q", "r"]);
    }
}

mod update_status {
    use super::*;
    use crate::rex::server::ServerBuild;

    fn build(version: &str, built_at: &str) -> ServerBuild {
        ServerBuild {
            version: version.into(),
            built_at: built_at.into(),
        }
    }

    fn running_25() -> ServerBuild {
        build("0.1.0-preview.25", "2026-11-20T10:00:00Z")
    }

    /// A hub connected to a fake whose `server.version` answers `reply`, bundled build `bundled`.
    fn connected(reply: Value, bundled: ServerBuild) -> (RexHub, FakeServer, tempfile::TempDir) {
        let fake = scripted(json!([]));
        fake.reply("server.version", reply);
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = hub_on(fake.endpoint(), &dir);
        hub.set_bundled_for_test(bundled);
        hub.connect("local").expect("connect");
        (hub, fake, dir)
    }

    fn version_reply(b: &ServerBuild) -> Value {
        json!({"rex_version": b.version, "built_at": b.built_at})
    }

    #[test]
    fn update_status_offers_a_newer_bundled_server() {
        let bundled = build("0.1.0-preview.27", "2026-12-01T21:29:44Z");
        let (hub, _f, _d) = connected(version_reply(&running_25()), bundled.clone());
        assert_eq!(hub.update_status("local"), Ok((running_25(), bundled)));
    }

    #[test]
    fn update_status_up_to_date() {
        let (hub, _f, _d) = connected(version_reply(&running_25()), running_25());
        assert_eq!(
            hub.update_status("local"),
            Err("up to date (0.1.0-preview.25)".to_owned())
        );
    }

    #[test]
    fn update_status_not_local() {
        let (hub, _f, _d) = connected(version_reply(&running_25()), running_25());
        assert_eq!(
            hub.update_status("work"),
            Err("only this Mac's server updates".to_owned())
        );
    }

    #[test]
    fn update_status_unreadable_version() {
        let (hub, _f, _d) = connected(json!({}), running_25());
        assert_eq!(
            hub.update_status("local"),
            Err("the running Rex server didn't say its version".to_owned())
        );
    }
}
