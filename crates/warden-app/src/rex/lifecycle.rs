//! The agent tab list's lifecycle: new, wake, sleep, close, reopen, fork and rename an agent
//! tab, and follow windows that change in Rex — each one pass over the pane's records under the
//! pane's hold ([`RexHub::agent_op`]) — plus what the list shows ([`agent_list`]).
//!
//! The commands run here: a worker does the Rex work, the answer lands on the main thread in
//! every window holding the tab ([`Registry::sync_agents`](crate::registry::Registry::sync_agents)),
//! and `warden:agents` carries the list after every result, every reported resume command, and
//! every window or status change Rex reports for a followed pane.

use std::sync::Mutex;
use std::time::Instant;

use rex_client::{Endpoint, RexError};
use tauri::{AppHandle, Emitter, Manager};

use super::agents::{self, AgentRecord, AgentStore, RecordState};
use super::attention::{self, Attention};
use super::spawn::unix_now;
use super::windows::{AgentState, BlockStatus, BlockedKind};
use super::{budget_error, lock, HubEvent, RexHub, OPEN_BUDGET};
use crate::registry::{AgentsOpened, PaneIdx, RexOpen, RexTab, WindowSleep};
use crate::ManagerState;

/// Why an agent tab can't sleep, or closes for good: it never reported its resume command.
pub const NO_RESUME: &str = "this agent hasn't reported how to resume it";

const NO_AGENT: &str = "that agent tab is gone";

/// One lifecycle step on a pane's agent tabs, by record id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOp {
    /// A new window typing the tab's `cmd`, selected, last in the group (ungrouped when `None`).
    New(Option<String>),
    /// Bring an asleep agent back (selecting a live one).
    Wake(String),
    /// Close the agent's window and keep it asleep, to wake later.
    Sleep(String),
    /// As sleep, into the closed fold; without a resume command it goes for good, `confirmed`.
    Close { id: String, confirmed: bool },
    /// Wake a closed agent, the most recently closed when `None`.
    Reopen(Option<String>),
    /// A new tab below the agent, in its group, selected, resuming the same conversation as an
    /// independent branch ([`agents::fork_command`]); the agent itself is left as it is.
    Fork(String),
    /// Name the tab, pinned over its topic; a live one's window is relabelled in Rex. An empty
    /// name resets it.
    Rename(String, String),
    /// Follow the session's windows as they are now.
    Refresh,
    /// The agent's program exited and its window was let go ([`RexHub::end_agent_if_exited`]):
    /// as a confirmed close, without the Rex call. Closed even when its session ended with it,
    /// which a refresh would read as a lost session and sleep it, waking it on the next open.
    Exited(String),
}

impl AgentOp {
    /// Whether this op follows something Rex already made happen ([`follow`]) rather than asking
    /// for a change: such an op never starts a stopped Rex, so a Rex the user quit stays quit.
    fn follows_rex(&self) -> bool {
        matches!(self, AgentOp::Refresh | AgentOp::Exited(_))
    }
}

/// Why `op` can't run on `records`: sleeping, closing unconfirmed or forking an agent that never
/// reported its resume command ([`NO_RESUME`]); forking one whose harness can't fork
/// ([`agents::CANT_FORK`]) or a tab the list doesn't show ([`NO_AGENT`]).
pub fn refusal(op: &AgentOp, records: &[AgentRecord]) -> Option<&'static str> {
    if let AgentOp::Fork(id) = op {
        let Some(r) = records
            .iter()
            .find(|r| r.id == *id && r.state != RecordState::Closed)
        else {
            return Some(NO_AGENT);
        };
        return match r.resume.as_deref() {
            None => Some(NO_RESUME),
            Some(resume) => agents::fork_command(resume).err(),
        };
    }
    let id = match op {
        AgentOp::Sleep(id)
        | AgentOp::Close {
            id,
            confirmed: false,
        } => id,
        _ => return None,
    };
    records
        .iter()
        .any(|r| r.id == *id && r.state == RecordState::Live && r.resume.is_none())
        .then_some(NO_RESUME)
}

/// How an op failed: refused before any Rex work, or Rex said no.
enum Failed {
    Refused(&'static str),
    Rex(RexError),
}

/// A close's window, asked of Rex once the list without it is shown and the pane released, and
/// its record as it was, to put back if Rex refuses.
struct Closing {
    session: Option<(Endpoint, String)>,
    sid: String,
    window: String,
    before: AgentRecord,
}

impl From<RexError> for Failed {
    fn from(e: RexError) -> Self {
        Failed::Rex(e)
    }
}

impl RexHub {
    /// Run `op` on `req`'s agent pane: reconcile its records with its session, act, then settle
    /// which one is selected — the one the op shows, else the selected one if live, else its
    /// nearest live neighbour in list order — and bind the live ones as an open does. The whole
    /// op holds the pane under one [`OPEN_BUDGET`]; the store is never held across a call. `Err`
    /// is the refusal or failure, as the tab shows it.
    pub fn agent_op(
        &self,
        store: &Mutex<AgentStore>,
        req: &RexOpen,
        op: &AgentOp,
        now: u64,
    ) -> Result<AgentsOpened, String> {
        let mut last = AgentsOpened::default();
        self.agent_op_shown(store, req, op, now, |opened| last = opened)?;
        Ok(last)
    }

    /// [`RexHub::agent_op`], handing `shown` each list it stores as it stores it. A close stores
    /// and shows its list before asking Rex to close the window — Rex answers only once the
    /// program in it has exited, which an agent shutting down cleanly makes take a second — and,
    /// if Rex then refuses, shows the record put back as it was before returning the refusal.
    /// That wait is outside the pane's hold, so the next op (⌘T right after ⌘W) doesn't queue
    /// behind the exit; the window is closing ([`RexHub::windows`] leaves it out) meanwhile.
    pub fn agent_op_shown(
        &self,
        store: &Mutex<AgentStore>,
        req: &RexOpen,
        op: &AgentOp,
        now: u64,
        mut shown: impl FnMut(AgentsOpened),
    ) -> Result<(), String> {
        let deadline = Instant::now() + OPEN_BUDGET;
        let done = match self.inner.hold_pane(&req.pane_key, Some(deadline)) {
            Ok(_held) => self.agent_op_until(store, req, op, now, deadline, &mut shown),
            Err(e) => Err(Failed::Rex(e)),
        }
        .and_then(|closing| match closing {
            Some(c) => self.finish_close(store, req, c, &mut shown),
            None => Ok(()),
        });
        match done {
            Ok(()) => Ok(()),
            Err(Failed::Refused(why)) => Err(why.to_owned()),
            Err(Failed::Rex(e)) => Err(super::spawn::open_error(
                &req.server,
                &budget_error(deadline, e),
            )),
        }
    }

    /// The main panes followed as agent tabs (opened as agent panes, or watched:
    /// [`RexHub::watch_project`]) whose session is `session_id` on `server`.
    pub fn agent_panes(&self, server: &str, session_id: &str) -> Vec<String> {
        let st = self.inner.lock();
        let mut panes: Vec<String> = st
            .agent_panes
            .iter()
            .filter(|p| {
                st.record(p)
                    .is_some_and(|r| r.server == server && r.session_id == session_id)
            })
            .cloned()
            .collect();
        panes.sort();
        panes
    }

    fn agent_op_until(
        &self,
        store: &Mutex<AgentStore>,
        req: &RexOpen,
        op: &AgentOp,
        now: u64,
        deadline: Instant,
        shown: &mut dyn FnMut(AgentsOpened),
    ) -> Result<Option<Closing>, Failed> {
        let (project, server) = (req.pane_key.as_str(), req.server.as_str());
        let mut held = lock(store).records(project);
        if let Some(why) = refusal(op, &held) {
            return Err(Failed::Refused(why));
        }
        let mut session = self.current_session(project, server, deadline, !op.follows_rex())?;
        // A restored session is retired here as an open retires it, so an op never adds an agent
        // to bare shells a later open would close along with it.
        if let Some((_, sid)) = session.as_ref().filter(|_| self.is_restored(project)) {
            if self.retire_restored(store, project, server, &sid.clone(), now, deadline)? {
                session = None;
            }
            held = lock(store).records(project);
        }
        let windows = match &session {
            Some((_, sid)) => self.windows(server, sid),
            None => Vec::new(),
        };
        let mut records = agents::reconcile(project, &held, &windows, session.is_some(), now);
        let at = |records: &[AgentRecord], id: &str| {
            records
                .iter()
                .position(|r| r.id == id)
                .ok_or(Failed::Refused(NO_AGENT))
        };
        let mut want = None;
        // A tab closing for good is dropped once the selection has leaned off it.
        let mut drop = None;
        // A close's window, asked of Rex once the list without it is shown, and its record as it
        // was, to put back if Rex refuses.
        let mut closing = None;
        match op {
            AgentOp::Refresh => {}
            AgentOp::Exited(id) => {
                // Gone already when its window closed in a live session without a resume command.
                // Only an agent stored live exited: one already asleep had its window closed by
                // warden (a restored session's open), and stays asleep for its row to wake.
                let was_live = held
                    .iter()
                    .any(|r| r.id == *id && r.state == RecordState::Live);
                let open = records
                    .iter_mut()
                    .filter(|_| was_live)
                    .find(|r| r.id == *id && r.state != RecordState::Closed);
                if let Some(r) = open {
                    if r.exit(now) {
                        drop = Some(r.id.clone());
                    }
                }
            }
            AgentOp::New(group) => {
                let made = match &session {
                    Some((_, sid)) => self.inner.new_window_until(
                        server,
                        sid,
                        &req.dir,
                        req.startup.as_deref(),
                        None,
                        deadline,
                    )?,
                    None => {
                        let t = self.inner.ensure_until(
                            project,
                            server,
                            &req.dir,
                            req.startup.as_deref(),
                            &req.label,
                            None,
                            deadline,
                        )?;
                        let w = self.window_of(server, &t.session_id, &t.block_id)?;
                        session = Some((t.endpoint, t.session_id));
                        w
                    }
                };
                let sid = session
                    .as_ref()
                    .map(|(_, s)| s.as_str())
                    .unwrap_or_default();
                let mut windows = self.windows(server, sid);
                if !windows.iter().any(|w| w.window_id == made.window_id) {
                    windows.push(made.clone());
                }
                records = agents::reconcile(project, &records, &windows, true, now);
                want = records
                    .iter()
                    .position(|r| r.window_id.as_deref() == Some(made.window_id.as_str()));
                // Appended last, so last in its group too.
                let group = group.as_deref().map(str::trim).filter(|g| !g.is_empty());
                if let (Some(i), Some(g)) = (want, group) {
                    records[i].group = Some(g.to_owned());
                }
            }
            AgentOp::Wake(id) | AgentOp::Reopen(Some(id)) => {
                let i = at(&records, id)?;
                if records[i].state != RecordState::Live {
                    self.wake_until(req, &mut session, &mut records[i], deadline)?;
                }
                want = Some(i);
            }
            AgentOp::Reopen(None) => {
                let i = records
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.state == RecordState::Closed)
                    .max_by_key(|(_, r)| r.closed_at)
                    .map(|(i, _)| i)
                    .ok_or(Failed::Refused(NO_AGENT))?;
                self.wake_until(req, &mut session, &mut records[i], deadline)?;
                want = Some(i);
            }
            AgentOp::Sleep(id) => {
                let i = at(&records, id)?;
                if records[i].state == RecordState::Live {
                    self.close_window_of(server, session.as_ref(), &mut records[i], deadline)?;
                    records[i].state = RecordState::Asleep;
                }
            }
            AgentOp::Close { id, .. } => {
                let i = at(&records, id)?;
                let r = &mut records[i];
                if let (Some((_, sid)), Some(w)) = (&session, &r.window_id) {
                    closing = Some((sid.clone(), w.clone(), r.clone()));
                }
                r.window_id = None;
                r.block_id = None;
                if r.resume.is_none() {
                    drop = Some(r.id.clone());
                }
                if r.state != RecordState::Closed {
                    r.state = RecordState::Closed;
                    r.closed_at = Some(now);
                }
            }
            AgentOp::Fork(id) => {
                // Refused once reconcile closed it too: its window went in Rex meanwhile.
                let si = at(&records, id)?;
                let src = records[si].clone();
                if src.state == RecordState::Closed {
                    return Err(Failed::Refused(NO_AGENT));
                }
                let cmd = src
                    .resume
                    .as_deref()
                    .ok_or(Failed::Refused(NO_RESUME))
                    .and_then(|r| agents::fork_command(r).map_err(Failed::Refused))?;
                let cmd = warden_config::apply_resume(req.resume.as_deref(), &cmd);
                let name = match src.name.as_str() {
                    "" => "fork".to_owned(),
                    n => format!("{n} fork"),
                };
                let w = self.open_window_until(req, &mut session, &cmd, Some(&name), deadline)?;
                // Directly below the source: everything after it moves down one.
                for r in records.iter_mut().filter(|r| r.position > src.position) {
                    r.position += 1;
                }
                records.push(AgentRecord {
                    id: agents::new_id(),
                    project: project.to_owned(),
                    name,
                    // Its source's group, unless that was removed while the window opened.
                    group: src
                        .group
                        .clone()
                        .filter(|g| lock(store).groups(project).contains(g)),
                    position: src.position + 1,
                    resume: None,
                    state: RecordState::Live,
                    window_id: Some(w.window_id),
                    block_id: w.block_id,
                    closed_at: None,
                    selected: false,
                    // Its source's first fork, directly below it.
                    lineage: std::iter::once(src.id.clone())
                        .chain(src.lineage.iter().cloned())
                        .collect(),
                    folded: false,
                    // "<name> fork" stays pinned over the shared topic if its source's was.
                    renamed: src.renamed,
                    seen: None,
                });
                // A fork is selected, so its source unfolds to show it.
                records[si].folded = false;
                want = Some(records.len() - 1);
            }
            AgentOp::Rename(id, name) => {
                let i = at(&records, id)?;
                let name = name.trim();
                let window = records[i]
                    .window_id
                    .clone()
                    .filter(|_| records[i].state == RecordState::Live);
                if let (Some((_, sid)), Some(w)) = (&session, window) {
                    self.set_window_label_until(server, sid, &w, name, deadline)?;
                }
                // An empty name resets it: Rex restores its own label, which the block's title
                // then replaces (`RexHub::name_windows`), and the row shows the topic again.
                if !name.is_empty() {
                    records[i].name = name.to_owned();
                }
                records[i].renamed = !name.is_empty();
            }
        }
        if let Some((_, window, _)) = &closing {
            self.mark_closing(server, window);
        }
        shown(self.store_settled(store, project, session.as_ref(), &held, records, want, drop));
        Ok(closing.map(|(sid, window, before)| Closing {
            session,
            sid,
            window,
            before,
        }))
    }

    /// Ask Rex to close `c`'s window, waiting for its program to exit, outside the pane's hold.
    /// A refusal takes the hold again and puts the record back as it was, shown. A timeout is
    /// no refusal: the close was sent, and Rex answers only once the program has exited, which a
    /// slow one makes take longer than the call's wait.
    fn finish_close(
        &self,
        store: &Mutex<AgentStore>,
        req: &RexOpen,
        c: Closing,
        shown: &mut dyn FnMut(AgentsOpened),
    ) -> Result<(), Failed> {
        let (project, server) = (req.pane_key.as_str(), req.server.as_str());
        let e = match self.close_window(server, &c.sid, &c.window) {
            Ok(()) | Err(RexError::Timeout) => return Ok(()),
            Err(e) => e,
        };
        let _held = self
            .inner
            .hold_pane(project, Some(Instant::now() + OPEN_BUDGET))?;
        let held = lock(store).records(project);
        let mut records: Vec<AgentRecord> = held
            .iter()
            .filter(|r| r.id != c.before.id)
            .cloned()
            .collect();
        records.push(c.before);
        let want = Some(records.len() - 1);
        let session = c.session.as_ref();
        shown(self.store_settled(store, project, session, &held, records, want, None));
        Err(e.into())
    }

    /// Settle `records` (`project`'s, changed from `held`) as [`settle`] does around `want`, drop
    /// record `drop` once the selection has leaned off it, bind the live ones and store them.
    #[allow(clippy::too_many_arguments)]
    fn store_settled(
        &self,
        store: &Mutex<AgentStore>,
        project: &str,
        session: Option<&(Endpoint, String)>,
        held: &[AgentRecord],
        mut records: Vec<AgentRecord>,
        want: Option<usize>,
        drop: Option<String>,
    ) -> AgentsOpened {
        let groups = lock(store).groups(project);
        renumber(&mut records, &groups);
        let shown = settle(&mut records, want, false);
        if let Some(id) = drop {
            records.retain(|r| r.id != id);
        }
        let shown = shown.and_then(|i| {
            let id = records.get(i).map(|r| r.id.clone())?;
            records.iter().position(|r| r.id == id)
        });
        let opened = self.bind_agents(project, session, &records, shown);
        lock(store).merge(held, records);
        opened
    }

    /// `project`'s session on `server`: the one the hub already follows, read without a call,
    /// else found ([`RexHub::find_session_until`], starting a stopped local Rex when `start`).
    /// `None` once it is gone.
    fn current_session(
        &self,
        project: &str,
        server: &str,
        deadline: Instant,
        start: bool,
    ) -> Result<Option<(Endpoint, String)>, RexError> {
        let mapped = self.inner.lock().stored_session(project, server);
        if let Some(sid) = mapped {
            let followed = self.inner.watching(server, &sid) && self.session_alive(project);
            if let Some((_, endpoint)) = self.inner.current(server).filter(|_| followed) {
                return Ok(Some((endpoint, sid)));
            }
        }
        self.find_session_until(project, server, deadline, start)
    }

    /// Close `record`'s window, if it has one in `session`, and unhook the record from it.
    fn close_window_of(
        &self,
        server: &str,
        session: Option<&(Endpoint, String)>,
        record: &mut AgentRecord,
        deadline: Instant,
    ) -> Result<(), RexError> {
        if let (Some((_, sid)), Some(w)) = (session, record.window_id.as_deref()) {
            self.close_window_until(server, sid, w, deadline)?;
        }
        record.window_id = None;
        record.block_id = None;
        Ok(())
    }
}

/// Why a server can't sleep: warden has no connection to it.
pub const NOT_RUNNING: &str = "not running";

/// Why a server can't sleep: Rex stops only for a client on its own socket.
pub const NOT_LOCAL: &str = "stops only from its own Mac";

/// Why a server can't sleep or update again: an update is under way on it.
pub const UPDATING: &str = "updating";

/// Why the local server can't update yet: Rex.app's server build is being read.
pub const CHECKING: &str = "checking Rex.app's server…";

/// What sleeping a server loses for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LossKind {
    /// A live agent tab that never reported its resume command.
    Agent,
    /// A session warden doesn't own: Rex.app's, the phone's, an unclaimed row's.
    Session,
    /// A resumable agent tab mid-turn (working, or blocked on the user), whose turn an update
    /// cuts: its partial reply and running tool call are lost.
    Interrupted,
}

/// One thing a server's sleep loses, by the name the confirm lists it under.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LossItem {
    pub kind: LossKind,
    pub name: String,
}

/// Sleeping a server or a project: the agent records that go asleep, and what is lost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SleepPlan {
    pub sleep: Vec<String>,
    pub lose: Vec<LossItem>,
}

/// How [`RexHub::sleep_server`] or [`RexHub::sleep_project`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slept {
    /// The server stopped, or the project's sessions ended.
    Done,
    /// Nothing ended: there's now a loss the plan didn't list — this plan, to confirm.
    Unconfirmed(SleepPlan),
}

/// Remove one `name` from `names`; `false` if there is none.
fn take(names: &mut Vec<String>, name: &str) -> bool {
    let at = names.iter().position(|n| n == name);
    at.map(|i| names.swap_remove(i)).is_some()
}

impl SleepPlan {
    /// The losses not among `accepted` (names the user confirmed, each good for one loss, since
    /// two projects can share a title). Empty: go ahead.
    pub fn unconfirmed(&self, accepted: &[String]) -> Vec<&LossItem> {
        let mut left = accepted.to_vec();
        self.lose
            .iter()
            .filter(|l| !take(&mut left, &l.name))
            .collect()
    }
}

impl RexHub {
    /// Whether `server` can sleep now: warden is connected to it ([`NOT_RUNNING`]) over its
    /// local socket, the one transport Rex takes `server.stop` on ([`NOT_LOCAL`]).
    pub fn stoppable(&self, server: &str) -> Result<(), &'static str> {
        match self.inner.current(server) {
            None => Err(NOT_RUNNING),
            Some((_, Endpoint::Unix(_))) => Ok(()),
            Some(_) => Err(NOT_LOCAL),
        }
    }

    /// `(running, bundled)` when `server` can update to the Rex.app's newer server; else why it
    /// can't, as shown after the Update Rex Server item's dash. Never runs the Rex CLI: while
    /// Rex.app's build is being read it is [`CHECKING`], and [`HubEvent::BundledRead`] follows.
    pub fn update_status(
        &self,
        server: &str,
    ) -> Result<(super::server::ServerBuild, super::server::ServerBuild), String> {
        use super::server;
        if server != server::LOCAL {
            return Err("only this Mac's server updates".to_owned());
        }
        self.stoppable(server).map_err(str::to_owned)?;
        let running = self
            .running_build(server)
            .ok_or("the running Rex server didn't say its version")?;
        let overridden = lock(&self.inner.bundled_override).clone();
        let bundled = match overridden {
            Some(b) => b,
            None => {
                let hub = std::sync::Arc::downgrade(&self.inner);
                let read = move || {
                    if let Some(hub) = hub.upgrade() {
                        hub.emit([HubEvent::BundledRead]);
                    }
                };
                server::bundled_build(read)
                    .map_err(|_| "Rex.app's server can't be read")?
                    .ok_or(CHECKING)?
            }
        };
        if server::newer(&running, &bundled) {
            Ok((running, bundled))
        } else {
            Err(format!("up to date ({})", running.version))
        }
    }

    /// Mark an update under way on `server`; `false` when one already is. [`RexHub::end_update`]
    /// clears it.
    pub fn begin_update(&self, server: &str) -> bool {
        lock(&self.inner.updating).insert(server.to_owned())
    }

    /// The update [`RexHub::begin_update`] marked on `server` has ended.
    pub fn end_update(&self, server: &str) {
        lock(&self.inner.updating).remove(server);
    }

    /// Whether an update is under way on `server`.
    pub fn is_updating(&self, server: &str) -> bool {
        lock(&self.inner.updating).contains(server)
    }

    /// The build `server` said it runs when warden connected, if it said.
    fn running_build(&self, server: &str) -> Option<super::server::ServerBuild> {
        self.inner
            .lock()
            .conns
            .get(server)
            .and_then(|c| c.build.clone())
    }

    #[cfg(test)]
    pub(crate) fn set_bundled_for_test(&self, b: super::server::ServerBuild) {
        *lock(&self.inner.bundled_override) = Some(b);
    }

    /// What sleeping `server` does, from its session list as last heard: per listed session, the
    /// main pane mapped to it sleeps its live resumable agent records and loses the rest, matched
    /// against the session's windows — as the hub follows them, else read now
    /// ([`RexHub::read_windows`]), so a window no record knows is listed too; a split mapped to it
    /// is scratch, and ends unlisted; one nothing maps is a session lost. `title` names a tab by its key. Reads
    /// the network (worker only); `Err` when a session's windows can't be read, since the plan
    /// would then miss what it loses.
    pub fn plan_server_sleep(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        title: &dyn Fn(&str) -> Option<String>,
    ) -> Result<SleepPlan, RexError> {
        self.plan_on(store, server, None, title, false)
    }

    /// What sleeping project `panes` (one tab's pane keys) on `server` does: as
    /// [`RexHub::plan_server_sleep`], over only the sessions those panes map to, so no other
    /// project's session is a loss. Empty once its sessions are gone.
    pub fn plan_project_sleep(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        panes: &[String],
        title: &dyn Fn(&str) -> Option<String>,
    ) -> Result<SleepPlan, RexError> {
        self.plan_on(store, server, Some(panes), title, false)
    }

    /// What updating `server` does: [`RexHub::plan_server_sleep`]'s plan, also naming each agent
    /// it sleeps mid-turn as [`LossKind::Interrupted`].
    pub fn plan_server_update(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        title: &dyn Fn(&str) -> Option<String>,
    ) -> Result<SleepPlan, RexError> {
        self.plan_on(store, server, None, title, true)
    }

    /// The one planner behind both sleeps and the update: `server`'s listed sessions, narrowed to
    /// those `panes` map to when given; with `interrupts`, agents mid-turn are named too
    /// ([`plan_records`]).
    fn plan_on(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        panes: Option<&[String]>,
        title: &dyn Fn(&str) -> Option<String>,
        interrupts: bool,
    ) -> Result<SleepPlan, RexError> {
        let (mut sessions, mut mapped) = {
            let st = self.inner.lock();
            let sessions = st.sessions(server).map(<[_]>::to_vec).unwrap_or_default();
            (sessions, st.store.panes_on(server))
        };
        if let Some(panes) = panes {
            mapped.retain(|(k, _)| panes.contains(k));
            sessions.retain(|s| mapped.iter().any(|(_, sid)| *sid == s.id));
        }
        let mut plan = SleepPlan::default();
        let (mut agents, mut unowned) = (Vec::new(), Vec::new());
        for s in &sessions {
            let label = || match s.label.as_str() {
                "" => s.id.clone(),
                l => l.to_owned(),
            };
            let panes: Vec<&str> = mapped
                .iter()
                .filter(|(_, sid)| *sid == s.id)
                .map(|(k, _)| k.as_str())
                .collect();
            if panes.is_empty() {
                unowned.push(LossItem {
                    kind: LossKind::Session,
                    name: label(),
                });
            }
            for key in panes {
                if crate::registry::tab_of_secondary(key).is_some() {
                    continue;
                }
                let windows = if self.inner.watching(server, &s.id) {
                    self.windows(server, &s.id)
                } else {
                    self.read_windows(server, &s.id)?
                };
                let (held, groups) = {
                    let s = lock(store);
                    (s.records(key), s.groups(key))
                };
                let records = agents::reconcile(key, &held, &windows, true, 0);
                let tab = title(key).unwrap_or_else(|| key.to_owned());
                let status = |b: &str| self.block_status(b);
                let interrupt: Option<StatusOf> = interrupts.then_some(&status);
                plan_records(
                    &tab,
                    &records,
                    &groups,
                    interrupt,
                    &mut plan.sleep,
                    &mut agents,
                );
            }
        }
        plan.lose = [agents, unowned].concat();
        Ok(plan)
    }

    /// Sleep `server` as `plan` says: each of its records, one at a time under its pane's hold,
    /// has its window closed and is stored asleep — so a sleep cut short anywhere leaves every
    /// record matching Rex, and a refused stop leaves the agents asleep rather than stranded —
    /// then `server.stop` — unless planning again just before it ([`RexHub::plan_server_sleep`],
    /// `title` naming tabs) finds a loss `plan` didn't list (a window opened meanwhile): then
    /// nothing stops, the slept records stay asleep, and the answer is that plan, to confirm.
    /// Once Rex has stopped, the hub forgets the server's sessions and doesn't reconnect: only a
    /// tab open starts it again.
    pub fn sleep_server(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        plan: &SleepPlan,
        title: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Slept, RexError> {
        self.stop_server(store, server, plan, title, "sleeping server", false)
    }

    /// Update `server` to Rex.app's server: sleep it as [`RexHub::sleep_server`] does, planning
    /// again as [`RexHub::plan_server_update`], then — once the old server is gone — start the
    /// local server as a tab open does, which runs Rex.app's bundled CLI, and connect to it.
    /// `Done` once connected. A start or connect that fails leaves the records asleep and the
    /// server stopped, followed again once a tab opens it. `(from, to)`: the running and Rex.app's
    /// builds, for the log.
    pub fn update_server(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        plan: &SleepPlan,
        title: &dyn Fn(&str) -> Option<String>,
        (from, to): &(super::server::ServerBuild, super::server::ServerBuild),
    ) -> Result<Slept, StopFailed> {
        let (_, endpoint) = self
            .inner
            .current(server)
            .ok_or(StopFailed::NotStopped(RexError::Unreachable))?;
        let doing = format!("updating server {} → {}", from.version, to.version);
        match self.stop_server(store, server, plan, title, &doing, true) {
            Ok(Slept::Done) => {}
            Ok(unconfirmed) => {
                log::info!("Rex {server}: update waits on a new loss to confirm");
                return Ok(unconfirmed);
            }
            Err(e) => {
                log::warn!("Rex {server}: server not updated: {e}");
                return Err(StopFailed::NotStopped(e));
            }
        }
        match self.inner.start_again(server, &endpoint) {
            Ok(()) => {
                match self.running_build(server) {
                    Some(to) => log::info!("Rex {server}: server updated to {}", to.version),
                    None => log::info!("Rex {server}: server updated"),
                }
                Ok(Slept::Done)
            }
            Err(e) => {
                log::warn!("Rex {server}: server stopped but didn't start again: {e}");
                Err(e)
            }
        }
    }

    /// [`RexHub::sleep_server`], logging the stop as `doing`. With `update`, planning again as
    /// [`RexHub::plan_server_update`], before the records sleep too, so an agent of `plan.sleep`
    /// that has started a turn since asks again with nothing slept.
    fn stop_server(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        plan: &SleepPlan,
        title: &dyn Fn(&str) -> Option<String>,
        doing: &str,
        update: bool,
    ) -> Result<Slept, RexError> {
        if update {
            let now = self.plan_server_update(store, server, title)?;
            if let Some(now) = unconfirmed_since(plan, now) {
                return Ok(Slept::Unconfirmed(now));
            }
        }
        self.sleep_records(store, server, &plan.sleep)?;
        let now = self.plan_on(store, server, None, title, update)?;
        if let Some(now) = unconfirmed_since(plan, now) {
            return Ok(Slept::Unconfirmed(now));
        }
        let (client, _) = self.inner.current(server).ok_or(RexError::Unreachable)?;
        self.inner.lock().stopping.insert(server.to_owned());
        log::info!("Rex {server}: {doing} ({} agent(s))", plan.sleep.len());
        match client.call("server.stop", serde_json::json!({})) {
            Ok(_) => {
                drop(client);
                self.inner.forget_server(server);
                Ok(Slept::Done)
            }
            Err(e) => {
                self.inner.lock().stopping.remove(server);
                Err(e)
            }
        }
    }

    /// Sleep project `panes` (one tab's pane keys) on `server` as `plan` says: its records sleep
    /// as [`RexHub::sleep_server`]'s do, then — unless planning again
    /// ([`RexHub::plan_project_sleep`]) finds a loss `plan` didn't list — each pane's session is
    /// destroyed. The records stay, asleep, for their rows to wake.
    pub fn sleep_project(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        panes: &[String],
        plan: &SleepPlan,
        title: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Slept, RexError> {
        self.sleep_records(store, server, &plan.sleep)?;
        let now = self.plan_project_sleep(store, server, panes, title)?;
        if let Some(now) = unconfirmed_since(plan, now) {
            return Ok(Slept::Unconfirmed(now));
        }
        for key in panes {
            // A session no longer listed (a stopped server) has nothing to end; its stale mapping
            // is dropped without reaching for the server. A restored one is listed but reads as
            // gone; it holds only bare shells, and ends with the project.
            if self.session_alive(key) || self.is_restored(key) {
                self.destroy(key)?;
            } else {
                self.inner.forget(key);
            }
        }
        log::info!(
            "Rex {server}: project slept ({} agent(s), {} pane(s))",
            plan.sleep.len(),
            panes.len()
        );
        Ok(Slept::Done)
    }

    /// Put records `ids` on `server` to sleep, one at a time under its pane's hold: its window
    /// closed, stored asleep — so a sleep cut short anywhere leaves every record matching Rex.
    fn sleep_records(
        &self,
        store: &Mutex<AgentStore>,
        server: &str,
        ids: &[String],
    ) -> Result<(), RexError> {
        for id in ids {
            let Some(project) = lock(store).project_of_record(id).filter(|p| {
                self.inner
                    .lock()
                    .store
                    .get(p)
                    .is_some_and(|r| r.server == server)
            }) else {
                continue;
            };
            let deadline = Instant::now() + OPEN_BUDGET;
            let _held = self.inner.hold_pane(&project, Some(deadline))?;
            let before = lock(store).records(&project);
            let mut after = before.clone();
            let Some(r) = after
                .iter_mut()
                .find(|r| r.id == *id && r.state == RecordState::Live)
            else {
                continue;
            };
            let session = self
                .inner
                .lock()
                .store
                .get(&project)
                .map(|m| m.session_id.clone());
            if let (Some(sid), Some(w)) = (session, r.window_id.as_deref()) {
                self.close_window_until(server, &sid, w, deadline)?;
            }
            r.window_id = None;
            r.block_id = None;
            r.state = RecordState::Asleep;
            lock(store).merge(&before, after);
        }
        Ok(())
    }
}

/// A block's status by its id ([`RexHub::block_status`]).
type StatusOf<'a> = &'a dyn Fn(&str) -> Option<BlockStatus>;

/// What sleeping tab `tab`'s `records` does, in list order: each live resumable one sleeps (its
/// id onto `sleep`) and each live unresumable one is lost ([`LossKind::Agent`] onto `lose`). With
/// `interrupt` (a block's status, for an update), a sleeping one whose block is working, blocked
/// or running background work is also named, as [`LossKind::Interrupted`].
fn plan_records(
    tab: &str,
    records: &[AgentRecord],
    groups: &[String],
    interrupt: Option<StatusOf>,
    sleep: &mut Vec<String>,
    lose: &mut Vec<LossItem>,
) {
    for r in agents::in_list_order(records, groups) {
        let name = || format!("{tab} · {}", r.name);
        match (r.state, &r.resume) {
            (RecordState::Live, Some(_)) => {
                let mid_turn = interrupt
                    .zip(r.block_id.as_deref())
                    .and_then(|(status, b)| status(b))
                    .is_some_and(|s| {
                        matches!(s.state, AgentState::Working | AgentState::Blocked)
                            || s.background.is_some()
                    });
                if mid_turn {
                    lose.push(LossItem {
                        kind: LossKind::Interrupted,
                        name: name(),
                    });
                }
                sleep.push(r.id);
            }
            (RecordState::Live, None) => lose.push(LossItem {
                kind: LossKind::Agent,
                name: name(),
            }),
            _ => {}
        }
    }
}

/// How an update that didn't finish ended, by where it left the old server.
#[derive(Debug, PartialEq)]
pub enum StopFailed {
    /// Before `server.stop` took: the old server still runs, and its agents may be asleep.
    NotStopped(RexError),
    /// The old server outlived the wait for it to stop; nothing started.
    StillStopping,
    /// The old server stopped, but Rex.app's didn't start or connect.
    NotStarted(RexError),
}

impl StopFailed {
    /// Whether the old server still runs, so what the update let go can go back on it.
    pub fn old_server_up(&self) -> bool {
        matches!(self, StopFailed::NotStopped(_))
    }
}

impl std::fmt::Display for StopFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StopFailed::NotStopped(e) | StopFailed::NotStarted(e) => e.fmt(f),
            StopFailed::StillStopping => f.write_str(
                "the old server hasn't stopped yet; open a Rex tab to start it once it has",
            ),
        }
    }
}

/// `now` when it loses something `planned` didn't list (a window opened since), else `None`.
fn unconfirmed_since(planned: &SleepPlan, now: SleepPlan) -> Option<SleepPlan> {
    let listed: Vec<String> = planned.lose.iter().map(|l| l.name.clone()).collect();
    (!now.unconfirmed(&listed).is_empty()).then_some(now)
}

/// Number `records`' positions in list order ([`agents::in_list_order`]), `groups` the project's.
fn renumber(records: &mut [AgentRecord], groups: &[String]) {
    let order = agents::in_list_order(records, groups);
    for r in records.iter_mut() {
        if let Some(p) = order.iter().position(|o| o.id == r.id) {
            r.position = p as u32;
        }
    }
}

/// Settle which of `records` (one project's) a pane shows and which is selected — at most one:
/// `want`, else the selected one while it is live, else its nearest live neighbour in list order,
/// else the first live one. The one shown becomes the selected one, except that with
/// `keep_asleep_choice` (an open) an asleep selected record stays selected while its neighbour
/// shows, since an open never wakes it. With nothing live the choice stays, unless it closed. The
/// one decider for both an open and every [`AgentOp`].
pub(super) fn settle(
    records: &mut [AgentRecord],
    want: Option<usize>,
    keep_asleep_choice: bool,
) -> Option<usize> {
    let live = |r: &AgentRecord| r.state == RecordState::Live;
    let mut order: Vec<usize> = (0..records.len()).collect();
    order.sort_by_key(|&i| records[i].position);
    let chosen = records.iter().position(|r| r.selected);
    let shown = want.or_else(|| match chosen {
        Some(c) if live(&records[c]) => Some(c),
        Some(c) => {
            let at = order.iter().position(|&i| i == c)?;
            let flags: Vec<bool> = order.iter().map(|&i| live(&records[i])).collect();
            shell_core::pick_live_neighbour(at, &flags).map(|k| order[k])
        }
        None => order.iter().copied().find(|&i| live(&records[i])),
    });
    let keep = keep_asleep_choice
        && want.is_none()
        && chosen.is_some_and(|c| records[c].state == RecordState::Asleep);
    for (j, r) in records.iter_mut().enumerate() {
        match shown {
            Some(i) if !keep => r.selected = j == i,
            _ if r.state == RecordState::Closed => r.selected = false,
            _ => {}
        }
    }
    shown
}

/// The agent tab list of project tab `tab_id`, as `warden:agents` carries it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentListDto {
    pub tab_id: String,
    /// Every tab not closed, in list order.
    pub rows: Vec<AgentRowDto>,
    /// The project's groups, empty ones too, in list order.
    pub groups: Vec<AgentGroupDto>,
    /// The closed fold, most recently closed first.
    pub closed: Vec<ClosedAgentDto>,
    /// The All Agents list's project groups holding a row, in list order; empty in a project's.
    pub projects: Vec<AllAgentsGroupDto>,
    /// This is the All Agents list, empty or not.
    pub all_agents: bool,
}

/// A project's group in the All Agents list.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllAgentsGroupDto {
    pub project: String,
    pub title: String,
    pub colour: String,
    /// A row in it needs you.
    pub amber: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRowDto {
    pub id: String,
    pub name: String,
    /// `name` is the user's, shown in place of the topic ([`AgentRecord::renamed`]).
    pub renamed: bool,
    pub group: Option<String>,
    /// The tab it was forked from, as the list nests it ([`agents::parent_of`]).
    pub parent: Option<String>,
    /// How many parents up it sits from a top-level tab ([`agents::depth_of`]).
    pub depth: u32,
    /// How many rows nest under it.
    pub forks: u32,
    /// Its forks are folded away.
    pub folded: bool,
    /// Under a folded tab.
    pub hidden: bool,
    /// Asleep with nothing awake under it: the list shows it in the Asleep group, not its own
    /// place.
    pub asleep_group: bool,
    /// Awake with its prompt cache gone cold, and nothing under it warm or working: the list
    /// shows it in the Cold Cache group, not its own place. The page pulls the list again when a
    /// row's `cache` passes, so the row moves then.
    pub cold_group: bool,
    /// In a project's list: folded, with a row under it needing you. In the All Agents list: it
    /// needs you itself, or a row folded under it does.
    pub amber: bool,
    /// `working`, `blocked`, `done`, `error`, `idle` or `asleep`.
    pub state: &'static str,
    /// What a `blocked` row waits on: `permission`, `question` or `auth`.
    pub blocked_kind: Option<&'static str>,
    /// The program's status message, else its terminal title.
    pub context: Option<String>,
    /// The summary block's rows for a live tab: the user's latest prompt and any short reply
    /// typed since it, the program's status message (its current step), the agent's latest
    /// reply, the conversation's topic, the threads the session has covered, and what the agent
    /// waits on the user for — only while it isn't working, so a turn under way never shows the
    /// last turn's question.
    pub asked: Option<String>,
    pub answered: Option<String>,
    pub doing: Option<String>,
    pub said: Option<String>,
    pub topic: Option<String>,
    pub story: Option<String>,
    pub needs: Option<String>,
    /// The background work still running as the agent's last turn ended ("2 shells · 1
    /// agent"), while it isn't working.
    pub background: Option<String>,
    /// When the conversation's prompt cache goes cold, in epoch seconds, while it isn't
    /// working.
    pub cache: Option<u64>,
    pub selected: bool,
    pub can_sleep: bool,
    /// Why a live tab can't sleep.
    pub sleep_reason: Option<String>,
    pub can_fork: bool,
    /// Why the tab can't fork ([`refusal`] of [`AgentOp::Fork`]).
    pub fork_reason: Option<String>,
    /// The stamp of a finish not yet seen ([`attention::unseen`]): what `agent_seen` sends back
    /// once the row is on screen.
    pub unseen: Option<String>,
    /// The project tab it belongs to, in the All Agents list; `None` in a project's.
    pub project: Option<String>,
    /// Its record id in that project, which the row's ops name, in the All Agents list (where
    /// `id` is the pane key); `None` in a project's.
    pub record: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGroupDto {
    pub name: String,
    pub folded: bool,
    pub amber: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosedAgentDto {
    pub id: String,
    pub name: String,
    pub closed_at: u64,
}

/// A step through an agent tab list, as the menu's Previous / Next and Move Up / Down take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Prev,
    Next,
}

/// The rows `list` shows: every row but those inside a folded group or under a folded tab.
fn visible_rows(list: &AgentListDto) -> Vec<&AgentRowDto> {
    let folded = |g: &Option<String>| {
        g.as_ref()
            .is_some_and(|g| list.groups.iter().any(|x| x.name == *g && x.folded))
    };
    list.rows
        .iter()
        .filter(|r| !r.hidden && !folded(&r.group))
        .collect()
}

/// The record id of the shown live row before or after the selected one, wrapping at the ends,
/// as Next / Previous Tab do: an asleep row is skipped, as the sidebar's cycle skips a cold tab,
/// since selecting it would wake it. `None` with fewer than two such rows or none selected.
pub fn agent_step(list: &AgentListDto, step: Step) -> Option<String> {
    let rows: Vec<_> = visible_rows(list)
        .into_iter()
        .filter(|r| r.selected || r.state != "asleep")
        .collect();
    if rows.len() < 2 {
        return None;
    }
    let at = rows.iter().position(|r| r.selected)?;
    let to = match step {
        Step::Next => (at + 1) % rows.len(),
        Step::Prev => (at + rows.len() - 1) % rows.len(),
    };
    Some(rows[to].id.clone())
}

/// The selected row moved one place among its siblings, with its forks, as
/// [`agents::Place::Sibling`] takes it: `(record id, index among its other siblings)`. Its
/// siblings are its source's other forks, or for a top-level tab its group's other top-level
/// tabs; a sibling the list shows apart from it (in or out of the Asleep or Cold Cache group)
/// is stepped over. `None` at their edge (leaving them is a drag), or with nothing selected.
pub fn agent_move(list: &AgentListDto, step: Step) -> Option<(String, usize)> {
    let sel = list.rows.iter().find(|r| r.selected)?;
    let members: Vec<&AgentRowDto> = list
        .rows
        .iter()
        .filter(|r| r.parent == sel.parent && (sel.parent.is_some() || r.group == sel.group))
        .collect();
    let at = members.iter().position(|r| r.id == sel.id)?;
    // Past the next sibling the list shows beside it: one in the Asleep or Cold Cache group sits
    // elsewhere.
    let place = |r: &AgentRowDto| (r.asleep_group, r.cold_group);
    let beside = |j: &usize| place(members[*j]) == place(sel);
    let to = match step {
        Step::Prev => (0..at).rev().find(beside)?,
        Step::Next => (at + 1..members.len()).find(beside)?,
    };
    Some((sel.id.clone(), to))
}

/// Project `tab_id`'s list from `store`, a live row's state and context from `status` (the hub's
/// [`RexHub::block_status`]), and a group amber when a row in it needs you
/// ([`attention::needs_you`]).
pub fn agent_list(
    tab_id: &str,
    store: &AgentStore,
    attention: &Attention,
    status: impl Fn(&str) -> Option<BlockStatus>,
) -> AgentListDto {
    agent_list_at(tab_id, store, attention, status, unix_now())
}

/// [`agent_list`] as it stands at `now`, in Unix seconds: a cache expiring at or before it is
/// cold.
fn agent_list_at(
    tab_id: &str,
    store: &AgentStore,
    attention: &Attention,
    status: impl Fn(&str) -> Option<BlockStatus>,
    now: u64,
) -> AgentListDto {
    let (records, mut rows, groups) = agent_rows(tab_id, store, attention, status);
    nest(&mut rows, now);
    let mut closed: Vec<&AgentRecord> = records
        .iter()
        .filter(|r| r.state == RecordState::Closed)
        .collect();
    closed.sort_by_key(|r| std::cmp::Reverse(r.closed_at));
    AgentListDto {
        tab_id: tab_id.to_owned(),
        rows,
        groups,
        closed: closed
            .into_iter()
            .map(|r| ClosedAgentDto {
                id: r.id.clone(),
                name: r.name.clone(),
                closed_at: r.closed_at.unwrap_or(0),
            })
            .collect(),
        projects: Vec::new(),
        all_agents: false,
    }
}

/// Project `tab_id`'s records in list order, a row for each not closed with `amber` its own need
/// ([`attention::needs_you`]) and its place for [`nest`] still to fill, and every group of the
/// project's, empty ones too.
pub(super) fn agent_rows(
    tab_id: &str,
    store: &AgentStore,
    attention: &Attention,
    status: impl Fn(&str) -> Option<BlockStatus>,
) -> (Vec<AgentRecord>, Vec<AgentRowDto>, Vec<AgentGroupDto>) {
    let stored = store.groups(tab_id);
    let records = agents::in_list_order(&store.records(tab_id), &stored);
    let folded = store.folded(tab_id);
    let mut rows = Vec::new();
    let mut groups: Vec<AgentGroupDto> = stored
        .into_iter()
        .map(|name| AgentGroupDto {
            folded: folded.contains(&name),
            name,
            amber: false,
        })
        .collect();
    for r in records.iter().filter(|r| r.state != RecordState::Closed) {
        let live = r.state == RecordState::Live;
        let st = r.block_id.as_deref().filter(|_| live).and_then(&status);
        let state = match (&r.state, st.as_ref().map(|s| s.state)) {
            (RecordState::Live, Some(AgentState::Working)) => "working",
            (RecordState::Live, Some(AgentState::Blocked)) => "blocked",
            (RecordState::Live, Some(AgentState::Done)) => "done",
            (RecordState::Live, Some(AgentState::Error)) => "error",
            (RecordState::Live, _) => "idle",
            _ => "asleep",
        };
        let (needs_you, unseen) = match (r.block_id.as_deref(), st.as_ref()) {
            (Some(block), Some(s)) if live && !attention.is_dismissed(block) => {
                let (at, seen) = (s.at.as_deref(), r.seen.as_deref());
                (
                    attention::needs_you(s.state, at, seen),
                    attention::unseen(s.state, at, seen),
                )
            }
            _ => (false, None),
        };
        if let Some(group) = groups
            .iter_mut()
            .find(|x| r.group.as_ref() == Some(&x.name))
        {
            group.amber |= needs_you;
        }
        let fork_reason = refusal(&AgentOp::Fork(r.id.clone()), std::slice::from_ref(r));
        let st = st.unwrap_or(BlockStatus {
            state: AgentState::Idle,
            kind: None,
            msg: None,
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
            at: None,
        });
        rows.push(AgentRowDto {
            id: r.id.clone(),
            name: r.name.clone(),
            renamed: r.renamed,
            group: r.group.clone(),
            parent: agents::parent_of(&records, r),
            depth: agents::depth_of(&records, r),
            forks: 0,
            folded: r.folded,
            hidden: false,
            asleep_group: false,
            cold_group: false,
            amber: needs_you,
            state,
            blocked_kind: st.kind.filter(|_| state == "blocked").map(|k| match k {
                BlockedKind::Permission => "permission",
                BlockedKind::Question => "question",
                BlockedKind::Auth => "auth",
            }),
            context: st.msg.clone().or(st.title),
            asked: st.asked,
            answered: st.answered,
            doing: st.msg,
            said: st.said,
            topic: st.topic,
            story: st.story,
            needs: st.needs.filter(|_| state != "working"),
            background: st.background.filter(|_| state != "working"),
            cache: st
                .cache
                .and_then(|c| c.trim().parse().ok())
                .filter(|_| state != "working"),
            selected: r.selected,
            can_sleep: live && r.resume.is_some(),
            sleep_reason: (live && r.resume.is_none()).then(|| NO_RESUME.to_owned()),
            can_fork: fork_reason.is_none(),
            fork_reason: fork_reason.map(str::to_owned),
            unseen,
            project: None,
            record: None,
        });
    }
    (records, rows, groups)
}

/// Fill each of `rows`' (depth first, `amber` its own need) place as it stands at `now`, in Unix
/// seconds: its forks, fold and hiding, `amber` when folded over a row needing you, and whether
/// it shows in the Asleep or Cold Cache group. A cache expiring at or before `now` is cold.
pub(super) fn nest(rows: &mut [AgentRowDto], now: u64) {
    // A row's forks are the rows after it deeper than it.
    let needs: Vec<bool> = rows.iter().map(|r| r.amber).collect();
    let asleep: Vec<bool> = rows.iter().map(|r| r.state == "asleep").collect();
    // `cache` is only set while the agent isn't working, so a working row is never cold.
    let cold: Vec<bool> = rows
        .iter()
        .map(|r| r.state != "asleep" && r.cache.is_some_and(|c| c <= now))
        .collect();
    for i in 0..rows.len() {
        let end = (i + 1..rows.len())
            .find(|&j| rows[j].depth <= rows[i].depth)
            .unwrap_or(rows.len());
        let r = &mut rows[i];
        r.asleep_group = asleep[i..end].iter().all(|&a| a);
        r.cold_group = cold[i] && (i..end).all(|j| cold[j] || asleep[j]);
        r.forks = (end - i - 1) as u32;
        r.folded &= r.forks > 0;
        r.amber = r.folded && needs[i + 1..end].contains(&true);
        if r.folded {
            rows[i + 1..end].iter_mut().for_each(|k| k.hidden = true);
        }
    }
}

/// Send project `tab_id`'s list (`warden:agents`) to every window. The list is the same in any
/// window holding the tab, and a window without it ignores it, so it goes unaddressed. The All
/// Agents list, which shows the project's awake agents too, follows
/// ([`super::all_agents::emit_all_agents`]).
pub fn emit_agents(app: &AppHandle, tab_id: &str) {
    if let Some(dto) = current_list(app, tab_id) {
        let _ = app.emit("warden:agents", dto);
    }
    super::all_agents::emit_all_agents(app);
    crate::sync_agent_menu(app);
}

/// What the agent tab menu items can do for tab `tab_id`: `(sleep_why, reopen)`. `sleep_why` is
/// why its selected agent tab can't sleep ([`sleep_refusal`]), `None` when it can; `reopen`, that
/// it has a closed agent tab to reopen.
pub fn menu_actions(app: &AppHandle, tab_id: &str) -> (Option<&'static str>, bool) {
    let Some(store) = app.try_state::<Mutex<AgentStore>>() else {
        return (Some(NO_AGENT_SELECTED), false);
    };
    let records = lock(&store).records(tab_id);
    let reopen = records.iter().any(|r| r.state == RecordState::Closed);
    (sleep_refusal(&records), reopen)
}

/// Why Sleep Agent is unavailable to `records`: none selected, the selected one already
/// asleep, or one that never reported its resume command ([`refusal`]'s [`NO_RESUME`]).
pub fn sleep_refusal(records: &[AgentRecord]) -> Option<&'static str> {
    let Some(r) = records
        .iter()
        .find(|r| r.selected && r.state != RecordState::Closed)
    else {
        return Some(NO_AGENT_SELECTED);
    };
    if r.state == RecordState::Asleep {
        return Some(ALREADY_ASLEEP);
    }
    refusal(&AgentOp::Sleep(r.id.clone()), records)
}

/// Sleep Agent's reason with no agent tab selected.
pub const NO_AGENT_SELECTED: &str = "no agent selected";
/// Sleep Agent's reason when the selected agent tab is asleep.
pub const ALREADY_ASLEEP: &str = "this agent is asleep";

/// Project `tab_id`'s list as it stands: what `warden:agents` carries, and what the chrome pulls
/// (`agents_init`) for a tab it has no list for yet.
pub fn current_list(app: &AppHandle, tab_id: &str) -> Option<AgentListDto> {
    let store = app.try_state::<Mutex<AgentStore>>()?;
    let hub = app.try_state::<RexHub>()?;
    let attention = app.try_state::<Mutex<Attention>>()?;
    let dto = agent_list(tab_id, &lock(&store), &lock(&attention), |b| {
        hub.block_status(b)
    });
    Some(dto)
}

/// Sleep Rex server `server` from window `label` (main thread). A worker plans it
/// ([`RexHub::plan_server_sleep`], which reads Rex). With a loss not among `accepted` (the names
/// the user confirmed), nothing happens yet: window `label` is asked to confirm
/// (`warden:sleep-confirm`, every loss by name) and answers with this again. Otherwise
/// every pane on the server lets go of its surface ([`let_go`]) and a worker sleeps the server
/// ([`RexHub::sleep_server`]). A failure goes to `label`'s error banner; after the sleep the
/// server's agent lists and presence repaint. Refused while an update is under way on `server`.
pub fn sleep_server(
    app: &AppHandle,
    label: &str,
    server: &str,
    accepted: &[String],
) -> Result<(), String> {
    stop_flow(app, label, server, accepted, AfterStop::Stay)
}

/// Update Rex server `server` to Rex.app's newer one from window `label` (main thread): Sleep
/// Server's flow, planned as [`RexHub::plan_server_update`] and confirming as an update
/// ([`Asleep::Update`]), with [`RexHub::update_server`] in place of the sleep — then each tab let
/// go loads again in its window, leaving every window's active tab as it is, and each agent the
/// update slept wakes. Refused while an update is under way on `server` ([`UpdateRun`]).
pub fn update_server(
    app: &AppHandle,
    label: &str,
    server: &str,
    accepted: &[String],
) -> Result<(), String> {
    stop_flow(app, label, server, accepted, AfterStop::Update)
}

/// What follows a server's stop: nothing (Sleep Server), or Rex.app's server starting and the
/// slept agents waking (Update Rex Server).
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterStop {
    Stay,
    Update,
}

impl AfterStop {
    fn confirm<'a>(self, server: &'a str) -> Asleep<'a> {
        match self {
            AfterStop::Stay => Asleep::Server(server),
            AfterStop::Update => Asleep::Update(server),
        }
    }

    fn failed(self, server: &str, e: impl std::fmt::Display) -> String {
        match self {
            AfterStop::Stay => format!("couldn't sleep Rex server {server}: {e}"),
            AfterStop::Update => format!("couldn't update Rex server {server}: {e}"),
        }
    }
}

/// An update under way on `server`, marked on the hub ([`RexHub::begin_update`]) from the click
/// until its flow ends on any path, its wakes included ([`WakeBatch`]): dropping it clears the
/// mark and re-syncs the server menu.
struct UpdateRun {
    app: AppHandle,
    server: String,
}

impl UpdateRun {
    /// Mark an update under way on `server` (main thread); `Err` while one already is.
    fn begin(app: &AppHandle, server: &str) -> Result<Self, String> {
        let hub = app.try_state::<RexHub>().ok_or("Rex isn't available")?;
        if !hub.begin_update(server) {
            return Err(format!("Rex server {server}: {UPDATING}"));
        }
        let run = UpdateRun {
            app: app.clone(),
            server: server.to_owned(),
        };
        crate::sync_server_menu(app);
        Ok(run)
    }
}

impl Drop for UpdateRun {
    fn drop(&mut self) {
        if let Some(hub) = self.app.try_state::<RexHub>() {
            hub.end_update(&self.server);
        }
        let main = self.app.clone();
        let _ = self
            .app
            .run_on_main_thread(move || crate::sync_server_menu(&main));
    }
}

/// An update under way: the builds it goes `(from, to)`, the `(window, tab)` pairs loaded before
/// it, each window whose active tab was one of them, and the agent each project of the plan
/// showed selected.
struct Update {
    builds: (super::server::ServerBuild, super::server::ServerBuild),
    reload: Vec<(String, String)>,
    active: Vec<WasActive>,
    selected: Vec<String>,
    _run: UpdateRun,
}

/// A window whose active tab an update let go: `tab`, and `leaned`, the tab active once it had
/// gone ([`Registry::unload`](crate::registry::Registry::unload)'s neighbour). `tab` shows again
/// only while `leaned` is still active, so a tab the user picked meanwhile stays.
struct WasActive {
    window: String,
    tab: String,
    leaned: Option<String>,
}

/// [`sleep_server`] or [`update_server`], as `after` says.
fn stop_flow(
    app: &AppHandle,
    label: &str,
    server: &str,
    accepted: &[String],
    after: AfterStop,
) -> Result<(), String> {
    let hub = app.try_state::<RexHub>().ok_or("Rex isn't available")?;
    let run = match after {
        AfterStop::Stay if hub.is_updating(server) => {
            return Err(format!("Rex server {server}: {UPDATING}"))
        }
        AfterStop::Stay => None,
        AfterStop::Update => Some(UpdateRun::begin(app, server)?),
    };
    let builds = match after {
        AfterStop::Stay => hub.stoppable(server).map(|()| None).map_err(str::to_owned),
        AfterStop::Update => hub.update_status(server).map(Some),
    }
    .map_err(|why| format!("Rex server {server}: {why}"))?;
    let titles: std::collections::HashMap<String, String> = {
        let st = app.state::<ManagerState>();
        let m = st.lock();
        m.windows
            .values()
            .flat_map(|ws| {
                ws.registry
                    .rex_tabs()
                    .into_iter()
                    .filter_map(|(id, _)| Some((id.clone(), ws.registry.tab_title(&id)?)))
            })
            .collect()
    };
    let (app, label, server) = (app.clone(), label.to_owned(), server.to_owned());
    let accepted = accepted.to_vec();
    worker("warden-server-sleep", move || {
        let planned = match (
            app.try_state::<RexHub>(),
            app.try_state::<Mutex<AgentStore>>(),
        ) {
            (Some(hub), Some(store)) => {
                let title = |k: &str| titles.get(k).cloned();
                match after {
                    AfterStop::Stay => hub.plan_server_sleep(&store, &server, &title),
                    AfterStop::Update => hub.plan_server_update(&store, &server, &title),
                }
            }
            _ => Err(RexError::Unreachable),
        };
        let main = app.clone();
        let _ = app.run_on_main_thread(move || match planned {
            Err(e) => fail(&main, &label, &after.failed(&server, e)),
            Ok(plan) if !plan.unconfirmed(&accepted).is_empty() => {
                confirm(&main, &label, after.confirm(&server), &plan)
            }
            Ok(plan) => {
                let mut update = builds.zip(run).map(|(builds, run)| {
                    let reload = loaded_on(&main, &server);
                    let active = active_among(&main, &reload);
                    let selected = main
                        .try_state::<Mutex<AgentStore>>()
                        .map(|s| selected_among(&lock(&s), &plan.sleep))
                        .unwrap_or_default();
                    Update {
                        builds,
                        reload,
                        active,
                        selected,
                        _run: run,
                    }
                });
                let projects = let_go(&main, |_, s| s == server);
                if let Some(u) = update.as_mut() {
                    lean_after_let_go(&main, &mut u.active);
                }
                stop_server(&main, label, server, plan, titles, projects, update);
            }
        });
    })
}

/// Sleep project tab `tab_id` of window `label` (main thread): Sleep Server's flow narrowed to
/// one tab — plan on a worker ([`RexHub::plan_project_sleep`]); a loss not among `accepted` asks
/// `label` to confirm and nothing happens yet; otherwise the tab lets go of its surfaces in every
/// window ([`let_go`]) and a worker sleeps it ([`RexHub::sleep_project`]), then its list and dot
/// repaint (the ghost, while it holds asleep agents). A failure goes to `label`'s error banner.
/// Refused while an update is under way on its server.
pub fn sleep_project(
    app: &AppHandle,
    label: &str,
    tab_id: &str,
    accepted: &[String],
) -> Result<(), String> {
    let (server, panes, title) = {
        let st = app.state::<ManagerState>();
        let m = st.lock();
        let reg = &m.windows.get(label).ok_or(NO_AGENT)?.registry;
        let title = reg.tab_title(tab_id).unwrap_or_else(|| tab_id.to_owned());
        match reg.end_target(tab_id, crate::registry::EndSession::Suspend) {
            Some(crate::registry::EndTarget::RexSleep { server, panes }) => (server, panes, title),
            _ => return Err("that tab isn't on a Rex server".into()),
        }
    };
    if app
        .try_state::<RexHub>()
        .is_some_and(|h| h.is_updating(&server))
    {
        return Err(format!("Rex server {server}: {UPDATING}"));
    }
    let (app, label, tab_id) = (app.clone(), label.to_owned(), tab_id.to_owned());
    let accepted = accepted.to_vec();
    worker("warden-project-sleep", move || {
        let named = |k: &str| (k == tab_id).then(|| title.clone());
        let planned = match (
            app.try_state::<RexHub>(),
            app.try_state::<Mutex<AgentStore>>(),
        ) {
            (Some(hub), Some(store)) => hub.plan_project_sleep(&store, &server, &panes, &named),
            _ => Err(RexError::Unreachable),
        };
        let main = app.clone();
        let _ = app.run_on_main_thread(move || {
            let what = Asleep::Project {
                tab_id: &tab_id,
                title: &title,
            };
            match planned {
                Err(e) => fail(&main, &label, &format!("couldn't sleep {title}: {e}")),
                Ok(plan) if !plan.unconfirmed(&accepted).is_empty() => {
                    confirm(&main, &label, what, &plan)
                }
                Ok(plan) => {
                    let_go(&main, |id, _| id == tab_id);
                    end_project(&main, label, tab_id, title, server, panes, plan);
                }
            }
        });
    })
}

/// Sleep project `tab_id` as `plan` says on a worker, then repaint its list, its presence and the
/// agent menu (main thread). A failure goes to window `label`'s banner; a loss found just before
/// its sessions end asks `label` to confirm again.
fn end_project(
    app: &AppHandle,
    label: String,
    tab_id: String,
    title: String,
    server: String,
    panes: Vec<String>,
    plan: SleepPlan,
) {
    let started = worker("warden-project-end", {
        let (app, label) = (app.clone(), label.clone());
        move || {
            let named = |k: &str| (k == tab_id).then(|| title.clone());
            let result = match (
                app.try_state::<RexHub>(),
                app.try_state::<Mutex<AgentStore>>(),
            ) {
                (Some(hub), Some(store)) => {
                    hub.sleep_project(&store, &server, &panes, &plan, &named)
                }
                _ => Err(RexError::Unreachable),
            };
            let main = app.clone();
            let _ = app.run_on_main_thread(move || {
                match result {
                    Ok(Slept::Done) => {}
                    Ok(Slept::Unconfirmed(now)) => confirm(
                        &main,
                        &label,
                        Asleep::Project {
                            tab_id: &tab_id,
                            title: &title,
                        },
                        &now,
                    ),
                    Err(e) => fail(&main, &label, &format!("couldn't sleep {title}: {e}")),
                }
                emit_agents(&main, &tab_id);
                super::spawn::hub_changed(&main, Some(&server));
                crate::sync_agent_menu(&main);
                crate::probe::bump_tab_await(&label, &tab_id, crate::probe::Await::Down);
            });
        }
    });
    if let Err(e) = started {
        fail(app, &label, &e);
    }
}

/// The plain tabs whose `suspend` a window's sleep is running, which still read as running until
/// it ends: sleeping the window again leaves them be.
static SUSPENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Window `label`'s title and what sleeping every project in it would do (locks `ManagerState`).
/// `None` for a label with no window. A Rex tab runs while a session of its does
/// ([`RexHub::tab_alive`]), a plain one while its terminal stands in any window or its probe
/// reads a session.
pub fn window_sleep_of(app: &AppHandle, label: &str) -> Option<(String, WindowSleep)> {
    let st = app.state::<ManagerState>();
    let hub = app.try_state::<RexHub>();
    let suspending = lock(&SUSPENDING).clone();
    let m = st.lock();
    let ws = m.windows.get(label)?;
    let presence = m.presence_cache.snapshot(label);
    let rex: std::collections::HashSet<String> =
        ws.registry.rex_tabs().into_iter().map(|t| t.0).collect();
    let running = |id: &str| match rex.contains(id) {
        true => hub.as_ref().is_some_and(|h| h.tab_alive(id)),
        false => {
            !suspending.iter().any(|s| s == id)
                && (presence.get(id) == Some(&crate::probe::Presence::Present)
                    || m.windows.values().any(|w| w.registry.tab_live(id)))
        }
    };
    Some((ws.title.clone(), ws.registry.window_sleep(&running)))
}

/// Why sleeping every project of a window can't start: nothing in it to sleep, or an update under
/// way on a server it would sleep on.
pub fn window_sleep_why(app: &AppHandle, what: &WindowSleep) -> Option<&'static str> {
    let hub = app.try_state::<RexHub>();
    let updating = |t: &RexTab| hub.as_ref().is_some_and(|h| h.is_updating(&t.server));
    what.why()
        .or_else(|| what.rex.iter().any(updating).then_some(UPDATING))
}

/// One project of a window's sleep, planned.
struct TabSleep {
    tab: RexTab,
    plan: SleepPlan,
}

/// A project that couldn't sleep, and why.
type TabFailure = (RexTab, RexError);

/// Plan each of `tabs` with `plan`, keeping the ones that fail apart so the rest still sleep. A
/// server that didn't answer for one tab isn't asked about its others: each could wait out a
/// timeout.
fn plan_tabs(
    tabs: &[RexTab],
    plan: impl Fn(&RexTab) -> Result<SleepPlan, RexError>,
) -> (Vec<TabSleep>, Vec<TabFailure>) {
    let mut planned = Vec::new();
    let mut failed: Vec<TabFailure> = Vec::new();
    for tab in tabs {
        let down = failed.iter().find(|(t, e)| {
            let silent = matches!(
                e,
                RexError::Unreachable | RexError::Closed(_) | RexError::Timeout
            );
            t.server == tab.server && silent
        });
        let got = match down {
            Some((_, e)) => Err(e.clone()),
            None => plan(tab),
        };
        match got {
            Ok(plan) => planned.push(TabSleep {
                tab: tab.clone(),
                plan,
            }),
            Err(e) => failed.push((tab.clone(), e)),
        }
    }
    (planned, failed)
}

/// Sleep each planned project with `sleep`, whatever happens to the others: the plans to confirm
/// again, for losses found just before their sessions ended, and the failures.
fn sleep_tabs(
    planned: &[TabSleep],
    sleep: impl Fn(&TabSleep) -> Result<Slept, RexError>,
) -> (Vec<SleepPlan>, Vec<TabFailure>) {
    let (mut again, mut failed) = (Vec::new(), Vec::new());
    for t in planned {
        match sleep(t) {
            Ok(Slept::Done) => {}
            Ok(Slept::Unconfirmed(now)) => again.push(now),
            Err(e) => failed.push((t.tab.clone(), e)),
        }
    }
    (again, failed)
}

/// The error bar's line for the projects that couldn't sleep, those sharing a server and a reason
/// together. `None` when all did.
fn window_failures_message(failed: &[TabFailure]) -> Option<String> {
    let mut by: Vec<(String, Vec<&str>)> = Vec::new();
    for (tab, e) in failed {
        let why = format!("on Rex server {}: {e}", tab.server);
        match by.iter_mut().find(|(w, _)| *w == why) {
            Some((_, titles)) => titles.push(&tab.title),
            None => by.push((why, vec![&tab.title])),
        }
    }
    let lines: Vec<String> = by
        .iter()
        .map(|(why, titles)| format!("couldn't sleep {} {why}", titles.join(", ")))
        .collect();
    (!lines.is_empty()).then(|| lines.join(". "))
}

/// The one plan `plans` (a window's, one per project) make together.
fn window_plan<'a>(plans: impl IntoIterator<Item = &'a SleepPlan>) -> SleepPlan {
    let mut all = SleepPlan::default();
    for p in plans {
        all.sleep.extend(p.sleep.iter().cloned());
        all.lose.extend(p.lose.iter().cloned());
    }
    all
}

/// Whether a window's sleep must ask: `plan` loses something, or a tab of `stays` keeps running,
/// that isn't among `accepted`.
fn window_unconfirmed(plan: &SleepPlan, stays: &[String], accepted: &[String]) -> bool {
    !plan.unconfirmed(accepted).is_empty() || stays.iter().any(|t| !accepted.contains(t))
}

/// Sleep every running project in window `label` (main thread), those out in a pop-out included:
/// [`sleep_project`]'s flow over each of its Rex tabs, and each running plain tab's `suspend`.
/// Every project is planned before anything sleeps, and one confirm lists every loss and every
/// tab that keeps running, unless all are among `accepted`. A project that can't be planned or
/// slept is named in the error bar, and the others still sleep.
pub fn sleep_window(app: &AppHandle, label: &str, accepted: &[String]) -> Result<(), String> {
    let (title, what) = window_sleep_of(app, label).ok_or("that window has closed")?;
    if let Some(why) = window_sleep_why(app, &what) {
        return Err(format!("couldn't sleep {title}: {why}"));
    }
    let (app, label) = (app.clone(), label.to_owned());
    let accepted = accepted.to_vec();
    worker("warden-window-sleep", move || {
        let (planned, failed) = plan_tabs(&what.rex, |t| {
            let named = |k: &str| (k == t.id).then(|| t.title.clone());
            match (
                app.try_state::<RexHub>(),
                app.try_state::<Mutex<AgentStore>>(),
            ) {
                (Some(hub), Some(store)) => {
                    hub.plan_project_sleep(&store, &t.server, &t.panes, &named)
                }
                _ => Err(RexError::Unreachable),
            }
        });
        let main = app.clone();
        let _ = app.run_on_main_thread(move || {
            let plan = window_plan(planned.iter().map(|t| &t.plan));
            let sleeps = !planned.is_empty() || !what.commands.is_empty();
            if sleeps && window_unconfirmed(&plan, &what.stays, &accepted) {
                let asked = Asleep::Window {
                    title: &title,
                    stays: &what.stays,
                };
                return confirm(&main, &label, asked, &plan);
            }
            let_go_tabs(&main, |reg| {
                let rex = planned.iter().map(|t| &t.tab.id);
                let ids = rex.chain(what.commands.iter().map(|(id, ..)| id));
                ids.filter(|id| reg.holds_tab(id)).cloned().collect()
            });
            for (id, dir, title, cmd) in what.commands {
                let label = label.clone();
                lock(&SUSPENDING).push(id.clone());
                std::thread::spawn(move || {
                    crate::probe::run_end(&cmd, &dir, &title);
                    take(&mut lock(&SUSPENDING), &id);
                    crate::probe::bump_tab_await(&label, &id, crate::probe::Await::Down);
                });
            }
            end_window(&main, label, title, what.stays, planned, failed);
        });
    })
}

/// Sleep window `label`'s `planned` projects on a worker, one after another, then repaint them
/// (main thread). Those that fail join `failed` in the window's banner; losses found just before
/// a project's sessions end ask again, in one confirm.
fn end_window(
    app: &AppHandle,
    label: String,
    title: String,
    stays: Vec<String>,
    planned: Vec<TabSleep>,
    mut failed: Vec<TabFailure>,
) {
    let started = worker("warden-window-end", {
        let (app, label) = (app.clone(), label.clone());
        move || {
            let (again, more) = sleep_tabs(&planned, |t| {
                let named = |k: &str| (k == t.tab.id).then(|| t.tab.title.clone());
                match (
                    app.try_state::<RexHub>(),
                    app.try_state::<Mutex<AgentStore>>(),
                ) {
                    (Some(hub), Some(store)) => {
                        hub.sleep_project(&store, &t.tab.server, &t.tab.panes, &t.plan, &named)
                    }
                    _ => Err(RexError::Unreachable),
                }
            });
            failed.extend(more);
            let main = app.clone();
            let _ = app.run_on_main_thread(move || {
                if !again.is_empty() {
                    let asked = Asleep::Window {
                        title: &title,
                        stays: &stays,
                    };
                    confirm(&main, &label, asked, &window_plan(&again));
                }
                if let Some(message) = window_failures_message(&failed) {
                    fail(&main, &label, &message);
                }
                let mut servers: Vec<&str> =
                    planned.iter().map(|t| t.tab.server.as_str()).collect();
                servers.sort_unstable();
                servers.dedup();
                for t in &planned {
                    emit_agents(&main, &t.tab.id);
                }
                for s in servers {
                    super::spawn::hub_changed(&main, Some(s));
                }
                crate::sync_agent_menu(&main);
                for t in &planned {
                    let down = crate::probe::Await::Down;
                    crate::probe::bump_tab_await(&label, &t.tab.id, down);
                }
            });
        }
    });
    if let Err(e) = started {
        fail(app, &label, &e);
    }
}

/// What a sleep confirm answers to: Rex server `server` sleeping or updating, project tab
/// `tab_id` titled `title`, or every project in the window titled `title`, whose tabs `stays`
/// keep running.
enum Asleep<'a> {
    Server(&'a str),
    Update(&'a str),
    Project { tab_id: &'a str, title: &'a str },
    Window { title: &'a str, stays: &'a [String] },
}

/// Ask window `label` to confirm a sleep, listing `plan`'s losses (main thread). The chrome
/// answers with `server_update`, `server_sleep`, `project_sleep` or `window_sleep`, as the payload
/// says.
fn confirm(app: &AppHandle, label: &str, what: Asleep, plan: &SleepPlan) {
    let _ = app.emit_to(
        label,
        "warden:sleep-confirm",
        confirm_payload(label, what, plan),
    );
}

/// The `warden:sleep-confirm` payload asking window `label` to confirm `what`, listing `plan`'s
/// losses.
fn confirm_payload(label: &str, what: Asleep, plan: &SleepPlan) -> serde_json::Value {
    match what {
        Asleep::Server(server) => serde_json::json!({
            "label": label, "server": server, "losses": plan.lose,
            "head": format!("Sleep Rex server {server}?"),
        }),
        Asleep::Update(server) => serde_json::json!({
            "label": label, "server": server, "losses": plan.lose, "update": true,
            "head": format!("Update Rex server {server}? Agents sleep and wake on the new server."),
        }),
        Asleep::Project { tab_id, title } => serde_json::json!({
            "label": label, "tabId": tab_id, "losses": plan.lose,
            "head": format!("Sleep {title}?"),
        }),
        Asleep::Window { title, stays } => serde_json::json!({
            "label": label, "window": true, "losses": plan.lose, "stays": stays,
            "head": format!("Sleep every project in {title}?"),
        }),
    }
}

/// Run `f` on a named worker thread; `Err` says it couldn't start.
fn worker(name: &str, f: impl FnOnce() + Send + 'static) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .map(|_| ())
        .map_err(|e| format!("couldn't start {name}: {e}"))
}

/// Log `message` and show it in window `label`'s error banner (main thread).
fn fail(app: &AppHandle, label: &str, message: &str) {
    log::error!("{label}: {message}");
    banner(app, label, message);
}

/// Show `message` in window `label`'s error banner (`warden:error`).
pub(crate) fn banner(app: &AppHandle, label: &str, message: &str) {
    let _ = app.emit_to(
        label,
        "warden:error",
        serde_json::json!({ "label": label, "message": message }),
    );
}

/// Every Rex tab `pick` (tab id, server) chooses lets go of its surfaces ([`let_go_tabs`]).
pub(super) fn let_go(app: &AppHandle, pick: impl Fn(&str, &str) -> bool) -> Vec<String> {
    let_go_tabs(app, |reg| {
        reg.rex_tabs()
            .into_iter()
            .filter(|(id, s)| pick(id, s) && reg.holds_tab(id))
            .map(|(id, _)| id)
            .collect()
    })
}

/// The tabs `pick` chooses from each window let go of their surfaces (main thread), so no relay
/// sees its stream die and reads it as an exit: each goes cold, as an unload, and a pop-out left
/// with nothing live closes, taking its tab home
/// ([`close_spent_popouts`](crate::manager::close_spent_popouts)). Returns the tabs, for their
/// lists to repaint.
fn let_go_tabs(
    app: &AppHandle,
    pick: impl Fn(&crate::registry::Registry) -> Vec<String>,
) -> Vec<String> {
    let st = app.state::<ManagerState>();
    let mut projects = Vec::new();
    let mut exited = Vec::new();
    {
        let mut m = st.lock();
        let labels: Vec<String> = m.windows.keys().cloned().collect();
        for l in labels {
            let Some(ws) = m.windows.get_mut(&l) else {
                continue;
            };
            for id in pick(&ws.registry) {
                let new_active = ws.registry.unload(&id);
                exited.push((l.clone(), id.clone(), new_active));
                projects.push(id);
            }
            m.record_session(app, &l);
        }
    }
    for (l, id, new_active) in exited {
        let _ = app.emit_to(
            l.as_str(),
            "warden:tab-exited",
            serde_json::json!({ "label": l, "id": id, "newActive": new_active }),
        );
    }
    crate::manager::close_spent_popouts(app);
    crate::sync_agent_menu(app);
    projects.sort();
    projects.dedup();
    projects
}

/// Each `(window, tab)` holding a Rex tab on `server` with a terminal standing (main thread).
fn loaded_on(app: &AppHandle, server: &str) -> Vec<(String, String)> {
    let st = app.state::<ManagerState>();
    let m = st.lock();
    let mut tabs = Vec::new();
    for (l, ws) in &m.windows {
        for (id, s) in ws.registry.rex_tabs() {
            let spawned = ws.registry.is_spawned(&id);
            tabs.push((l.clone(), id, s, spawned));
        }
    }
    loaded_pairs(tabs, server)
}

/// The `(window, tab)` pairs of `tabs` — `(window, tab, server, spawned)` — on `server` with a
/// terminal standing, sorted.
fn loaded_pairs(
    tabs: impl IntoIterator<Item = (String, String, String, bool)>,
    server: &str,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = tabs
        .into_iter()
        .filter(|(_, _, s, spawned)| s == server && *spawned)
        .map(|(l, id, _, _)| (l, id))
        .collect();
    pairs.sort();
    pairs.dedup();
    pairs
}

/// Each window whose active tab is its tab among `loaded` (`(window, tab)`, main thread);
/// `leaned` is filled in once they have been let go ([`lean_after_let_go`]).
fn active_among(app: &AppHandle, loaded: &[(String, String)]) -> Vec<WasActive> {
    let st = app.state::<ManagerState>();
    let m = st.lock();
    m.windows
        .iter()
        .filter_map(|(l, ws)| {
            let id = ws.registry.active_tab()?;
            loaded
                .iter()
                .any(|(w, t)| w == l && t == id)
                .then(|| WasActive {
                    window: l.clone(),
                    tab: id.to_owned(),
                    leaned: None,
                })
        })
        .collect()
}

/// Record the tab each of `active`'s windows shows now its tab was let go (main thread).
fn lean_after_let_go(app: &AppHandle, active: &mut [WasActive]) {
    let st = app.state::<ManagerState>();
    let m = st.lock();
    for a in active {
        a.leaned = m
            .windows
            .get(&a.window)
            .and_then(|ws| ws.registry.active_tab())
            .map(str::to_owned);
    }
}

/// Whether window `was`'s tab shows again: the window still holds it, and nobody has picked
/// another tab since it was let go — the active tab is still the one it leaned to.
fn restores(was: &WasActive, holds: bool, active_now: Option<&str>) -> bool {
    holds && active_now == was.leaned.as_deref()
}

/// Sleep `server` as `plan` says on a worker — or, with an `update`, update it — then repaint
/// `projects`' lists, the server's presence and the server menu items (main thread). An update
/// done loads its tabs again and wakes `plan.sleep` ([`reload_and_wake`]), and so does one that
/// leaves the old server running ([`StopFailed::old_server_up`], or a loss to confirm), before its
/// error or confirm. A failure goes to window `label`'s banner; a loss found just before the stop
/// asks `label` to confirm again.
fn stop_server(
    app: &AppHandle,
    label: String,
    server: String,
    plan: SleepPlan,
    titles: std::collections::HashMap<String, String>,
    projects: Vec<String>,
    update: Option<Update>,
) {
    let after = match update {
        Some(_) => AfterStop::Update,
        None => AfterStop::Stay,
    };
    let app = app.clone();
    let started = worker("warden-server-stop", {
        let (app, label) = (app.clone(), label.clone());
        move || {
            let title = |k: &str| titles.get(k).cloned();
            let result = match (
                app.try_state::<RexHub>(),
                app.try_state::<Mutex<AgentStore>>(),
            ) {
                (Some(hub), Some(store)) => match &update {
                    None => hub
                        .sleep_server(&store, &server, &plan, &title)
                        .map_err(StopFailed::NotStopped),
                    Some(u) => hub.update_server(&store, &server, &plan, &title, &u.builds),
                },
                _ => Err(StopFailed::NotStopped(RexError::Unreachable)),
            };
            let main = app.clone();
            let _ = app.run_on_main_thread(move || {
                let wakes = match &result {
                    Ok(Slept::Done) => Some(Wakes::Updated),
                    Ok(Slept::Unconfirmed(_)) => Some(Wakes::PutBack),
                    Err(e) => e.old_server_up().then_some(Wakes::PutBack),
                };
                let mut ask: Option<Then> = match &result {
                    Ok(Slept::Unconfirmed(now)) => {
                        let (app, label, server, now) =
                            (main.clone(), label.clone(), server.clone(), now.clone());
                        Some(Box::new(move || {
                            confirm(&app, &label, after.confirm(&server), &now)
                        }))
                    }
                    _ => None,
                };
                // The wakes hold the update's mark until the last has ended, and a confirm waits
                // for them, so it is never answered while the mark refuses it.
                let update = match (update, wakes) {
                    (Some(u), Some(wakes)) => {
                        reload_and_wake(&main, &label, u, &plan.sleep, wakes, ask.take());
                        None
                    }
                    (u, _) => u,
                };
                if let Err(e) = &result {
                    fail(&main, &label, &after.failed(&server, e));
                }
                for p in &projects {
                    emit_agents(&main, p);
                }
                super::spawn::hub_changed(&main, Some(&server));
                drop(update);
                if let Some(ask) = ask {
                    ask();
                }
                crate::sync_server_menu(&main);
            });
        }
    });
    if let Err(e) = started {
        fail(&app, &label, &e);
    }
}

/// After an update, or one that left the old server running (main thread): each tab loaded
/// before it loads again in the window it was loaded in, as a launch's `load_on_open` does, and
/// each window whose active tab it was shows it again as active unless the user has picked
/// another tab since ([`restores`]) — the focused window last, so keyboard focus ends there. Then
/// each agent record of `wake` wakes in its tab's owning window, a tab that isn't loaded included
/// (the wake runs on its Rex session, as an All Agents row's does): one worker per project wakes
/// its records in turn, the one it showed selected last so it ends selected ([`wake_order`]); only
/// the records still asleep wake ([`asleep_among`]), so one a put-back never slept keeps its
/// selection. A project no window holds keeps its agents asleep. The wakes that fail reach each
/// window's error banner as one message once all have ended, and the rest still wake. The
/// update's mark ([`UpdateRun`]) is held until then, so nothing stops or updates the server
/// mid-wake; `then` runs once it is cleared.
fn reload_and_wake(
    app: &AppHandle,
    label: &str,
    update: Update,
    wake: &[String],
    why: Wakes,
    then: Option<Then>,
) {
    let focused = crate::focused_label(app).unwrap_or_else(|| label.to_owned());
    let mut refreshed: Vec<String> = Vec::new();
    let mut shown = Vec::new();
    {
        let st = app.state::<ManagerState>();
        let mut m = st.lock();
        for (l, id) in &update.reload {
            let Some(ws) = m.windows.get_mut(l) else {
                continue;
            };
            if !ws.registry.holds_tab(id) {
                continue;
            }
            if let Err(e) = ws.registry.ensure_spawned_by_id(id) {
                log::error!("{l}: tab {id:?}: reload after the Rex server update: {e}");
            }
            if !refreshed.contains(l) {
                refreshed.push(l.clone());
            }
        }
        let mut restore: Vec<&WasActive> = update.active.iter().collect();
        restore.sort_by_key(|a| a.window == focused);
        for a in restore {
            let Some(ws) = m.windows.get_mut(&a.window) else {
                continue;
            };
            if !restores(a, ws.registry.holds_tab(&a.tab), ws.registry.active_tab()) {
                continue;
            }
            if let Err(e) = ws.registry.activate(&a.tab) {
                log::error!(
                    "{}: tab {:?}: re-activate after the Rex server update: {e}",
                    a.window,
                    a.tab
                );
            }
            shown.push((a.window.clone(), a.tab.clone()));
            if !refreshed.contains(&a.window) {
                refreshed.push(a.window.clone());
            }
        }
        for l in &refreshed {
            m.record_session(app, l);
        }
        let dtos: Vec<_> = refreshed
            .iter()
            .filter_map(|l| Some((l.clone(), m.init_dto(l)?)))
            .collect();
        drop(m);
        for (l, dto) in dtos {
            let _ = app.emit_to(l.as_str(), "warden:refresh", dto);
        }
    }
    // The chrome owns its selection: move each window's highlight back to its active tab.
    for (l, id) in shown {
        let _ = app.emit_to(
            l.as_str(),
            "warden:focus-tab",
            serde_json::json!({ "label": l, "id": id }),
        );
    }
    let Update { selected, _run, .. } = update;
    let order = match app.try_state::<Mutex<AgentStore>>() {
        Some(store) => {
            let store = lock(&store);
            let asleep = asleep_among(&store, wake);
            wake_order(&asleep, |id| store.project_of_record(id), &selected)
        }
        None => Vec::new(),
    };
    let wakes = order.iter().map(|(_, ids)| ids.len()).sum();
    if wakes == 0 {
        drop(_run);
        if let Some(then) = then {
            then();
        }
        return;
    }
    let batch = WakeBatch::new(app, wakes, why, _run, then);
    for (tab, ids) in order {
        let owner = {
            let st = app.state::<ManagerState>();
            let m = st.lock();
            m.project_owner(&tab).cloned()
        };
        let Some(at) = owner else {
            log::info!(
                "tab {tab:?}: {} agent(s) stay asleep after the Rex update: no window holds it",
                ids.len()
            );
            for _ in &ids {
                batch.ended(None);
            }
            continue;
        };
        wake_in_turn(app, &at, &tab, ids, &batch);
    }
}

/// The update's wakes `ids` by project, in the order each project first appears: each project's
/// in `ids`' order, but with the one among `selected` last, so it ends selected. An id with no
/// project (`project_of`) is left out.
fn wake_order(
    ids: &[String],
    project_of: impl Fn(&str) -> Option<String>,
    selected: &[String],
) -> Vec<(String, Vec<String>)> {
    let mut order: Vec<(String, Vec<String>)> = Vec::new();
    for id in ids {
        let Some(project) = project_of(id) else {
            continue;
        };
        match order.iter_mut().find(|(p, _)| *p == project) {
            Some((_, all)) => all.push(id.clone()),
            None => order.push((project, vec![id.clone()])),
        }
    }
    for (_, all) in &mut order {
        all.sort_by_key(|id| selected.contains(id));
    }
    order
}

/// Which of records `ids` are asleep now.
fn asleep_among(store: &AgentStore, ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| {
            store.project_of_record(id).is_some_and(|p| {
                store
                    .records(&p)
                    .iter()
                    .any(|r| r.id == **id && r.state == RecordState::Asleep)
            })
        })
        .cloned()
        .collect()
}

/// Which of records `ids` is the one its project shows selected.
fn selected_among(store: &AgentStore, ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| {
            store
                .project_of_record(id)
                .is_some_and(|p| store.records(&p).iter().any(|r| r.id == **id && r.selected))
        })
        .cloned()
        .collect()
}

/// Wake project `tab_id`'s records `ids` for window `label` (main thread), one after another on
/// one worker, each as [`run`] runs it; each end reaches `batch`.
fn wake_in_turn(app: &AppHandle, label: &str, tab_id: &str, ids: Vec<String>, batch: &WakeBatch) {
    let mut ops = Vec::new();
    for id in ids {
        let op = AgentOp::Wake(id.clone());
        match prepare(app, label, tab_id, &op) {
            Ok(p) => ops.push((p, op)),
            Err(e) => batch.ended(Some((
                label.to_owned(),
                format!("tab {tab_id:?}: agent {id}: {e}"),
                e,
            ))),
        }
    }
    if ops.is_empty() {
        return;
    }
    let left = ops.len();
    let (app, label, run_batch) = (app.clone(), label.to_owned(), batch.clone());
    let started = std::thread::Builder::new()
        .name("warden-agent-wake".into())
        .spawn({
            let label = label.clone();
            move || {
                for (p, op) in ops {
                    perform(&app, &label, p, &op, Some(&run_batch));
                }
            }
        });
    if let Err(e) = started {
        let why = format!("couldn't start the wakes: {e}");
        for _ in 0..left {
            batch.ended(Some((
                label.clone(),
                format!("tab {tab_id:?}"),
                why.clone(),
            )));
        }
    }
}

/// Why [`reload_and_wake`] wakes the agents: the update finished, or it left the old server
/// running (cancelled at a re-confirm, or its stop refused) and they go back on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wakes {
    Updated,
    PutBack,
}

impl Wakes {
    /// What the wakes follow, as their failure banner says it.
    fn after(self) -> &'static str {
        match self {
            Wakes::Updated => "the Rex update",
            Wakes::PutBack => "the cancelled update",
        }
    }
}

/// The update's wakes, run together: each failure is logged as it ends, and once every wake has
/// ended each window with failures gets one error banner for them all
/// ([`wake_failures_message`]), and the update's mark is cleared.
#[derive(Clone)]
struct WakeBatch(std::sync::Arc<Mutex<WakeTally>>);

struct WakeTally {
    app: AppHandle,
    left: usize,
    why: Wakes,
    /// `(window, reasons)` in the order windows first failed.
    failed: Vec<(String, Vec<String>)>,
    /// The update's mark, dropped once the last wake has ended.
    run: Option<UpdateRun>,
    /// Run once the mark is cleared: a put-back's re-confirm.
    then: Option<Then>,
}

/// Work to run once an update's wakes have ended ([`WakeBatch`]).
type Then = Box<dyn FnOnce() + Send>;

impl WakeBatch {
    fn new(app: &AppHandle, wakes: usize, why: Wakes, run: UpdateRun, then: Option<Then>) -> Self {
        WakeBatch(std::sync::Arc::new(Mutex::new(WakeTally {
            app: app.clone(),
            left: wakes,
            why,
            failed: Vec::new(),
            run: Some(run),
            then,
        })))
    }

    /// One wake ended — `failed` `(window, what, reason)` when it failed. The last to end posts
    /// the banners, clears the update's mark and runs `then`, with the tally unlocked.
    fn ended(&self, failed: Option<(String, String, String)>) {
        let (app, why, failed, run, then) = {
            let mut t = lock(&self.0);
            if let Some((window, what, reason)) = failed {
                log::warn!(
                    "{window}: {what}: no wake after {}: {reason}",
                    t.why.after()
                );
                match t.failed.iter_mut().find(|(w, _)| *w == window) {
                    Some((_, all)) => all.push(reason),
                    None => t.failed.push((window, vec![reason])),
                }
            }
            t.left = t.left.saturating_sub(1);
            if t.left > 0 {
                return;
            }
            (
                t.app.clone(),
                t.why,
                std::mem::take(&mut t.failed),
                t.run.take(),
                t.then.take(),
            )
        };
        for (window, reasons) in failed {
            if let Some(message) = wake_failures_message(&reasons, why) {
                banner(&app, &window, &message);
            }
        }
        drop(run);
        if let Some(then) = then {
            then();
        }
    }
}

/// One window's error banner for the wakes `why` that failed there, `None` with none.
fn wake_failures_message(failed: &[String], why: Wakes) -> Option<String> {
    let after = why.after();
    match failed {
        [] => None,
        [one] => Some(format!("couldn't wake an agent after {after}: {one}")),
        [first, ..] => Some(format!(
            "couldn't wake {} agents after {after}: {first}",
            failed.len()
        )),
    }
}

/// Run `op` on project `tab_id`'s agent pane for window `label` (main thread), wherever the tab
/// lives ([`WindowManager::agent_request`](crate::manager::WindowManager::agent_request)): an
/// All Agents row's op runs on its project. A refusal answers at once; the Rex work runs on a
/// worker and lands through [`land`]. A live agent sleeping or closing lets its surfaces go
/// first, in every window, so its window closing never reads as the agent exiting.
pub fn run(app: &AppHandle, label: &str, tab_id: &str, op: AgentOp) -> Result<(), String> {
    let prepared = prepare(app, label, tab_id, &op)?;
    let (app, label) = (app.clone(), label.to_owned());
    std::thread::Builder::new()
        .name("warden-agent-op".into())
        .spawn(move || perform(&app, &label, prepared, &op, None))
        .map(|_| ())
        .map_err(|e| format!("couldn't start the agent tab change: {e}"))
}

/// An op [`prepare`]d to run: the pane it runs on, and the block whose attention it dismissed.
struct Prepared {
    req: RexOpen,
    dismissed: Option<String>,
}

/// [`run`]'s main-thread half: the pane `op` runs on, unless it is refused; a live agent sleeping
/// or closing lets its surfaces go, and its attention is dismissed.
fn prepare(app: &AppHandle, label: &str, tab_id: &str, op: &AgentOp) -> Result<Prepared, String> {
    let store = app
        .try_state::<Mutex<AgentStore>>()
        .ok_or("agent tabs aren't available")?;
    let req = {
        let st = app.state::<ManagerState>();
        let mut m = st.lock();
        let req = m
            .agent_request(Some(label), tab_id)
            .ok_or("this tab has no agent tabs")?;
        if let Some(why) = refusal(op, &lock(&store).records(tab_id)) {
            return Err(why.to_owned());
        }
        log::info!("tab {tab_id:?}: agent {op:?}");
        if let AgentOp::Sleep(id) | AgentOp::Close { id, .. } = op {
            m.release_agent(tab_id, id);
        }
        req
    };
    // The agent tab going away ends its program, and that report must not read as it finishing.
    let dismissed = match op {
        AgentOp::Sleep(id) | AgentOp::Close { id, .. } => lock(&store)
            .records(tab_id)
            .into_iter()
            .find(|r| r.id == *id)
            .and_then(|r| r.block_id),
        _ => None,
    };
    if let (Some(block), Some(attention)) = (&dismissed, app.try_state::<Mutex<Attention>>()) {
        lock(&attention).dismiss(block);
    }
    Ok(Prepared { req, dismissed })
}

/// [`run`]'s worker half: the Rex work of `op`, landed through [`land`]. One of `batch`'s when
/// given: its end reaches the batch, whose failures share one banner, in place of its own.
fn perform(
    app: &AppHandle,
    label: &str,
    prepared: Prepared,
    op: &AgentOp,
    batch: Option<&WakeBatch>,
) {
    let Prepared { req, dismissed } = prepared;
    let focus_main = matches!(op, AgentOp::New(_));
    // A batched op's failure reaches the batch, not the error banner.
    let land_on_main = |result: Result<AgentsOpened, String>| {
        let (main, label, pane) = (app.clone(), label.to_owned(), req.pane_key.clone());
        let banner_at = (batch.is_none() || result.is_ok()).then_some(label);
        let _ = app.run_on_main_thread(move || {
            land(&main, banner_at.as_deref(), &pane, result, focus_main)
        });
    };
    let done = match (
        app.try_state::<RexHub>(),
        app.try_state::<Mutex<AgentStore>>(),
    ) {
        (Some(hub), Some(store)) => {
            hub.agent_op_shown(&store, &req, op, unix_now(), |o| land_on_main(Ok(o)))
        }
        _ => Err(format!("Rex server {}: no connection to Rex", req.server)),
    };
    if let Some(batch) = batch {
        let failed = done.as_ref().err().map(|why| {
            let what = format!("tab {:?}: agent {op:?}", req.pane_key);
            (label.to_owned(), what, why.clone())
        });
        batch.ended(failed);
    }
    if let Err(message) = done {
        if let (Some(block), Some(attention)) = (&dismissed, app.try_state::<Mutex<Attention>>()) {
            lock(&attention).restore(block);
        }
        land_on_main(Err(message));
        // The surface went before the worker started; a refresh re-spawns the agent the failed
        // sleep or close left selected.
        if matches!(op, AgentOp::Sleep(_) | AgentOp::Close { .. }) {
            follow(app, &req.pane_key, &AgentOp::Refresh);
        }
    }
    // A wake can create the pane's session and a sleep or close end it: repaint the presence
    // dot, as an open does (`spawn::opener`).
    super::spawn::hub_changed(app, Some(&req.server));
}

/// Select agent `record_id` of tab `tab_id` from window `label` (main thread): an asleep one
/// wakes ([`AgentOp::Wake`]); a live one becomes the project's one selected record and shows. A
/// pane not yet open is opened as the user's, which shows the selected agent.
pub fn select(app: &AppHandle, label: &str, tab_id: &str, record_id: &str) -> Result<(), String> {
    let store = app
        .try_state::<Mutex<AgentStore>>()
        .ok_or("agent tabs aren't available")?;
    let state = lock(&store)
        .records(tab_id)
        .into_iter()
        .find(|r| r.id == record_id)
        .map(|r| r.state)
        .ok_or(NO_AGENT)?;
    log::info!("tab {tab_id:?}: agent select {record_id:?} ({state:?})");
    match state {
        RecordState::Asleep => return run(app, label, tab_id, AgentOp::Wake(record_id.into())),
        RecordState::Closed => return Err(NO_AGENT.to_owned()),
        RecordState::Live => {}
    }
    lock(&store).select(tab_id, record_id);
    let st = app.state::<ManagerState>();
    let mut m = st.lock();
    let ws = m.windows.get_mut(label).ok_or("window not found")?;
    let shown = match ws.registry.select_agent(tab_id, record_id) {
        Ok(false) if ws.registry.active_tab() == Some(tab_id) => {
            ws.registry.activate_user(tab_id).map(|_| ())
        }
        r => r.map(|_| ()),
    };
    m.record_session(app, label);
    let dto = m.init_dto(label);
    drop(m);
    if let Some(dto) = dto {
        let _ = app.emit_to(label, "warden:refresh", dto);
    }
    emit_agents(app, tab_id);
    shown.map_err(|e| format!("couldn't open terminal: {e}"))
}

/// Change tab `tab_id`'s list in the store alone (groups, folds, the closed fold) and re-send it.
/// `edit` answers whether the record it names exists.
pub fn edit(
    app: &AppHandle,
    tab_id: &str,
    edit: impl FnOnce(&mut AgentStore) -> bool,
) -> Result<(), String> {
    let store = app
        .try_state::<Mutex<AgentStore>>()
        .ok_or("agent tabs aren't available")?;
    let found = edit(&mut lock(&store));
    emit_agents(app, tab_id);
    found.then_some(()).ok_or_else(|| NO_AGENT.to_owned())
}

/// Land an op's answer for project `tab_id` (main thread): every window holding the tab follows
/// it and repaints, and a pop-out it left with nothing live closes; a failure goes to window
/// `label`'s error banner. Then the list. With
/// `focus_main` (a new agent tab), window `label`'s main pane takes keyboard focus, so the agent
/// it shows is typed into whichever pane ⌘T or `+` came from.
fn land(
    app: &AppHandle,
    label: Option<&str>,
    tab_id: &str,
    result: Result<AgentsOpened, String>,
    focus_main: bool,
) {
    let st = app.state::<ManagerState>();
    let mut m = st.lock();
    let mut refreshed = Vec::new();
    if let Ok(found) = &result {
        for (l, ws) in m.windows.iter_mut() {
            if !ws.registry.holds_tab(tab_id) {
                continue;
            }
            // Before the sync, whose show focuses the pane the tab has focused.
            if focus_main && label == Some(l.as_str()) {
                ws.registry.focus_pane(tab_id, PaneIdx::Primary);
            }
            let asked = label == Some(l.as_str());
            if let Err(e) = ws.registry.sync_agents(tab_id, found.clone(), asked) {
                log::error!("couldn't open an agent of tab {tab_id:?}: {e}");
            }
            refreshed.push(l.clone());
        }
    }
    let dtos: Vec<_> = refreshed
        .iter()
        .filter_map(|l| {
            m.record_session(app, l);
            Some((l.clone(), m.init_dto(l)?))
        })
        .collect();
    drop(m);
    for (l, dto) in dtos {
        let _ = app.emit_to(l.as_str(), "warden:refresh", dto);
    }
    crate::manager::close_spent_popouts(app);
    if let (Err(message), Some(label)) = (&result, label) {
        log::error!("{label}: {tab_id}: {message}");
        banner(app, label, message);
    }
    emit_agents(app, tab_id);
}

/// Follow Rex for the app's life: a followed pane's windows changing ([`RexHub::agent_panes`])
/// reconciles its list on a worker ([`AgentOp::Refresh`]) and lands it; a block's status
/// changing is [`attend`]ed on the main thread.
pub fn watch_agents(app: AppHandle) {
    let Some(hub) = app.try_state::<RexHub>().map(|h| h.inner().clone()) else {
        return;
    };
    let events = hub.subscribe();
    let spawned = std::thread::Builder::new()
        .name("warden-agent-tabs".into())
        .spawn(move || {
            for ev in events {
                match ev {
                    HubEvent::WindowsChanged { server, session_id } => {
                        for project in hub.agent_panes(&server, &session_id) {
                            refresh(&app, project);
                        }
                        if let Some(opened) = hub.column(&server, &session_id) {
                            let main = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                follow_column(&main, &server, &session_id, opened)
                            });
                        }
                    }
                    HubEvent::StatusChanged { block_id } => {
                        let main = app.clone();
                        let _ = app.run_on_main_thread(move || attend(&main, &block_id));
                    }
                    _ => {}
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("agent tabs won't follow Rex: {e}");
    }
}

/// `server`'s session `session_id` changed its windows (main thread): every tab whose scratch
/// column it is follows it ([`crate::registry::Registry::sync_column`]) and its window's chrome
/// repaints.
fn follow_column(
    app: &AppHandle,
    server: &str,
    session_id: &str,
    opened: super::column::ColumnOpened,
) {
    let st = app.state::<ManagerState>();
    let mut m = st.lock();
    let mut changed = Vec::new();
    let mut empty = None;
    for (label, ws) in m.windows.iter_mut() {
        let tabs = ws.registry.columns_on(server, session_id);
        for id in &tabs {
            ws.registry.sync_column(id, opened.clone());
            empty = empty.or_else(|| ws.registry.empty_rex_column(id));
        }
        if !tabs.is_empty() {
            changed.push(label.clone());
        }
    }
    let dtos: Vec<_> = changed
        .into_iter()
        .filter_map(|label| {
            m.record_session(app, &label);
            Some((m.init_dto(&label)?, label))
        })
        .collect();
    drop(m);
    let any = !dtos.is_empty();
    for (dto, label) in dtos {
        let _ = app.emit_to(label.as_str(), "warden:refresh", dto);
    }
    // Split's and New Scratch Tab's enabled state follow the column's panes.
    if any {
        crate::sync_agent_menu(app);
    }
    if let Some((key, dir, stack)) = empty {
        fill_column(app, key, dir, stack);
    }
}

/// Column `key`'s session lost its last scratch tab: give it a fresh one in `dir`, laid out as
/// the tab's configured `stack`, on a worker ([`RexHub::column_fill`]); the session's next view
/// brings it in.
fn fill_column(
    app: &AppHandle,
    key: String,
    dir: std::path::PathBuf,
    stack: Vec<warden_config::StackPane>,
) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("warden-rex-fill".into())
        .spawn(move || {
            if let Some(hub) = app.try_state::<RexHub>() {
                if let Err(e) = hub.column_fill(&key, &dir, &stack) {
                    log::error!("couldn't open a fresh scratch tab in {key:?}: {e}");
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("couldn't start refilling a scratch column: {e}");
    }
}

/// Block `block_id`'s status changed (main thread): track it ([`Attention::observe`]) and, for an
/// agent tab, re-send its project's list, which carries whether it needs you. A hidden agent tab
/// moving into a need raises a banner naming it and saying why ([`crate::notify::agent_banner`]);
/// clicking the banner selects it.
fn attend(app: &AppHandle, block_id: &str) {
    let (Some(store), Some(hub), Some(attention)) = (
        app.try_state::<Mutex<AgentStore>>(),
        app.try_state::<RexHub>(),
        app.try_state::<Mutex<Attention>>(),
    ) else {
        return;
    };
    let status = hub.block_status(block_id);
    let state = status.as_ref().map_or(AgentState::Idle, |s| s.state);
    let prompt = status.as_ref().and_then(|s| s.prompt.as_deref());
    let record = {
        let s = lock(&store);
        s.project_of_block(block_id).and_then(|p| {
            s.records(&p)
                .into_iter()
                .find(|r| r.block_id.as_deref() == Some(block_id))
        })
    };
    let Some(record) = record else {
        let mut a = lock(&attention);
        match status {
            Some(_) => {
                a.observe(block_id, state, prompt);
            }
            None => a.forget(block_id),
        }
        return;
    };
    let raise = lock(&attention).observe(block_id, state, prompt);
    let visible = raise
        && visible_agents(app)
            .iter()
            .any(|(p, id)| *p == record.project && *id == record.id);
    if raise {
        log::info!(
            "tab {:?}: agent {:?} {state:?}{}",
            record.project,
            record.id,
            if visible { ", on screen" } else { ", banner" }
        );
    }
    if raise && !visible {
        let tab = {
            let st = app.state::<ManagerState>();
            let m = st.lock();
            m.home_of(&record.project).and_then(|label| {
                let title = m.windows.get(label)?.registry.tab_title(&record.project)?;
                Some((label.to_owned(), title))
            })
        };
        if let Some((label, title)) = tab {
            let body = status.as_ref().map_or_else(
                || attention::banner_body(state, None, None, None),
                |s| {
                    attention::banner_body(
                        state,
                        s.msg.as_deref(),
                        s.needs.as_deref(),
                        s.said.as_deref(),
                    )
                },
            );
            crate::notify::agent_banner(
                &label,
                &record.project,
                &format!("{title} · {}", record.name),
                &body,
                &record.id,
            );
        }
    }
    emit_agents(app, &record.project);
}

/// The labels of the focused windows.
fn focused_labels(app: &AppHandle) -> Vec<String> {
    app.windows()
        .into_iter()
        .filter(|(_, w)| w.is_focused().unwrap_or(false))
        .map(|(label, _)| label)
        .collect()
}

/// The agent tabs on screen, as `(project, record id)`: each focused window's active tab's
/// selected agent tab, a pop-out's and an All Agents tab's among them. Decides only whether a
/// change banners; what needs you is the list's ([`attention::needs_you`]).
fn visible_agents(app: &AppHandle) -> Vec<(String, String)> {
    let focused = focused_labels(app);
    if focused.is_empty() {
        return Vec::new();
    }
    let st = app.state::<ManagerState>();
    let m = st.lock();
    m.windows
        .iter()
        .filter(|(label, _)| focused.contains(label))
        .filter_map(|(_, ws)| {
            let tab = ws.registry.active_tab()?;
            let shown = ws.registry.visible_agent(tab)?;
            let (project, record) = match tab {
                crate::registry::ALL_AGENTS_ID => crate::registry::split_agent_key(shown)?,
                _ => (tab, shown),
            };
            Some((project.to_owned(), record.to_owned()))
        })
        .collect()
}

/// Tab `tab_id`'s agent tab `record_id` was on screen finished at stamp `at`
/// ([`AgentStore::set_seen`]); its list goes out again when that clears it. Locks `ManagerState`
/// (through [`emit_agents`]), so callers must hold none.
pub fn seen(app: &AppHandle, tab_id: &str, record_id: &str, at: &str) {
    let Some(store) = app.try_state::<Mutex<AgentStore>>() else {
        return;
    };
    if lock(&store).set_seen(tab_id, record_id, at) {
        log::info!("tab {tab_id:?}: agent {record_id:?} seen at {at}");
        emit_agents(app, tab_id);
    }
}

/// Reconcile `project`'s list with its session's windows on a worker ([`follow`]).
fn refresh(app: &AppHandle, project: String) {
    let app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("warden-agent-refresh".into())
        .spawn(move || follow(&app, &project, &AgentOp::Refresh));
    if let Err(e) = spawned {
        log::error!("couldn't start following agent tabs: {e}");
    }
}

/// Follow every Rex project tab an open window holds and the hub doesn't follow yet
/// ([`RexHub::watch_project`]), each then reconciled and landed as a window change there is
/// ([`follow`]), so its agent tabs are known before its tab opens. One worker per server, which
/// gives up on that server once it is unreachable; a failure is logged, never bannered. Runs
/// wherever the open windows' projects may have changed, so the All Agents list goes out again
/// over the new set first ([`super::all_agents::emit_all_agents`]).
pub fn watch_projects(app: &AppHandle) {
    super::all_agents::emit_all_agents(app);
    let Some(hub) = app.try_state::<RexHub>() else {
        return;
    };
    let mut by_server: Vec<(String, Vec<RexOpen>)> = Vec::new();
    {
        let st = app.state::<ManagerState>();
        let m = st.lock();
        for req in m
            .windows
            .values()
            .flat_map(|ws| ws.registry.agent_requests())
        {
            if hub.is_followed(&req.pane_key) {
                continue;
            }
            let at = match by_server.iter().position(|(s, _)| *s == req.server) {
                Some(i) => i,
                None => {
                    by_server.push((req.server.clone(), Vec::new()));
                    by_server.len() - 1
                }
            };
            let reqs = &mut by_server[at].1;
            if !reqs.iter().any(|r| r.pane_key == req.pane_key) {
                reqs.push(req);
            }
        }
    }
    for (server, reqs) in by_server {
        let (app, named) = (app.clone(), server.clone());
        let spawned = std::thread::Builder::new()
            .name("warden-agent-watch".into())
            .spawn(move || {
                let Some(hub) = app.try_state::<RexHub>() else {
                    return;
                };
                for req in reqs {
                    match hub.watch_project(&req) {
                        Ok(true) => follow(&app, &req.pane_key, &AgentOp::Refresh),
                        Ok(false) => {}
                        Err(RexError::Unreachable) => {
                            log::warn!(
                                "Rex {server}: unreachable; its agent tabs wait for an open"
                            );
                            return;
                        }
                        Err(e) => {
                            log::warn!("couldn't follow {:?}'s agent tabs: {e}", req.pane_key)
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("couldn't start following Rex {named}'s agent tabs: {e}");
        }
    }
}

/// Run `op`, one Rex has already made happen, on `project`'s agent pane and land it. With no
/// window holding the tab, an exit still reaches its record ([`AgentStore::exited`]); any other
/// op waits for the next open. Worker only: it waits on the pane's hold and on Rex. A failure is
/// logged, since no window asked for it.
pub(super) fn follow(app: &AppHandle, project: &str, op: &AgentOp) {
    let req = app
        .state::<ManagerState>()
        .lock()
        .agent_request(None, project);
    let Some(store) = app.try_state::<Mutex<AgentStore>>() else {
        return;
    };
    let Some(req) = req else {
        if let AgentOp::Exited(id) = op {
            let changed = lock(&store).exited(id, unix_now());
            if let Some(project) = changed {
                emit_agents(app, &project);
            }
        }
        return;
    };
    let Some(hub) = app.try_state::<RexHub>() else {
        return;
    };
    let result = hub.agent_op(&store, &req, op, unix_now());
    if let Err(e) = &result {
        log::error!("couldn't follow {project:?}'s agent tabs: {e}");
        return;
    }
    let (main, project) = (app.clone(), project.to_owned());
    let _ = app.run_on_main_thread(move || land(&main, None, &project, result, false));
}

/// Listen for the resume commands relays report ([`super::reports`]) for the app's life, storing
/// each on its record ([`AgentStore::report_resume`]) and re-sending that project's list. A
/// socket that can't be bound ([`super::reports::socket_path`]) leaves reports dropped; the app
/// runs on.
pub fn watch_reports(app: AppHandle) {
    let Some(path) = super::reports::socket_path(&app) else {
        log::error!("no app config dir, so agents can't report how to resume");
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let reports = match super::reports::listen(&path) {
        Ok(rx) => rx,
        Err(e) => {
            log::error!(
                "agents can't report how to resume ({}): {e}",
                path.display()
            );
            return;
        }
    };
    let spawned = std::thread::Builder::new()
        .name("warden-agent-resume".into())
        .spawn(move || {
            for report in reports {
                let Some(store) = app.try_state::<Mutex<AgentStore>>() else {
                    return;
                };
                let project = {
                    let mut s = lock(&store);
                    s.report_resume(&report.block_id, &report.resume)
                        .then(|| s.project_of_block(&report.block_id))
                        .flatten()
                };
                if let Some(project) = project {
                    emit_agents(&app, &project);
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("agents can't report how to resume: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rex_client::fake::Reply;
    use serde_json::json;

    use super::{agent_list, AgentOp, NO_RESUME};
    use crate::rex::agent_open::tests::{fake, hub, map, open, record, state_of, store};
    use crate::rex::agents::RecordState;
    use crate::rex::attention::Attention;

    fn eventually(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Sleep Agent's reason, as the menu shows it.
    #[test]
    fn sleep_refusal_names_why() {
        use super::{sleep_refusal, ALREADY_ASLEEP, NO_AGENT_SELECTED};
        let selected = |mut r: crate::rex::agents::AgentRecord| {
            r.selected = true;
            r
        };
        let live = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume x"),
        );
        assert_eq!(
            sleep_refusal(std::slice::from_ref(&live)),
            Some(NO_AGENT_SELECTED)
        );
        assert_eq!(sleep_refusal(&[selected(live)]), None);
        let asleep = record("a", RecordState::Asleep, None, Some("claude --resume x"));
        assert_eq!(sleep_refusal(&[selected(asleep)]), Some(ALREADY_ASLEEP));
        let mute = record("a", RecordState::Live, Some("window:1"), None);
        assert_eq!(sleep_refusal(&[selected(mute)]), Some(NO_RESUME));
    }

    #[test]
    fn sleep_refused_without_resume() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);

        let got = hub.agent_op(&s, &open(None), &AgentOp::Sleep("a".into()), 7);
        assert_eq!(got, Err(NO_RESUME.to_string()));
        assert_eq!(NO_RESUME, "this agent hasn't reported how to resume it");
        assert!(f.requests_for("session.close_window").is_empty());
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Live);
    }

    /// Agent `a` (resumable when `resume`) alone in its session, opened, then its program exits
    /// and its window is let go, ending the session.
    fn exited_alone(
        resume: Option<&str>,
    ) -> (
        rex_client::fake::FakeServer,
        std::sync::Mutex<crate::rex::agents::AgentStore>,
    ) {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        f.reply(
            "session.list_blocks",
            json!({"blocks": [{"block_id": "block:1", "placement": "placed"}]}),
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record("a", RecordState::Live, Some("window:1"), resume);
        a.selected = true;
        let s = store(vec![a]);
        hub.open_agents(&s, &open(None), 7).expect("open");
        f.reply(
            "com.superlogical.terminal.process",
            json!({"last_exit": {"exit_code": 0}}),
        );
        assert!(hub.end_agent_if_exited(&crate::registry::agent_key("t", "a")));
        assert_eq!(f.requests_for("session.destroy").len(), 1);
        hub.agent_op(&s, &open(None), &AgentOp::Exited("a".into()), 9)
            .expect("exited");
        (f, s)
    }

    #[test]
    fn an_exit_that_ends_the_session_closes_the_agent_rather_than_sleeping_it() {
        let (_f, s) = exited_alone(Some("claude --resume aaa"));
        let a = state_of(&s, "a").unwrap();
        assert_eq!(a.state, RecordState::Closed, "its row can't wake it");
        assert_eq!(a.closed_at, Some(9));
        assert_eq!((a.window_id, a.block_id), (None, None));
        assert!(!a.selected);
    }

    #[test]
    fn an_exit_seen_for_an_agent_already_asleep_leaves_it_asleep() {
        // A restored session's open sleeps its agents before closing their windows; a relay
        // still bound to one of those windows then reports its exit.
        let f = fake(None, vec![]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record(
            "a",
            RecordState::Asleep,
            None,
            Some("claude --resume aaa"),
        )]);
        hub.agent_op(&s, &open(None), &AgentOp::Exited("a".into()), 9)
            .expect("exited");
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
    }

    #[test]
    fn an_exit_without_a_resume_command_drops_the_agent() {
        let (_f, s) = exited_alone(None);
        assert_eq!(state_of(&s, "a"), None);
    }

    #[test]
    fn sleep_then_wake_types_resume_with_program_swap() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        );
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);

        let slept = hub
            .agent_op(&s, &open(None), &AgentOp::Sleep("a".into()), 7)
            .expect("sleep");
        let closes = f.requests_for("session.close_window");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].payload["window_id"], "window:1");
        let a = state_of(&s, "a").unwrap();
        assert_eq!(a.state, RecordState::Asleep);
        assert_eq!((a.window_id, a.block_id), (None, None));
        assert_eq!(
            slept.selected.as_deref(),
            Some("b"),
            "a live neighbour shows"
        );
        assert!(state_of(&s, "b").unwrap().selected);

        let woke = hub
            .agent_op(
                &s,
                &open(Some("claude-work")),
                &AgentOp::Wake("a".into()),
                8,
            )
            .expect("wake");
        let made = f.requests_for("session.new_window");
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].payload["session_id"], "session:old");
        assert_eq!(
            made[0].payload["window_label"], "a",
            "the tab keeps its name"
        );
        assert_eq!(
            made[0].payload["layout"]["block"]["options"]["initial_input"],
            "claude-work --resume aaa\n"
        );
        let a = state_of(&s, "a").unwrap();
        assert_eq!(a.state, RecordState::Live);
        assert_eq!(a.window_id.as_deref(), Some("window:woke"));
        assert!(a.selected && !state_of(&s, "b").unwrap().selected);
        assert_eq!(woke.selected.as_deref(), Some("a"));
        let ids: Vec<&str> = woke.agents.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn close_then_reopen_restores_name_group_position() {
        let f = fake(
            Some("session:old"),
            vec![
                ("window:1", "block:1", "b"),
                ("window:2", "block:2", "alpha"),
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:2"),
            Some("claude --resume aaa"),
        );
        a.name = "alpha".into();
        a.group = Some("g".into());
        let s = store(vec![
            record("b", RecordState::Live, Some("window:1"), None),
            a,
        ]);

        hub.agent_op(
            &s,
            &open(None),
            &AgentOp::Close {
                id: "a".into(),
                confirmed: false,
            },
            7,
        )
        .expect("close");
        let a = state_of(&s, "a").unwrap();
        assert_eq!(a.state, RecordState::Closed);
        assert_eq!(a.closed_at, Some(7));
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        assert_eq!(list.closed.len(), 1);
        assert_eq!(list.closed[0].name, "alpha");
        assert_eq!(list.closed[0].closed_at, 7);
        assert!(list.rows.iter().all(|r| r.id != "a"), "out of the list");

        hub.agent_op(&s, &open(None), &AgentOp::Reopen(None), 9)
            .expect("reopen");
        let made = f.requests_for("session.new_window");
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].payload["window_label"], "alpha");
        assert_eq!(
            made[0].payload["layout"]["block"]["options"]["initial_input"],
            "claude --resume aaa\n"
        );
        let a = state_of(&s, "a").unwrap();
        assert_eq!(a.state, RecordState::Live);
        assert_eq!(a.closed_at, None);
        assert_eq!((a.name.as_str(), a.group.as_deref()), ("alpha", Some("g")));
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        let ids: Vec<&str> = list.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"], "back where it was");
        assert!(list.closed.is_empty());
    }

    #[test]
    fn close_without_resume_needs_a_confirm() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let close = |confirmed| AgentOp::Close {
            id: "a".into(),
            confirmed,
        };

        let got = hub.agent_op(&s, &open(None), &close(false), 7);
        assert_eq!(got, Err(NO_RESUME.to_string()));
        assert!(f.requests_for("session.close_window").is_empty());

        hub.agent_op(&s, &open(None), &close(true), 7)
            .expect("confirmed");
        assert_eq!(f.requests_for("session.close_window").len(), 1);
        assert_eq!(state_of(&s, "a"), None, "gone for good");
    }

    /// The list without the closed tab is stored and shown before Rex answers, which it does
    /// only once the program in the window has exited.
    #[test]
    fn close_shows_before_rex_answers() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let slow = Duration::from_millis(600);
        f.on("session.close_window", move |_, _| {
            Reply::ok(json!({})).after(slow)
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        );
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);
        let close = AgentOp::Close {
            id: "a".into(),
            confirmed: false,
        };

        let started = Instant::now();
        let mut shows = Vec::new();
        hub.agent_op_shown(&s, &open(None), &close, 7, |o| {
            shows.push((started.elapsed(), state_of(&s, "a").unwrap().state, o));
        })
        .expect("close");
        assert!(started.elapsed() >= slow, "waited for Rex");
        assert_eq!(shows.len(), 1);
        let (at, state, opened) = &shows[0];
        assert!(*at < slow / 2, "shown at {at:?}, before Rex answered");
        assert_eq!(*state, RecordState::Closed);
        assert_eq!(
            opened.selected.as_deref(),
            Some("b"),
            "leaned to its neighbour"
        );
        assert_eq!(f.requests_for("session.close_window").len(), 1);
    }

    /// A new agent tab doesn't wait for a close still waiting on Rex (its program exiting), and
    /// never takes the closing window for an agent tab of its own.
    #[test]
    fn new_does_not_wait_for_a_closing_window() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let slow = Duration::from_millis(800);
        f.on("session.close_window", move |_, _| {
            Reply::ok(json!({})).after(slow)
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        );
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);
        let close = AgentOp::Close {
            id: "a".into(),
            confirmed: false,
        };

        let started = Instant::now();
        let (shown_tx, shown_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let closing = scope.spawn(|| {
                hub.agent_op_shown(&s, &open(None), &close, 7, |_| {
                    let _ = shown_tx.send(());
                })
            });
            shown_rx.recv().expect("the close shows");
            hub.agent_op(&s, &open(None), &AgentOp::New(None), 8)
                .expect("new");
            assert!(
                started.elapsed() < slow / 2,
                "new done at {:?}, behind the close",
                started.elapsed()
            );
            closing.join().unwrap().expect("close");
        });
        let records = s.lock().unwrap().records("t");
        assert!(
            !records
                .iter()
                .any(|r| r.id != "a" && r.window_id.as_deref() == Some("window:1")),
            "the closing window adopted: {records:?}"
        );
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Closed);
        assert_eq!(records.len(), 3, "a closed, b, and the new tab");
    }

    /// A close Rex refuses puts the record back as it was, shown, and reports the refusal.
    #[test]
    fn refused_close_puts_the_tab_back() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        f.on("session.close_window", |_, _| {
            Reply::error("internal", "no", 500)
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record("a", RecordState::Live, Some("window:1"), None);
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);
        let close = AgentOp::Close {
            id: "a".into(),
            confirmed: true,
        };

        let mut shows = Vec::new();
        let got = hub.agent_op_shown(&s, &open(None), &close, 7, |o| shows.push(o));
        assert!(got.is_err());
        assert_eq!(shows.len(), 2, "the close, then the tab put back");
        assert_eq!(shows[1].selected.as_deref(), Some("a"));
        let a = state_of(&s, "a").expect("back, though it closes for good");
        assert_eq!(a.state, RecordState::Live);
        assert_eq!(a.window_id.as_deref(), Some("window:1"));
        assert!(a.selected && !state_of(&s, "b").unwrap().selected);
    }

    /// A close Rex is slow to answer (its program slow to exit) was sent: the tab stays closed,
    /// with no error.
    #[test]
    fn timed_out_close_stays_closed() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        f.on("session.close_window", |_, _| {
            Reply::ok(json!({})).after(Duration::from_secs(12))
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        );
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);
        let close = AgentOp::Close {
            id: "a".into(),
            confirmed: false,
        };

        let mut shows = Vec::new();
        let got = hub.agent_op_shown(&s, &open(None), &close, 7, |o| shows.push(o));
        assert_eq!(got, Ok(()));
        assert_eq!(shows.len(), 1, "only the close shown");
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Closed);
    }

    #[test]
    fn rex_closed_window_moves_to_closed() {
        let f = fake(
            Some("session:old"),
            vec![
                ("window:1", "block:1", "a"),
                ("window:2", "block:2", "b"),
                ("window:3", "block:3", "c"),
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut b = record(
            "b",
            RecordState::Live,
            Some("window:2"),
            Some("claude --resume bbb"),
        );
        b.selected = true;
        let s = store(vec![
            record("a", RecordState::Live, Some("window:1"), None),
            b,
            record("c", RecordState::Live, Some("window:3"), None),
        ]);
        hub.agent_op(&s, &open(None), &AgentOp::Refresh, 7)
            .expect("attach");
        assert_eq!(hub.agent_panes("local", "session:old"), ["t"]);

        // Rex.app closes b's window.
        f.push_session_event(
            "session:old",
            "window_closed",
            json!({"window_id": "window:2"}),
        );
        eventually("the closed window to go", || {
            hub.windows("local", "session:old").len() == 2
        });
        let got = hub
            .agent_op(&s, &open(None), &AgentOp::Refresh, 8)
            .expect("refresh");
        let b = state_of(&s, "b").unwrap();
        assert_eq!(b.state, RecordState::Closed);
        assert_eq!(b.closed_at, Some(8));
        assert_eq!(got.selected.as_deref(), Some("a"), "leans up the list");
        assert!(state_of(&s, "a").unwrap().selected && !b.selected);
        let ids: Vec<&str> = got.agents.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
        assert!(f.requests_for("session.new_window").is_empty());
    }

    #[test]
    fn new_agent_is_selected_and_last() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut a = record("a", RecordState::Live, Some("window:1"), None);
        a.selected = true;
        let s = store(vec![
            a,
            record("b", RecordState::Live, Some("window:2"), None),
        ]);

        let got = hub
            .agent_op(&s, &open(None), &AgentOp::New(None), 7)
            .expect("new");
        let made = f.requests_for("session.new_window");
        assert_eq!(made.len(), 1);
        assert_eq!(
            made[0].payload["layout"]["block"]["options"]["initial_input"], "agent\n",
            "types the tab's cmd"
        );
        assert!(
            made[0].payload.get("window_label").is_none(),
            "Rex names it"
        );
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        assert_eq!(list.rows.len(), 3);
        let last = &list.rows[2];
        assert!(last.selected);
        assert!(list.rows[..2].iter().all(|r| !r.selected));
        assert_eq!(got.selected.as_deref(), Some(last.id.as_str()));
        assert_eq!(got.agents[2].1.block_id, "block:woke");
    }

    #[test]
    fn new_agent_in_a_group_is_last_in_it() {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut b = record("b", RecordState::Live, Some("window:2"), None);
        b.group = Some("g".into());
        let s = store(vec![
            record("a", RecordState::Live, Some("window:1"), None),
            b,
        ]);

        hub.agent_op(&s, &open(None), &AgentOp::New(Some("g".into())), 7)
            .expect("new");
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        let rows: Vec<(&str, Option<&str>, bool)> = list
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.group.as_deref(), r.selected))
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ("a", None, false));
        assert_eq!(rows[1], ("b", Some("g"), false));
        assert_eq!((rows[2].1, rows[2].2), (Some("g"), true));
    }

    #[test]
    fn empty_groups_still_list() {
        let mut gone = record("z", RecordState::Closed, None, Some("claude --resume z"));
        gone.group = Some("g".into());
        let s = store(vec![
            record("a", RecordState::Live, Some("window:1"), None),
            gone,
        ]);
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        let groups: Vec<(&str, bool, bool)> = list
            .groups
            .iter()
            .map(|g| (g.name.as_str(), g.folded, g.amber))
            .collect();
        assert_eq!(groups, [("g", false, false)]);
    }

    type Forkable = (
        rex_client::fake::FakeServer,
        tempfile::TempDir,
        std::sync::Mutex<crate::rex::agents::AgentStore>,
    );

    /// Agents `a` (resumable, selected) and `b` in group `g`, then `c` ungrouped, live in
    /// `session:old`.
    fn forkable() -> Forkable {
        let f = fake(
            Some("session:old"),
            vec![
                ("window:1", "block:1", "a"),
                ("window:2", "block:2", "b"),
                ("window:3", "block:3", "c"),
            ],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let mut a = record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        );
        a.selected = true;
        a.group = Some("g".into());
        let mut b = record("b", RecordState::Live, Some("window:2"), None);
        b.group = Some("g".into());
        let c = record("c", RecordState::Live, Some("window:3"), None);
        let s = store(vec![a, b, c]);
        (f, dir, s)
    }

    #[test]
    fn fork_types_the_fork_command_below_the_source() {
        let (f, dir, s) = forkable();
        let (hub, _) = hub(f.endpoint(), &dir);
        let before = state_of(&s, "a").unwrap();

        let got = hub
            .agent_op(&s, &open(None), &AgentOp::Fork("a".into()), 7)
            .expect("fork");
        let made = f.requests_for("session.new_window");
        assert_eq!(made.len(), 1);
        assert_eq!(made[0].payload["session_id"], "session:old");
        assert_eq!(made[0].payload["window_label"], "a fork");
        assert_eq!(
            made[0].payload["layout"]["block"]["options"]["initial_input"],
            "claude --resume aaa --fork-session\n"
        );
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        let names: Vec<&str> = list.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["c", "a", "a fork", "b"],
            "below its source, in its group"
        );
        let fork = &list.rows[2];
        assert_eq!((list.rows[1].depth, fork.depth), (0, 1), "nested under a");
        assert_eq!(fork.group.as_deref(), Some("g"));
        assert!(fork.selected);
        assert_eq!(got.selected.as_deref(), Some(fork.id.as_str()));
        let rec = state_of(&s, &fork.id).unwrap();
        assert_eq!(rec.state, RecordState::Live);
        assert_eq!(rec.resume, None, "it reports its own session");
        assert_eq!(rec.window_id.as_deref(), Some("window:woke"));
        assert_eq!(rec.lineage, ["a"], "forked from a");
        let a = state_of(&s, "a").unwrap();
        assert_eq!(
            (a.state, a.window_id, a.resume),
            (before.state, before.window_id, before.resume),
            "the source is untouched"
        );
        assert!(!a.selected);
    }

    #[test]
    fn forking_a_folded_tab_unfolds_it_so_the_fork_shows() {
        let (f, dir, s) = forkable();
        let mut a = state_of(&s, "a").unwrap();
        a.folded = true;
        s.lock().unwrap().upsert(a);
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.agent_op(&s, &open(None), &AgentOp::Fork("a".into()), 7)
            .expect("fork");
        assert!(!state_of(&s, "a").unwrap().folded);
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        assert!(
            list.rows.iter().all(|r| !r.hidden),
            "the new fork is on screen"
        );
    }

    #[test]
    fn fork_applies_the_configured_resume_program() {
        let (f, dir, s) = forkable();
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.agent_op(
            &s,
            &open(Some("claude-work")),
            &AgentOp::Fork("a".into()),
            7,
        )
        .expect("fork");
        assert_eq!(
            f.requests_for("session.new_window")[0].payload["layout"]["block"]["options"]
                ["initial_input"],
            "claude-work --resume aaa --fork-session\n"
        );
    }

    #[test]
    fn fork_of_an_asleep_agent_in_a_lost_session_creates_it_leaving_the_source_asleep() {
        let f = fake(None, vec![]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record(
            "a",
            RecordState::Asleep,
            None,
            Some("claude --resume aaa"),
        )]);

        let got = hub
            .agent_op(&s, &open(None), &AgentOp::Fork("a".into()), 7)
            .expect("fork");
        let created = f.requests_for("session.create");
        assert_eq!(created.len(), 1);
        assert_eq!(
            created[0].payload["initial_windows"][0]["layout"]["block"]["options"]["initial_input"],
            "claude --resume aaa --fork-session\n"
        );
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(got.agents.len(), 1);
        let recs = s.lock().unwrap().records("t");
        let fork = recs
            .iter()
            .find(|r| r.id != "a")
            .expect("the fork's record");
        assert_eq!(
            (fork.name.as_str(), fork.state),
            ("a fork", RecordState::Live)
        );
        assert_eq!(fork.position, 1, "below its source");
        assert_eq!(got.selected.as_deref(), Some(fork.id.as_str()));
    }

    #[test]
    fn fork_of_a_source_whose_window_just_closed_in_rex_is_refused() {
        // `a`'s window is gone from Rex (closed in Rex.app), so reconcile closes it.
        let f = fake(
            Some("session:old"),
            vec![("window:2", "block:2", "b"), ("window:3", "block:3", "c")],
        );
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);
        let got = hub.agent_op(&s, &open(None), &AgentOp::Fork("a".into()), 7);
        assert_eq!(got, Err(super::NO_AGENT.to_string()));
        assert!(f.requests_for("session.new_window").is_empty());
    }

    #[test]
    fn fork_refusals_make_no_window() {
        let (f, dir, s) = forkable();
        let (hub, _) = hub(f.endpoint(), &dir);
        let mut x = record(
            "x",
            RecordState::Live,
            Some("window:4"),
            Some("codex resume xxx"),
        );
        x.position = 9;
        let mut gone = record("gone", RecordState::Closed, None, Some("claude --resume g"));
        gone.position = 10;
        {
            let mut st = s.lock().unwrap();
            st.upsert(x);
            st.upsert(gone);
        }
        for (id, why) in [
            ("b", NO_RESUME),
            ("x", crate::rex::agents::CANT_FORK),
            ("gone", super::NO_AGENT),
            ("nope", super::NO_AGENT),
        ] {
            let got = hub.agent_op(&s, &open(None), &AgentOp::Fork(id.into()), 7);
            assert_eq!(got, Err(why.to_string()), "{id}");
        }
        assert!(f.requests_for("session.new_window").is_empty());
        assert!(f.requests_for("session.create").is_empty());
    }

    #[test]
    fn a_new_agent_in_a_lost_session_recreates_it_typing_cmd() {
        let f = fake(None, vec![]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);

        let got = hub
            .agent_op(&s, &open(None), &AgentOp::New(None), 7)
            .expect("new");
        assert_eq!(f.requests_for("session.create").len(), 1);
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(got.agents.len(), 1);
        assert_eq!(got.agents[0].1.block_id, "block:new");
        assert_ne!(got.selected.as_deref(), Some("a"));
    }

    #[test]
    fn agent_list_shows_status_groups_and_the_closed_fold() {
        use crate::rex::windows::{AgentState, BlockStatus};
        let mut a = record("a", RecordState::Live, Some("window:1"), None);
        a.selected = true;
        let mut b = record(
            "b",
            RecordState::Live,
            Some("window:2"),
            Some("codex resume b"),
        );
        b.group = Some("g".into());
        let mut c = record("c", RecordState::Asleep, None, Some("claude --resume c"));
        c.group = Some("g".into());
        let d = record("d", RecordState::Live, Some("window:4"), None);
        let mut e = record("e", RecordState::Closed, None, Some("claude --resume e"));
        e.closed_at = Some(3);
        let mut f = record("f", RecordState::Closed, None, Some("claude --resume f"));
        f.closed_at = Some(5);
        let s = store(vec![a, b, c, d, e, f]);
        s.lock().unwrap().set_folded("t", "g", true);
        let status = |block: &str| match block {
            "block:1" => Some(BlockStatus {
                state: AgentState::Blocked,
                kind: None,
                msg: Some("needs you".into()),
                title: Some("t1".into()),
                asked: Some("fix it".into()),
                answered: Some("b".into()),
                said: Some("Fixed.".into()),
                topic: Some("Parser quoting".into()),
                story: Some("Parser quoting ✓".into()),
                needs: Some("Pick a or b".into()),
                background: None,
                cache: None,
                prompt: None,
                at: None,
            }),
            "block:2" => Some(BlockStatus {
                state: AgentState::Done,
                kind: None,
                msg: None,
                title: Some("finished".into()),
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
            }),
            _ => None,
        };
        let list = agent_list("t", &s.lock().unwrap(), &Attention::default(), status);
        assert_eq!(list.tab_id, "t");
        let rows: Vec<(&str, &str, Option<&str>)> = list
            .rows
            .iter()
            .map(|r| (r.id.as_str(), r.state, r.context.as_deref()))
            .collect();
        assert_eq!(
            rows,
            [
                ("a", "blocked", Some("needs you")),
                ("d", "idle", None),
                ("b", "done", Some("finished")),
                ("c", "asleep", None),
            ],
            "ungrouped above the groups"
        );
        let summary: Vec<[Option<&str>; 7]> = list
            .rows
            .iter()
            .map(|r| {
                [
                    r.asked.as_deref(),
                    r.answered.as_deref(),
                    r.doing.as_deref(),
                    r.said.as_deref(),
                    r.topic.as_deref(),
                    r.story.as_deref(),
                    r.needs.as_deref(),
                ]
            })
            .collect();
        assert_eq!(
            summary,
            [
                [
                    Some("fix it"),
                    Some("b"),
                    Some("needs you"),
                    Some("Fixed."),
                    Some("Parser quoting"),
                    Some("Parser quoting ✓"),
                    Some("Pick a or b"),
                ],
                [None; 7],
                [None; 7],
                [None; 7],
            ],
            "a live row's own words; an asleep one has none"
        );
        assert!(list.rows[0].selected);
        assert!(!list.rows[0].can_sleep);
        assert_eq!(list.rows[0].sleep_reason.as_deref(), Some(NO_RESUME));
        assert!(list.rows[2].can_sleep && list.rows[2].sleep_reason.is_none());
        assert!(!list.rows[3].can_sleep, "already asleep");
        let fork: Vec<(bool, Option<&str>)> = list
            .rows
            .iter()
            .map(|r| (r.can_fork, r.fork_reason.as_deref()))
            .collect();
        assert_eq!(
            fork,
            [
                (false, Some(NO_RESUME)),
                (false, Some(NO_RESUME)),
                (false, Some(crate::rex::agents::CANT_FORK)),
                (true, None),
            ],
            "an asleep agent forks too"
        );
        assert_eq!(list.groups.len(), 1);
        assert_eq!(list.groups[0].name, "g");
        assert!(list.groups[0].folded && !list.groups[0].amber);
        let closed: Vec<&str> = list.closed.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(closed, ["f", "e"], "most recent first");

        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(v["tabId"], "t");
        assert_eq!(v["rows"][0]["canSleep"], false);
        assert_eq!(v["rows"][0]["sleepReason"], NO_RESUME);
        assert_eq!(v["closed"][0]["closedAt"], 5);
        assert_eq!(v["groups"][0]["amber"], false);
    }

    #[test]
    fn needs_background_and_cache_hidden_while_working() {
        use crate::rex::windows::{AgentState, BlockStatus};
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let needs = |state: AgentState| {
            let status = |_: &str| {
                Some(BlockStatus {
                    state,
                    kind: None,
                    msg: None,
                    title: None,
                    asked: None,
                    answered: None,
                    said: None,
                    topic: None,
                    story: None,
                    needs: Some("Pick a or b".into()),
                    background: Some("2 shells".into()),
                    cache: Some("1794445729".into()),
                    prompt: None,
                    at: None,
                })
            };
            let row =
                agent_list("t", &s.lock().unwrap(), &Attention::default(), status).rows[0].clone();
            (row.needs, row.background, row.cache)
        };
        let shown = (
            Some("Pick a or b".into()),
            Some("2 shells".into()),
            Some(1794445729),
        );
        assert_eq!(needs(AgentState::Done), shown);
        assert_eq!(needs(AgentState::Idle), shown);
        assert_eq!(
            needs(AgentState::Working),
            (None, None, None),
            "the last turn's question, background and cache"
        );
    }

    #[test]
    fn blocked_row_names_what_it_waits_on() {
        use crate::rex::windows::{AgentState, BlockStatus, BlockedKind};
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let row = |kind: Option<BlockedKind>| {
            let status = |_: &str| {
                Some(BlockStatus {
                    state: AgentState::Blocked,
                    kind,
                    msg: None,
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
                    at: None,
                })
            };
            agent_list("t", &s.lock().unwrap(), &Attention::default(), status).rows[0].blocked_kind
        };
        assert_eq!(row(Some(BlockedKind::Permission)), Some("permission"));
        assert_eq!(row(Some(BlockedKind::Question)), Some("question"));
        assert_eq!(row(Some(BlockedKind::Auth)), Some("auth"));
        assert_eq!(row(None), None);
    }

    use crate::rex::windows::{AgentState, BlockStatus};

    /// Every live block in `state`, its root record reported at stamp `at`; `block:1` reports
    /// nothing.
    fn finished(state: AgentState, at: &str) -> impl Fn(&str) -> Option<BlockStatus> + '_ {
        move |block: &str| {
            (block != "block:1").then(|| BlockStatus {
                state,
                kind: None,
                msg: None,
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
                at: Some(at.into()),
            })
        }
    }

    #[test]
    fn an_unseen_finish_ambers_its_group() {
        let mut a = record("a", RecordState::Live, Some("window:1"), None);
        a.group = Some("g".into());
        let mut b = record("b", RecordState::Live, Some("window:2"), None);
        b.group = Some("g".into());
        let mut c = record("c", RecordState::Live, Some("window:3"), None);
        c.group = Some("h".into());
        c.seen = Some("t1".into());
        let s = store(vec![a, b, c]);
        let mut att = Attention::default();
        let amber = |att: &Attention, status| -> Vec<(String, bool)> {
            agent_list("t", &s.lock().unwrap(), att, status)
                .groups
                .into_iter()
                .map(|g| (g.name, g.amber))
                .collect()
        };
        assert_eq!(
            amber(&att, finished(AgentState::Done, "t1")),
            [("g".into(), true), ("h".into(), false)],
            "b's finish unseen; c saw it"
        );
        assert!(s.lock().unwrap().set_seen("t", "b", "t1"));
        assert!(!s.lock().unwrap().set_seen("t", "b", "t1"), "seen already");
        assert_eq!(
            amber(&att, finished(AgentState::Done, "t1")),
            [("g".into(), false), ("h".into(), false)]
        );
        assert_eq!(
            amber(&att, finished(AgentState::Blocked, "t1")),
            [("g".into(), true), ("h".into(), true)],
            "blocked needs you, seen or not"
        );
        att.dismiss("block:2");
        assert_eq!(
            amber(&att, finished(AgentState::Blocked, "t1")),
            [("g".into(), false), ("h".into(), true)],
            "a closing tab needs nothing"
        );
    }

    #[test]
    fn a_row_carries_the_stamp_of_its_unseen_finish() {
        let b = record("b", RecordState::Live, Some("window:2"), None);
        let mut c = record("c", RecordState::Live, Some("window:3"), None);
        c.seen = Some("t1".into());
        let d = record("d", RecordState::Asleep, None, None);
        let s = store(vec![b, c, d]);
        let att = Attention::default();
        let unseen = |status| -> Vec<Option<String>> {
            agent_list("t", &s.lock().unwrap(), &att, status)
                .rows
                .into_iter()
                .map(|r| r.unseen)
                .collect()
        };
        assert_eq!(
            unseen(finished(AgentState::Done, "t1")),
            [Some("t1".into()), None, None],
            "b unseen; c seen; d asleep"
        );
        s.lock().unwrap().set_seen("t", "b", "t1");
        assert_eq!(unseen(finished(AgentState::Done, "t1")), [None, None, None]);
        assert_eq!(
            unseen(finished(AgentState::Done, "t2")),
            [Some("t2".into()), Some("t2".into()), None],
            "a later finish"
        );
        assert_eq!(
            unseen(finished(AgentState::Error, "t2")),
            [Some("t2".into()), Some("t2".into()), None],
            "error reads as done"
        );
        assert_eq!(
            unseen(finished(AgentState::Blocked, "t2")),
            [None, None, None],
            "blocked keeps its own dot"
        );
        assert_eq!(
            unseen(finished(AgentState::Working, "t2")),
            [None, None, None]
        );
    }

    /// A fake listing `session:old` (tab `t`'s main pane, windows `window:1` and `window:2`),
    /// with `split`, `session:split` mapped to `t`'s split, and `extra` unowned sessions,
    /// with `t`'s main pane attached, so the hub follows its windows.
    fn server_with(
        split: bool,
        extra: &[(&'static str, &'static str)],
        records: Vec<crate::rex::agents::AgentRecord>,
    ) -> (
        rex_client::fake::FakeServer,
        tempfile::TempDir,
        crate::rex::RexHub,
        std::sync::Mutex<crate::rex::agents::AgentStore>,
    ) {
        let f = fake(
            Some("session:old"),
            vec![("window:1", "block:1", "a"), ("window:2", "block:2", "b")],
        );
        let mut listed = vec![json!({"session_id": "session:old", "label": "t · main"})];
        if split {
            listed.push(json!({"session_id": "session:split", "label": "t · split"}));
        }
        for (id, label) in extra {
            listed.push(json!({"session_id": id, "label": label}));
        }
        f.reply("session.attach_all", json!({ "sessions": listed }));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rex-sessions.json");
        map(&path, "session:old");
        if split {
            crate::rex::store::RexStore::load(path).set(
                &crate::registry::secondary_id("t"),
                Some(crate::rex::store::PaneRecord {
                    server: "local".into(),
                    session_id: "session:split".into(),
                    instance: None,
                }),
            );
        }
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(records);
        hub.agent_op(&s, &open(None), &AgentOp::Refresh, 7)
            .expect("attach");
        (f, dir, hub, s)
    }

    fn title(key: &str) -> Option<String> {
        (key == "t").then(|| "Proj".to_owned())
    }

    #[test]
    fn plan_lists_terminal_shells_unresumable_agents_and_unowned_sessions_as_losses() {
        use super::{LossItem, LossKind};
        let (_f, _dir, hub, s) = server_with(
            true,
            &[("session:phone", "phone")],
            vec![
                record(
                    "a",
                    RecordState::Live,
                    Some("window:1"),
                    Some("claude --resume aaa"),
                ),
                record("b", RecordState::Live, Some("window:2"), None),
                record("c", RecordState::Asleep, None, Some("claude --resume ccc")),
                record("d", RecordState::Closed, None, Some("claude --resume ddd")),
            ],
        );

        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(plan.sleep, ["a"], "only a live, resumable agent sleeps");
        let item = |kind, name: &str| LossItem {
            kind,
            name: name.into(),
        };
        assert_eq!(
            plan.lose,
            [
                item(LossKind::Agent, "Proj · b"),
                item(LossKind::Session, "phone"),
            ],
            "the scratch column ends unlisted"
        );
        let v = serde_json::to_value(&plan.lose[1]).unwrap();
        assert_eq!(v, json!({"kind": "session", "name": "phone"}));
    }

    #[test]
    fn plan_reads_the_windows_of_a_session_the_hub_doesnt_follow() {
        use super::{LossItem, LossKind};
        let f = fake(Some("session:old"), vec![]);
        let read = crate::rex::agent_open::tests::view(
            "session:old",
            &[
                ("window:1", "block:1", "a"),
                ("window:9", "block:9", "stray"),
            ],
        );
        f.reply("session.view", read["view"].clone());
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.connect("local").expect("connect");
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);

        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(f.requests_for("session.view").len(), 1);
        assert_eq!(plan.sleep, ["a"]);
        assert_eq!(
            plan.lose,
            [LossItem {
                kind: LossKind::Agent,
                name: "Proj · stray".into(),
            }],
            "a window no record knows still ends"
        );
        assert_eq!(
            state_of(&s, "a").unwrap().state,
            RecordState::Live,
            "planning changes no record"
        );
    }

    #[test]
    fn nothing_unrecoverable_skips_confirm() {
        let (_f, _dir, hub, s) = server_with(
            false,
            &[],
            vec![
                record(
                    "a",
                    RecordState::Live,
                    Some("window:1"),
                    Some("claude --resume aaa"),
                ),
                record(
                    "b",
                    RecordState::Live,
                    Some("window:2"),
                    Some("codex resume bbb"),
                ),
            ],
        );
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(plan.sleep, ["a", "b"]);
        assert!(plan.lose.is_empty());
        assert!(
            plan.unconfirmed(&[]).is_empty(),
            "goes ahead without asking"
        );

        let (_f, _dir, hub, s) = server_with(
            true,
            &[("session:phone", "phone")],
            vec![record(
                "a",
                RecordState::Live,
                Some("window:1"),
                Some("claude --resume aaa"),
            )],
        );
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        let named: Vec<String> = plan.lose.iter().map(|l| l.name.clone()).collect();
        assert!(plan.unconfirmed(&named).is_empty(), "every loss confirmed");
        let fewer = &named[..named.len() - 1];
        assert_eq!(
            plan.unconfirmed(fewer).len(),
            1,
            "a loss not confirmed asks again"
        );
    }

    #[test]
    fn an_update_restores_a_window_tab_only_if_untouched() {
        let was = super::WasActive {
            window: "w".into(),
            tab: "rex".into(),
            leaned: Some("plain".into()),
        };
        assert!(super::restores(&was, true, Some("plain")));
        assert!(
            !super::restores(&was, true, Some("other")),
            "a tab the user picked meanwhile stays"
        );
        assert!(
            !super::restores(&was, false, Some("plain")),
            "gone from the window"
        );
        let blank = super::WasActive {
            leaned: None,
            ..was
        };
        assert!(super::restores(&blank, true, None));
        assert!(!super::restores(&blank, true, Some("plain")));
    }

    #[test]
    fn the_update_wakes_failing_share_one_message() {
        use super::{wake_failures_message as msg, Wakes};
        assert_eq!(msg(&[], Wakes::Updated), None);
        assert_eq!(
            msg(&["gone".into()], Wakes::Updated).as_deref(),
            Some("couldn't wake an agent after the Rex update: gone")
        );
        assert_eq!(
            msg(&["a".into(), "b".into(), "c".into()], Wakes::Updated).as_deref(),
            Some("couldn't wake 3 agents after the Rex update: a")
        );
        assert_eq!(
            msg(&["a".into(), "b".into()], Wakes::PutBack).as_deref(),
            Some("couldn't wake 2 agents after the cancelled update: a"),
            "a put-back names no update that happened"
        );
        assert_eq!(
            msg(&["gone".into()], Wakes::PutBack).as_deref(),
            Some("couldn't wake an agent after the cancelled update: gone")
        );
    }

    #[test]
    fn confirm_payload_for_an_update_asks_to_update() {
        use super::{confirm_payload, Asleep, LossItem, LossKind, SleepPlan};
        let plan = SleepPlan {
            sleep: vec!["a".into()],
            lose: vec![LossItem {
                kind: LossKind::Session,
                name: "phone".into(),
            }],
        };
        let p = confirm_payload("w", Asleep::Update("local"), &plan);
        assert_eq!(p["update"], json!(true));
        assert_eq!(p["server"], json!("local"));
        assert_eq!(p["label"], json!("w"));
        assert_eq!(p["losses"][0]["name"], json!("phone"));
        assert_eq!(
            p["head"],
            json!("Update Rex server local? Agents sleep and wake on the new server.")
        );
        let sleep = confirm_payload("w", Asleep::Server("local"), &plan);
        assert!(sleep.get("update").is_none(), "a sleep confirm sleeps");
        assert_eq!(sleep["head"], json!("Sleep Rex server local?"));
    }

    #[test]
    fn sleep_server_records_then_stops() {
        use std::sync::{Arc, Mutex};
        let (f, _dir, hub, s) = server_with(
            false,
            &[],
            vec![
                record(
                    "a",
                    RecordState::Live,
                    Some("window:1"),
                    Some("claude --resume aaa"),
                ),
                record(
                    "b",
                    RecordState::Live,
                    Some("window:2"),
                    Some("codex resume bbb"),
                ),
            ],
        );
        let s = Arc::new(s);
        let at_stop: Arc<Mutex<Option<Vec<RecordState>>>> = Arc::default();
        let (seen, store) = (at_stop.clone(), s.clone());
        f.on("server.stop", move |_, _| {
            let states = store
                .lock()
                .unwrap()
                .records("t")
                .into_iter()
                .map(|r| r.state)
                .collect();
            *seen.lock().unwrap() = Some(states);
            rex_client::fake::Reply::ok(json!({}))
        });

        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(
            hub.sleep_server(&s, "local", &plan, &title)
                .expect("sleep server"),
            super::Slept::Done
        );

        assert_eq!(
            *at_stop.lock().unwrap(),
            Some(vec![RecordState::Asleep, RecordState::Asleep]),
            "asleep before the stop"
        );
        let methods: Vec<String> = f
            .requests()
            .into_iter()
            .map(|r| r.method)
            .filter(|m| m == "session.close_window" || m == "server.stop")
            .collect();
        assert_eq!(
            methods,
            [
                "session.close_window",
                "session.close_window",
                "server.stop"
            ]
        );
        let a = state_of(&s, "a").unwrap();
        assert_eq!((a.window_id, a.block_id), (None, None));
        assert!(
            hub.live_sessions("local").is_empty(),
            "its sessions are gone"
        );
        assert!(!hub.session_alive("t"));
    }

    #[test]
    fn a_stopped_server_reads_as_gone_until_a_tab_opens_it() {
        let (f, _dir, hub, s) = server_with(
            true,
            &[("session:phone", "phone")],
            vec![record(
                "a",
                RecordState::Live,
                Some("window:1"),
                Some("claude --resume aaa"),
            )],
        );
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(
            hub.sleep_server(&s, "local", &plan, &title)
                .expect("sleep server"),
            super::Slept::Done
        );
        assert!(f.stopped());
        assert_eq!(f.wait_control_connections(0, Duration::from_secs(5)), 0);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(hub.servers(), ["local"], "heard, with nothing on it");
        assert!(hub.live_sessions("local").is_empty());
        assert_eq!(hub.stoppable("local"), Err(super::NOT_RUNNING));
        assert!(hub.agent_panes("local", "session:old").is_empty());
    }

    #[test]
    fn a_window_opened_after_the_plan_asks_again_instead_of_stopping() {
        use super::{LossItem, LossKind, Slept};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let f = fake(Some("session:old"), vec![]);
        let reads = AtomicUsize::new(0);
        f.on("session.view", move |_, _| {
            let windows: &[(&str, &str, &str)] = match reads.fetch_add(1, Ordering::SeqCst) {
                0 => &[("window:1", "block:1", "a")],
                _ => &[("window:9", "block:9", "stray")],
            };
            let read = crate::rex::agent_open::tests::view("session:old", windows);
            rex_client::fake::Reply::ok(read["view"].clone())
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.connect("local").expect("connect");
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);

        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert!(plan.lose.is_empty(), "nothing to confirm at first");
        let got = hub
            .sleep_server(&s, "local", &plan, &title)
            .expect("sleep server");

        assert_eq!(
            got,
            Slept::Unconfirmed(super::SleepPlan {
                sleep: vec![],
                lose: vec![LossItem {
                    kind: LossKind::Agent,
                    name: "Proj · stray".into(),
                }],
            })
        );
        assert!(f.requests_for("server.stop").is_empty(), "nothing stops");
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(hub.stoppable("local"), Ok(()));
    }

    #[test]
    fn a_refused_stop_leaves_the_agents_asleep_and_the_server_listed() {
        let (f, _dir, hub, s) = server_with(
            false,
            &[],
            vec![record(
                "a",
                RecordState::Live,
                Some("window:1"),
                Some("claude --resume aaa"),
            )],
        );
        f.fail("server.stop", "forbidden", "local socket only", 403);
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert!(hub.sleep_server(&s, "local", &plan, &title).is_err());
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(hub.live_sessions("local").len(), 1);
        assert_eq!(hub.stoppable("local"), Ok(()));
    }

    // The local socket, as a link to a fake server's: a stopped fake removes its socket, so the
    // link dangles until `restarting_autostart` points it at a new fake, as Rex.app's start does.
    thread_local! {
        static UPDATE_LINK: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
        static UPDATE_STARTED: std::cell::RefCell<Vec<rex_client::fake::FakeServer>> =
            const { std::cell::RefCell::new(Vec::new()) };
        static UPDATE_STARTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn restarting_autostart(_: Duration) -> Result<(), rex_client::RexError> {
        UPDATE_STARTS.set(UPDATE_STARTS.get() + 1);
        let f = fake(Some("session:old"), vec![]);
        UPDATE_LINK.with_borrow(|link| {
            let link = link.as_ref().expect("an update link");
            assert!(!link.exists(), "started only once the old server is gone");
            let _ = std::fs::remove_file(link);
            std::os::unix::fs::symlink(f.socket_path(), link).expect("link the new server");
        });
        UPDATE_STARTED.with_borrow_mut(|started| started.push(f));
        Ok(())
    }

    fn failing_autostart(_: Duration) -> Result<(), rex_client::RexError> {
        UPDATE_STARTS.set(UPDATE_STARTS.get() + 1);
        Err(rex_client::RexError::Protocol("Rex.app is missing".into()))
    }

    fn update_starts() -> usize {
        UPDATE_STARTS.get()
    }

    /// The `(running, bundled)` builds an update goes between.
    fn builds() -> (
        crate::rex::server::ServerBuild,
        crate::rex::server::ServerBuild,
    ) {
        let b = |v: &str, t: &str| crate::rex::server::ServerBuild {
            version: v.into(),
            built_at: t.into(),
        };
        (
            b("old", "2026-01-01T00:00:00Z"),
            b("new", "2026-02-01T00:00:00Z"),
        )
    }

    /// [`server_with`]'s one-agent server behind a linked socket, on a hub running `autostart`;
    /// tab `t` attached when `follow`, so the hub follows its windows, else only connected.
    fn updatable(
        autostart: fn(Duration) -> Result<(), rex_client::RexError>,
        follow: bool,
    ) -> (
        rex_client::fake::FakeServer,
        tempfile::TempDir,
        crate::rex::RexHub,
        std::sync::Mutex<crate::rex::agents::AgentStore>,
    ) {
        UPDATE_STARTED.with_borrow_mut(Vec::clear);
        UPDATE_STARTS.set(0);
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("server.sock");
        std::os::unix::fs::symlink(f.socket_path(), &link).unwrap();
        UPDATE_LINK.with_borrow_mut(|l| *l = Some(link.clone()));
        let path = dir.path().join("rex-sessions.json");
        map(&path, "session:old");
        let info = rex_client::ClientInfo {
            kind: "app",
            name: "warden-test".into(),
            version: "0.0.0".into(),
        };
        let hub = crate::rex::RexHub::for_test_autostart(
            path,
            info,
            rex_client::Endpoint::Unix(link),
            autostart,
        );
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);
        if follow {
            hub.agent_op(&s, &open(None), &AgentOp::Refresh, 7)
                .expect("attach");
        } else {
            hub.connect("local").expect("connect");
        }
        (f, dir, hub, s)
    }

    #[test]
    fn update_server_stops_then_reconnects() {
        let (f, _dir, hub, s) = updatable(restarting_autostart, true);
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert_eq!(
            hub.update_server(&s, "local", &plan, &title, &builds())
                .expect("update server"),
            super::Slept::Done
        );
        let methods: Vec<String> = f
            .requests()
            .into_iter()
            .map(|r| r.method)
            .filter(|m| m == "session.close_window" || m == "server.stop")
            .collect();
        assert_eq!(methods, ["session.close_window", "server.stop"]);
        assert!(f.stopped());
        assert_eq!(update_starts(), 1, "Rex.app's server started once");
        assert_eq!(hub.stoppable("local"), Ok(()), "connected to the new one");
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
    }

    #[test]
    fn update_server_start_failure_leaves_agents_asleep() {
        let (f, _dir, hub, s) = updatable(failing_autostart, true);
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert!(hub
            .update_server(&s, "local", &plan, &title, &builds())
            .is_err());
        assert!(f.stopped());
        assert_eq!(update_starts(), 1);
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(hub.stoppable("local"), Err(super::NOT_RUNNING));
        assert!(
            !hub.inner.lock().stopping.contains("local"),
            "a later connection is followed again"
        );
    }

    #[test]
    fn update_server_whose_old_server_stays_starts_nothing() {
        let (f, _dir, hub, s) = updatable(restarting_autostart, true);
        // Replies, but keeps serving: the old server never goes away.
        f.on("server.stop", |_, _| Reply::ok(json!({})));
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        let got = hub.update_server(&s, "local", &plan, &title, &builds());
        assert_eq!(got, Err(super::StopFailed::StillStopping));
        assert_eq!(
            got.unwrap_err().to_string(),
            "the old server hasn't stopped yet; open a Rex tab to start it once it has"
        );
        assert!(!hub.inner.lock().stopping.contains("local"));
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert_eq!(update_starts(), 0, "nothing starts over the old server");
    }

    #[test]
    fn update_server_names_an_idle_agent_with_background_work_as_interrupted() {
        use super::{LossItem, LossKind};
        let (f, _dir, hub, s) = updatable(restarting_autostart, true);
        for (id, record) in [
            (
                "",
                json!({"state": "working", "updated_at": "2026-10-28T00:00:02Z"}),
            ),
            (
                "warden/background",
                json!({"state": "idle", "msg": "1 shell", "updated_at": "2026-10-28T00:00:02Z"}),
            ),
        ] {
            f.push_block_event(
                "session:old",
                "block:1",
                "program_status_changed",
                json!({"id": id, "record": record, "reason": "report"}),
            );
        }
        eventually("idle with background work", || {
            hub.block_status("block:1")
                .is_some_and(|b| b.background.is_some())
        });
        assert_eq!(
            hub.block_status("block:1").map(|b| b.state),
            Some(crate::rex::windows::AgentState::Idle)
        );
        let plan = hub.plan_server_update(&s, "local", &title).expect("plan");
        assert_eq!(
            plan.lose,
            vec![LossItem {
                kind: LossKind::Interrupted,
                name: "Proj · a".into(),
            }]
        );
    }

    #[test]
    fn update_server_asks_again_for_an_agent_that_started_a_turn_with_nothing_slept() {
        use super::{LossItem, LossKind, Slept};
        let (f, _dir, hub, s) = updatable(restarting_autostart, true);
        let plan = hub.plan_server_update(&s, "local", &title).expect("plan");
        assert!(plan.lose.is_empty(), "idle at first");
        f.push_block_event(
            "session:old",
            "block:1",
            "program_status_changed",
            json!({"id": "", "record": {"state": "working",
                   "updated_at": "2026-10-28T00:00:02Z"}, "reason": "report"}),
        );
        eventually("working", || {
            hub.block_status("block:1").map(|b| b.state)
                == Some(crate::rex::windows::AgentState::Working)
        });
        let got = hub
            .update_server(&s, "local", &plan, &title, &builds())
            .expect("update server");
        assert_eq!(
            got,
            Slept::Unconfirmed(super::SleepPlan {
                sleep: vec!["a".into()],
                lose: vec![LossItem {
                    kind: LossKind::Interrupted,
                    name: "Proj · a".into(),
                }],
            })
        );
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Live);
        assert!(f.requests_for("session.close_window").is_empty());
        assert!(f.requests_for("server.stop").is_empty());
        // Sleep Server's plan of the same server names no turn.
        let sleep = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert!(sleep.lose.is_empty());
    }

    #[test]
    fn update_server_unconfirmed_stops_nothing() {
        use super::{LossItem, LossKind, Slept};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (f, _dir, hub, s) = updatable(restarting_autostart, false);
        let reads = AtomicUsize::new(0);
        f.on("session.view", move |_, _| {
            let windows: &[(&str, &str, &str)] = match reads.fetch_add(1, Ordering::SeqCst) {
                0 => &[("window:1", "block:1", "a")],
                _ => &[("window:9", "block:9", "stray")],
            };
            let read = crate::rex::agent_open::tests::view("session:old", windows);
            Reply::ok(read["view"].clone())
        });
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        assert!(plan.lose.is_empty(), "nothing to confirm at first");
        let got = hub
            .update_server(&s, "local", &plan, &title, &builds())
            .expect("update server");
        assert_eq!(
            got,
            Slept::Unconfirmed(super::SleepPlan {
                sleep: vec![],
                lose: vec![LossItem {
                    kind: LossKind::Agent,
                    name: "Proj · stray".into(),
                }],
            })
        );
        assert!(f.requests_for("server.stop").is_empty(), "nothing stops");
        assert_eq!(update_starts(), 0, "nothing starts");
        assert_eq!(hub.stoppable("local"), Ok(()));
    }

    /// Tab `t`'s two pane keys: its main pane and its split.
    fn t_panes() -> Vec<String> {
        vec!["t".into(), crate::registry::secondary_id("t")]
    }

    #[test]
    fn plan_project_lists_its_unresumable_agents_only() {
        use super::{LossItem, LossKind};
        let (_f, _dir, hub, s) = server_with(
            true,
            &[("session:phone", "phone")],
            vec![
                record(
                    "a",
                    RecordState::Live,
                    Some("window:1"),
                    Some("claude --resume aaa"),
                ),
                record("b", RecordState::Live, Some("window:2"), None),
            ],
        );
        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        assert_eq!(plan.sleep, ["a"]);
        let item = |kind, name: &str| LossItem {
            kind,
            name: name.into(),
        };
        assert_eq!(
            plan.lose,
            [item(LossKind::Agent, "Proj · b")],
            "its scratch column and another project's session are no loss"
        );
    }

    #[test]
    fn sleep_project_sleeps_then_destroys() {
        use std::sync::{Arc, Mutex};
        let (f, _dir, hub, s) = server_with(
            false,
            &[],
            vec![
                record(
                    "a",
                    RecordState::Live,
                    Some("window:1"),
                    Some("claude --resume aaa"),
                ),
                record(
                    "b",
                    RecordState::Live,
                    Some("window:2"),
                    Some("codex resume bbb"),
                ),
            ],
        );
        let s = Arc::new(s);
        let at_destroy: Arc<Mutex<Option<Vec<RecordState>>>> = Arc::default();
        let (seen, store) = (at_destroy.clone(), s.clone());
        f.on("session.destroy", move |_, _| {
            let states = store
                .lock()
                .unwrap()
                .records("t")
                .into_iter()
                .map(|r| r.state)
                .collect();
            *seen.lock().unwrap() = Some(states);
            rex_client::fake::Reply::ok(json!({}))
        });

        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        assert_eq!(
            hub.sleep_project(&s, "local", &t_panes(), &plan, &title)
                .expect("sleep project"),
            super::Slept::Done
        );
        assert_eq!(
            *at_destroy.lock().unwrap(),
            Some(vec![RecordState::Asleep, RecordState::Asleep]),
            "asleep before the session ends"
        );
        assert_eq!(f.requests_for("session.destroy").len(), 1);
        assert!(f.requests_for("server.stop").is_empty());
        let states: Vec<RecordState> = s
            .lock()
            .unwrap()
            .records("t")
            .into_iter()
            .map(|r| r.state)
            .collect();
        assert_eq!(states, [RecordState::Asleep, RecordState::Asleep]);
        assert!(!hub.session_alive("t"));
    }

    #[test]
    fn sleep_window_sleeps_every_project_on_a_server() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        f.reply(
            "session.attach_all",
            json!({"sessions": [
                {"session_id": "session:old", "label": "t · main"},
                {"session_id": "session:u", "label": "u · split"},
                {"session_id": "session:v", "label": "v · split"},
            ]}),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rex-sessions.json");
        map(&path, "session:old");
        let mut mapped = crate::rex::store::RexStore::load(path);
        for tab in ["u", "v"] {
            mapped.set(
                &crate::registry::secondary_id(tab),
                Some(crate::rex::store::PaneRecord {
                    server: "local".into(),
                    session_id: format!("session:{tab}"),
                    instance: None,
                }),
            );
        }
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);
        hub.agent_op(&s, &open(None), &AgentOp::Refresh, 7)
            .expect("attach");
        let tabs = ["t", "u"].map(|id| rex_tab(id, "local"));
        let (planned, failed) = super::plan_tabs(&tabs, |t| {
            hub.plan_project_sleep(&s, &t.server, &t.panes, &title)
        });
        assert!(failed.is_empty());
        assert_eq!(planned[0].plan.sleep, ["a"]);
        let (again, failed) = super::sleep_tabs(&planned, |t| {
            hub.sleep_project(&s, &t.tab.server, &t.tab.panes, &t.plan, &title)
        });
        assert!(again.is_empty() && failed.is_empty());
        assert_eq!(f.requests_for("session.destroy").len(), 2);
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
        assert!(!hub.tab_alive("t") && !hub.tab_alive("u"));
        assert!(hub.tab_alive("v"), "a tab not in the window runs on");
    }

    fn rex_tab(id: &str, server: &str) -> crate::registry::RexTab {
        crate::registry::RexTab {
            id: id.into(),
            title: id.to_uppercase(),
            server: server.into(),
            panes: vec![id.into(), crate::registry::secondary_id(id)],
        }
    }

    #[test]
    fn a_server_that_is_down_is_named_and_the_others_still_sleep() {
        use super::{plan_tabs, sleep_tabs, window_failures_message, SleepPlan, Slept};
        use std::cell::RefCell;
        let tabs = [
            rex_tab("a", "box"),
            rex_tab("b", "local"),
            rex_tab("c", "box"),
            rex_tab("d", "local"),
        ];
        let asked = RefCell::new(Vec::new());
        let (planned, mut failed) = plan_tabs(&tabs, |t| {
            asked.borrow_mut().push(t.id.clone());
            match t.server.as_str() {
                "box" => Err(rex_client::RexError::Unreachable),
                _ => Ok(SleepPlan::default()),
            }
        });
        assert_eq!(*asked.borrow(), ["a", "b", "d"], "box is asked once");
        let slept = RefCell::new(Vec::new());
        let (again, more) = sleep_tabs(&planned, |t| {
            slept.borrow_mut().push(t.tab.id.clone());
            match t.tab.id.as_str() {
                "b" => Err(rex_client::RexError::Protocol("busy".into())),
                _ => Ok(Slept::Done),
            }
        });
        assert_eq!(*slept.borrow(), ["b", "d"], "one failing stops no other");
        assert!(again.is_empty());
        failed.extend(more);
        assert_eq!(
            window_failures_message(&failed).as_deref(),
            Some(
                "couldn't sleep A, C on Rex server box: Rex server unreachable. \
                 couldn't sleep B on Rex server local: Rex protocol error: busy"
            )
        );
        assert_eq!(window_failures_message(&[]), None);
    }

    #[test]
    fn a_confirmed_name_covers_one_loss() {
        use super::{LossItem, LossKind, SleepPlan};
        let api = LossItem {
            kind: LossKind::Agent,
            name: "api · b".into(),
        };
        let plan = SleepPlan {
            sleep: vec![],
            lose: vec![api.clone(), api],
        };
        let one = ["api · b".to_owned()];
        assert_eq!(plan.unconfirmed(&one).len(), 1);
        assert!(plan.unconfirmed(&[one.clone(), one].concat()).is_empty());
    }

    #[test]
    fn window_confirm_lists_losses_and_stays() {
        use super::{confirm_payload, window_plan, Asleep, LossItem, LossKind, SleepPlan};
        let lose = |name: &str| SleepPlan {
            sleep: vec![],
            lose: vec![LossItem {
                kind: LossKind::Agent,
                name: name.into(),
            }],
        };
        let plan = window_plan([&lose("Proj · b"), &lose("Other · c")]);
        let stays = ["notes".to_owned()];
        let what = Asleep::Window {
            title: "work",
            stays: &stays,
        };
        assert_eq!(
            confirm_payload("w", what, &plan),
            json!({
                "label": "w", "window": true, "stays": ["notes"],
                "losses": [
                    {"kind": "agent", "name": "Proj · b"},
                    {"kind": "agent", "name": "Other · c"},
                ],
                "head": "Sleep every project in work?",
            })
        );
    }

    #[test]
    fn window_sleep_asks_until_every_loss_and_stay_is_accepted() {
        use super::{window_unconfirmed, LossItem, LossKind, SleepPlan};
        let plan = SleepPlan {
            sleep: vec![],
            lose: vec![LossItem {
                kind: LossKind::Agent,
                name: "Proj · b".into(),
            }],
        };
        let stays = ["notes".to_owned()];
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(window_unconfirmed(&plan, &stays, &[]));
        assert!(window_unconfirmed(&plan, &stays, &names(&["Proj · b"])));
        assert!(window_unconfirmed(&plan, &stays, &names(&["notes"])));
        assert!(!window_unconfirmed(
            &plan,
            &stays,
            &names(&["Proj · b", "notes"])
        ));
        assert!(!window_unconfirmed(&SleepPlan::default(), &[], &[]));
    }

    #[test]
    fn sleep_project_new_loss_asks_again() {
        use super::{LossItem, LossKind, SleepPlan, Slept};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let f = fake(Some("session:old"), vec![]);
        let reads = AtomicUsize::new(0);
        f.on("session.view", move |_, _| {
            let windows: &[(&str, &str, &str)] = match reads.fetch_add(1, Ordering::SeqCst) {
                0 => &[("window:1", "block:1", "a")],
                _ => &[("window:9", "block:9", "stray")],
            };
            let read = crate::rex::agent_open::tests::view("session:old", windows);
            rex_client::fake::Reply::ok(read["view"].clone())
        });
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.connect("local").expect("connect");
        let s = store(vec![record(
            "a",
            RecordState::Live,
            Some("window:1"),
            Some("claude --resume aaa"),
        )]);

        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        assert!(plan.lose.is_empty());
        let got = hub
            .sleep_project(&s, "local", &t_panes(), &plan, &title)
            .expect("sleep project");
        assert_eq!(
            got,
            Slept::Unconfirmed(SleepPlan {
                sleep: vec![],
                lose: vec![LossItem {
                    kind: LossKind::Agent,
                    name: "Proj · stray".into(),
                }],
            })
        );
        assert!(f.requests_for("session.destroy").is_empty(), "nothing ends");
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
    }

    #[test]
    fn sleep_project_with_no_session_only_marks_asleep() {
        let f = fake(None, vec![]);
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.connect("local").expect("connect");
        let s = store(vec![record(
            "a",
            RecordState::Asleep,
            None,
            Some("claude --resume aaa"),
        )]);
        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        assert_eq!(plan, super::SleepPlan::default());
        assert_eq!(
            hub.sleep_project(&s, "local", &t_panes(), &plan, &title)
                .expect("sleep project"),
            super::Slept::Done
        );
        assert!(f.requests_for("session.destroy").is_empty());
        assert_eq!(state_of(&s, "a").unwrap().state, RecordState::Asleep);
    }

    #[test]
    fn sleep_project_ends_a_restored_session_rather_than_leaving_it_unclaimed() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        f.reply("server.status", json!({"instance_id": "b"}));
        let dir = tempfile::tempdir().unwrap();
        crate::rex::store::RexStore::load(dir.path().join("rex-sessions.json")).set(
            "t",
            Some(crate::rex::store::PaneRecord {
                server: "local".into(),
                session_id: "session:old".into(),
                instance: Some("a".into()),
            }),
        );
        let (hub, _) = hub(f.endpoint(), &dir);
        hub.connect("local").expect("connect");
        let s = store(vec![]);
        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        hub.sleep_project(&s, "local", &t_panes(), &plan, &title)
            .expect("sleep project");
        let destroyed = f.requests_for("session.destroy");
        assert_eq!(destroyed.len(), 1, "its bare shells end with the project");
        assert_eq!(destroyed[0].payload["session_id"], "session:old");
    }

    #[test]
    fn a_server_warden_stopped_starting_again_is_no_restart() {
        let f = fake(Some("session:old"), vec![]);
        let instance = std::sync::Arc::new(std::sync::Mutex::new("a"));
        let held = instance.clone();
        f.on("server.status", move |_, _| {
            rex_client::fake::Reply::ok(json!({"instance_id": *held.lock().unwrap()}))
        });
        // Replies without stopping, so the same fake can stand in for the next start.
        f.on("server.stop", |_, _| rex_client::fake::Reply::ok(json!({})));
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = hub(f.endpoint(), &dir);
        let rx = hub.subscribe();
        hub.connect("local").expect("connect");
        let s = store(vec![]);
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        hub.sleep_server(&s, "local", &plan, &title)
            .expect("sleep server");
        *instance.lock().unwrap() = "b";
        hub.connect("local").expect("start again");
        while let Ok(ev) = rx.try_recv() {
            assert!(
                !matches!(ev, crate::rex::HubEvent::Restarted { .. }),
                "warden stopped it: the opens that start it again adopt as they go"
            );
        }
    }

    #[test]
    fn sleep_project_on_a_stopped_server_ends_cleanly() {
        let (_f, _dir, hub, s) = server_with(
            true,
            &[],
            vec![record(
                "a",
                RecordState::Live,
                Some("window:1"),
                Some("claude --resume aaa"),
            )],
        );
        let plan = hub.plan_server_sleep(&s, "local", &title).expect("plan");
        hub.sleep_server(&s, "local", &plan, &title)
            .expect("sleep server");

        let plan = hub
            .plan_project_sleep(&s, "local", &t_panes(), &title)
            .expect("plan");
        assert_eq!(plan, super::SleepPlan::default());
        assert_eq!(
            hub.sleep_project(&s, "local", &t_panes(), &plan, &title),
            Ok(super::Slept::Done),
            "nothing listed, so nothing to reach the server for"
        );
    }

    /// A list of rows `(id, group)` in list order, `selected` selected, `folded` groups folded.
    fn list(rows: &[(&str, Option<&str>)], selected: &str, folded: &[&str]) -> super::AgentListDto {
        let mut groups: Vec<super::AgentGroupDto> = Vec::new();
        for (_, g) in rows {
            if let Some(g) = g {
                if !groups.iter().any(|x| x.name == *g) {
                    groups.push(super::AgentGroupDto {
                        name: (*g).into(),
                        folded: folded.contains(g),
                        amber: false,
                    });
                }
            }
        }
        super::AgentListDto {
            tab_id: "t".into(),
            rows: rows
                .iter()
                .map(|(id, g)| super::AgentRowDto {
                    id: (*id).into(),
                    name: (*id).into(),
                    renamed: false,
                    group: g.map(Into::into),
                    parent: None,
                    depth: 0,
                    forks: 0,
                    folded: false,
                    hidden: false,
                    asleep_group: false,
                    cold_group: false,
                    amber: false,
                    state: "idle",
                    blocked_kind: None,
                    context: None,
                    asked: None,
                    doing: None,
                    answered: None,
                    said: None,
                    topic: None,
                    story: None,
                    needs: None,
                    background: None,
                    cache: None,
                    selected: *id == selected,
                    can_sleep: true,
                    sleep_reason: None,
                    can_fork: true,
                    fork_reason: None,
                    unseen: None,
                    project: None,
                    record: None,
                })
                .collect(),
            groups,
            closed: vec![],
            projects: vec![],
            all_agents: false,
        }
    }

    const ROWS: &[(&str, Option<&str>)] = &[
        ("a", None),
        ("b", None),
        ("c", None),
        ("d", Some("g")),
        ("e", Some("g")),
    ];

    #[test]
    fn step_wraps_through_visible_rows() {
        use super::{agent_step, Step};
        assert_eq!(
            agent_step(&list(ROWS, "c", &[]), Step::Next).as_deref(),
            Some("d")
        );
        assert_eq!(
            agent_step(&list(ROWS, "e", &[]), Step::Next).as_deref(),
            Some("a")
        );
        assert_eq!(
            agent_step(&list(ROWS, "a", &[]), Step::Prev).as_deref(),
            Some("e")
        );
        assert_eq!(
            agent_step(&list(ROWS, "b", &[]), Step::Prev).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn step_skips_folded_groups() {
        use super::{agent_step, Step};
        assert_eq!(
            agent_step(&list(ROWS, "c", &["g"]), Step::Next).as_deref(),
            Some("a")
        );
        assert_eq!(
            agent_step(&list(ROWS, "a", &["g"]), Step::Prev).as_deref(),
            Some("c")
        );
    }

    #[test]
    fn step_skips_asleep_rows() {
        use super::{agent_step, Step};
        let mut l = list(ROWS, "a", &[]);
        for r in &mut l.rows {
            if r.id == "b" || r.id == "e" {
                r.state = "asleep";
            }
        }
        assert_eq!(agent_step(&l, Step::Next).as_deref(), Some("c"));
        assert_eq!(agent_step(&l, Step::Prev).as_deref(), Some("d"));
        for r in &mut l.rows {
            r.state = if r.id == "a" { "idle" } else { "asleep" };
        }
        assert_eq!(agent_step(&l, Step::Next), None, "nothing live to step to");
    }

    #[test]
    fn step_needs_two_visible_rows() {
        use super::{agent_step, Step};
        let rows = &[("a", None), ("d", Some("g")), ("e", Some("g"))];
        assert_eq!(agent_step(&list(rows, "a", &["g"]), Step::Next), None);
        assert_eq!(agent_step(&list(rows, "a", &["g"]), Step::Prev), None);
        assert_eq!(
            agent_step(&list(ROWS, "nobody", &[]), Step::Next),
            None,
            "no selection"
        );
    }

    #[test]
    fn move_stays_in_group() {
        use super::{agent_move, Step};
        let at = |sel, step| agent_move(&list(ROWS, sel, &[]), step);
        assert_eq!(at("b", Step::Prev), Some(("b".into(), 0)));
        assert_eq!(at("b", Step::Next), Some(("b".into(), 2)));
        assert_eq!(at("a", Step::Prev), None, "top of its group");
        assert_eq!(at("c", Step::Next), None, "bottom of its group");
        assert_eq!(at("d", Step::Prev), None);
        assert_eq!(at("d", Step::Next), Some(("d".into(), 1)));
        assert_eq!(at("e", Step::Next), None);
    }

    /// `list` with `forks` as `(id, its parent)`, hiding those under a folded `folded_family`.
    fn family_list(selected: &str, forks: &[(&str, &str)], hidden: &[&str]) -> super::AgentListDto {
        let rows = &[("a", None), ("a1", None), ("a2", None), ("b", None)];
        let mut l = list(rows, selected, &[]);
        for r in &mut l.rows {
            r.parent = forks
                .iter()
                .find(|(id, _)| *id == r.id)
                .map(|(_, p)| (*p).into());
            r.hidden = hidden.contains(&r.id.as_str());
        }
        l
    }

    #[test]
    fn agent_move_steps_among_siblings_only() {
        use super::{agent_move, Step};
        let forks = &[("a1", "a"), ("a2", "a")];
        let at = |sel, step| agent_move(&family_list(sel, forks, &[]), step);
        assert_eq!(at("a1", Step::Prev), None, "first of a's forks");
        assert_eq!(at("a1", Step::Next), Some(("a1".into(), 1)));
        assert_eq!(at("a2", Step::Next), None, "last of a's forks");
        assert_eq!(
            at("a", Step::Next),
            Some(("a".into(), 1)),
            "past b, with its forks"
        );
    }

    #[test]
    fn agent_step_skips_rows_in_a_folded_family() {
        use super::{agent_step, Step};
        let l = family_list("a", &[("a1", "a"), ("a2", "a")], &["a1", "a2"]);
        assert_eq!(agent_step(&l, Step::Next).as_deref(), Some("b"));
    }

    #[test]
    fn agent_list_carries_parent_depth_and_fold() {
        use crate::rex::windows::{AgentState, BlockStatus};
        let mut a = record("a", RecordState::Live, Some("window:1"), None);
        a.folded = true;
        let mut a1 = record("a1", RecordState::Live, Some("window:2"), None);
        a1.lineage = vec!["a".into()];
        let mut a1x = record("a1x", RecordState::Live, Some("window:3"), None);
        a1x.lineage = vec!["a1".into(), "a".into()];
        let s = store(vec![a, a1, a1x]);
        let status = |block: &str| {
            Some(BlockStatus {
                state: if block == "block:2" {
                    AgentState::Blocked
                } else {
                    AgentState::Idle
                },
                kind: None,
                msg: None,
                title: None,
                asked: None,
                answered: None,
                said: None,
                at: None,
                topic: None,
                story: None,
                needs: None,
                background: None,
                cache: None,
                prompt: None,
            })
        };
        let l = agent_list("t", &s.lock().unwrap(), &Attention::default(), status);
        let got: Vec<_> = l
            .rows
            .iter()
            .map(|r| {
                (
                    r.id.as_str(),
                    r.parent.as_deref(),
                    r.depth,
                    r.forks,
                    r.folded,
                    r.hidden,
                    r.amber,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("a", None, 0, 2, true, false, true),
                ("a1", Some("a"), 1, 1, false, true, false),
                ("a1x", Some("a1"), 2, 0, false, true, false),
            ]
        );
    }

    #[test]
    fn asleep_group_holds_asleep_rows_with_nothing_awake_under_them() {
        let a = record("a", RecordState::Asleep, None, None);
        let mut a1 = record("a1", RecordState::Live, Some("window:1"), None);
        a1.lineage = vec!["a".into()];
        let b = record("b", RecordState::Asleep, None, None);
        let mut b1 = record("b1", RecordState::Asleep, None, None);
        b1.lineage = vec!["b".into()];
        let c = record("c", RecordState::Live, Some("window:2"), None);
        let s = store(vec![a, a1, b, b1, c]);
        let l = agent_list("t", &s.lock().unwrap(), &Attention::default(), |_| None);
        let got: Vec<_> = l
            .rows
            .iter()
            .map(|r| (r.id.as_str(), r.asleep_group))
            .collect();
        assert_eq!(
            got,
            [
                ("a", false),
                ("a1", false),
                ("b", true),
                ("b1", true),
                ("c", false)
            ]
        );
    }

    #[test]
    fn cold_group_holds_cold_rows_with_nothing_warm_under_them() {
        use crate::rex::windows::{AgentState, BlockStatus};
        // a: cold over a warm fork. b: cold over an asleep fork. c: warm. d: no cache record.
        let a = record("a", RecordState::Live, Some("window:1"), None);
        let mut a1 = record("a1", RecordState::Live, Some("window:2"), None);
        a1.lineage = vec!["a".into()];
        let b = record("b", RecordState::Live, Some("window:3"), None);
        let mut b1 = record("b1", RecordState::Asleep, None, None);
        b1.lineage = vec!["b".into()];
        let c = record("c", RecordState::Live, Some("window:5"), None);
        let d = record("d", RecordState::Live, Some("window:6"), None);
        let s = store(vec![a, a1, b, b1, c, d]);
        let status = |block: &str| {
            let cache = match block {
                "block:1" | "block:3" => Some("100"),
                "block:2" | "block:5" => Some("101"),
                _ => None,
            };
            Some(BlockStatus {
                state: AgentState::Idle,
                kind: None,
                msg: None,
                title: None,
                asked: None,
                answered: None,
                said: None,
                topic: None,
                story: None,
                needs: None,
                background: None,
                cache: cache.map(Into::into),
                prompt: None,
                at: None,
            })
        };
        let l = super::agent_list_at("t", &s.lock().unwrap(), &Attention::default(), status, 100);
        let got: Vec<_> = l
            .rows
            .iter()
            .map(|r| (r.id.as_str(), r.asleep_group, r.cold_group))
            .collect();
        assert_eq!(
            got,
            [
                ("a", false, false),
                ("a1", false, false),
                ("b", false, true),
                ("b1", true, false),
                ("c", false, false),
                ("d", false, false),
            ]
        );
    }

    #[test]
    fn agent_move_steps_over_rows_in_the_cold_group() {
        use super::{agent_move, Step};
        let mut l = list(ROWS, "a", &[]);
        l.rows
            .iter_mut()
            .filter(|r| r.id == "b")
            .for_each(|r| r.cold_group = true);
        assert_eq!(agent_move(&l, Step::Next), Some(("a".into(), 2)));
    }

    #[test]
    fn agent_move_steps_over_rows_in_the_asleep_group() {
        use super::{agent_move, Step};
        let mut l = list(ROWS, "a", &[]);
        l.rows
            .iter_mut()
            .filter(|r| r.id == "b")
            .for_each(|r| r.asleep_group = true);
        assert_eq!(agent_move(&l, Step::Next), Some(("a".into(), 2)));
        l.rows.iter_mut().for_each(|r| r.selected = r.id == "c");
        assert_eq!(agent_move(&l, Step::Prev), Some(("c".into(), 0)));
    }

    #[test]
    fn a_server_not_running_cant_sleep() {
        let (f, _dir, hub, _s) = server_with(false, &[], vec![]);
        assert_eq!(hub.stoppable("local"), Ok(()));
        assert_eq!(hub.stoppable("remote"), Err(super::NOT_RUNNING));
        drop(f);
        eventually("the connection to drop", || {
            hub.stoppable("local") == Err(super::NOT_RUNNING)
        });
    }

    #[test]
    fn rename_relabels_a_live_window_and_keeps_an_asleep_name() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![
            record("a", RecordState::Live, Some("window:1"), None),
            record("b", RecordState::Asleep, None, Some("claude --resume bbb")),
        ]);
        hub.agent_op(
            &s,
            &open(None),
            &AgentOp::Rename("a".into(), " review ".into()),
            7,
        )
        .expect("rename live");
        let set = f.requests_for("session.set_window_label");
        assert_eq!(set.len(), 1);
        assert_eq!(set[0].payload["window_id"], "window:1");
        assert_eq!(state_of(&s, "a").unwrap().name, "review");

        hub.agent_op(
            &s,
            &open(None),
            &AgentOp::Rename("b".into(), "later".into()),
            7,
        )
        .expect("rename asleep");
        assert_eq!(f.requests_for("session.set_window_label").len(), 1);
        assert_eq!(state_of(&s, "b").unwrap().name, "later");
    }

    #[test]
    fn a_rename_pins_the_name_until_an_empty_one_resets_it() {
        let f = fake(Some("session:old"), vec![("window:1", "block:1", "a")]);
        let dir = tempfile::tempdir().unwrap();
        map(&dir.path().join("rex-sessions.json"), "session:old");
        let (hub, _) = hub(f.endpoint(), &dir);
        let s = store(vec![record("a", RecordState::Live, Some("window:1"), None)]);
        let rename = |name: &str| {
            hub.agent_op(
                &s,
                &open(None),
                &AgentOp::Rename("a".into(), name.into()),
                7,
            )
            .expect("rename");
        };
        rename("review");
        assert!(state_of(&s, "a").unwrap().renamed);

        rename("  ");
        let set = f.requests_for("session.set_window_label");
        assert_eq!(set.len(), 2);
        assert_eq!(set[1].payload["label"], "", "Rex restores its own label");
        assert!(!state_of(&s, "a").unwrap().renamed);
    }

    fn status_of(state: crate::rex::windows::AgentState) -> crate::rex::windows::BlockStatus {
        crate::rex::windows::BlockStatus {
            state,
            kind: None,
            msg: None,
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
            at: None,
        }
    }

    #[test]
    fn an_update_names_agents_mid_turn_and_a_sleep_does_not() {
        use super::{plan_records, LossItem, LossKind};
        use crate::rex::windows::{AgentState, BlockStatus};
        let records = vec![
            record("working", RecordState::Live, Some("window:1"), Some("r")),
            record("blocked", RecordState::Live, Some("window:2"), Some("r")),
            record("done", RecordState::Live, Some("window:3"), Some("r")),
            record("quiet", RecordState::Live, Some("window:4"), Some("r")),
            record("bare", RecordState::Live, Some("window:5"), None),
            record("asleep", RecordState::Asleep, None, Some("r")),
        ];
        let status = |b: &str| match b {
            "block:1" | "block:5" => Some(status_of(AgentState::Working)),
            "block:2" => Some(status_of(AgentState::Blocked)),
            "block:3" => Some(status_of(AgentState::Done)),
            _ => None,
        };
        let loss = |kind, name: &str| LossItem {
            kind,
            name: format!("Proj · {name}"),
        };
        let (mut sleep, mut lose) = (Vec::new(), Vec::new());
        let interrupt: &dyn Fn(&str) -> Option<BlockStatus> = &status;
        plan_records(
            "Proj",
            &records,
            &[],
            Some(interrupt),
            &mut sleep,
            &mut lose,
        );
        assert_eq!(sleep, ["working", "blocked", "done", "quiet"]);
        assert_eq!(
            lose,
            [
                loss(LossKind::Interrupted, "working"),
                loss(LossKind::Interrupted, "blocked"),
                loss(LossKind::Agent, "bare"),
            ],
            "an unresumable agent is lost, never also interrupted"
        );

        let (mut sleep, mut lose) = (Vec::new(), Vec::new());
        plan_records("Proj", &records, &[], None, &mut sleep, &mut lose);
        assert_eq!(sleep, ["working", "blocked", "done", "quiet"]);
        assert_eq!(
            lose,
            [loss(LossKind::Agent, "bare")],
            "Sleep Server's losses"
        );
    }

    #[test]
    fn interrupted_serialises_for_the_confirm() {
        assert_eq!(
            serde_json::to_value(super::LossKind::Interrupted).unwrap(),
            json!("interrupted")
        );
    }

    #[test]
    fn an_update_runs_once_per_server_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let (hub, _) = hub(
            rex_client::Endpoint::Unix(dir.path().join("none.sock")),
            &dir,
        );
        assert!(!hub.is_updating("local"));
        assert!(hub.begin_update("local"), "the first click starts it");
        assert!(hub.is_updating("local"));
        assert!(!hub.begin_update("local"), "a second click is refused");
        assert!(hub.begin_update("work"), "another server is its own");
        hub.end_update("local");
        assert!(!hub.is_updating("local"));
        assert!(hub.begin_update("local"), "once it ends, it can run again");
    }

    #[test]
    fn wakes_run_per_project_with_the_selected_agent_last() {
        let ids: Vec<String> = ["a1", "b1", "a2", "a3", "b2", "gone"]
            .map(String::from)
            .to_vec();
        let project_of = |id: &str| match id.chars().next() {
            Some('a') => Some("A".to_owned()),
            Some('b') => Some("B".to_owned()),
            _ => None,
        };
        let selected = ["a1".to_owned(), "b2".to_owned()];
        let order = super::wake_order(&ids, project_of, &selected);
        let want =
            |p: &str, ids: &[&str]| (p.to_owned(), ids.iter().map(|s| s.to_string()).collect());
        assert_eq!(
            order,
            vec![want("A", &["a2", "a3", "a1"]), want("B", &["b1", "b2"])]
        );
    }

    #[test]
    fn a_put_back_wakes_only_what_is_asleep() {
        let s = store(vec![
            record("slept", RecordState::Asleep, None, Some("r")),
            record(
                "never-slept",
                RecordState::Live,
                Some("window:2"),
                Some("r"),
            ),
            record("closed", RecordState::Closed, None, Some("r")),
        ]);
        let ids = ["slept", "never-slept", "closed", "gone"].map(String::from);
        assert_eq!(super::asleep_among(&s.lock().unwrap(), &ids), ["slept"]);
    }

    #[test]
    fn the_selected_agents_are_read_from_the_store() {
        let mut a = record("a", RecordState::Asleep, None, Some("r"));
        a.selected = true;
        let b = record("b", RecordState::Asleep, None, Some("r"));
        let s = store(vec![a, b]);
        let ids = ["a".to_owned(), "b".to_owned()];
        assert_eq!(super::selected_among(&s.lock().unwrap(), &ids), ["a"]);
    }

    #[test]
    fn an_update_reloads_only_the_windows_a_tab_was_loaded_in() {
        let row = |w: &str, t: &str, s: &str, spawned| {
            (w.to_owned(), t.to_owned(), s.to_owned(), spawned)
        };
        let pairs = super::loaded_pairs(
            [
                row("w2", "t", "local", true),
                row("w1", "t", "local", false),
                row("w1", "u", "local", true),
                row("w1", "v", "work", true),
            ],
            "local",
        );
        let pair = |w: &str, t: &str| (w.to_owned(), t.to_owned());
        assert_eq!(pairs, [pair("w1", "u"), pair("w2", "t")]);
    }
}
