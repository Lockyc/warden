use crate::rex::column::{block_key, ColumnOpened};
use crate::rex::layout::{Divider, Layout, Tile};
use crate::rex::size::PaneSize;
use crate::rex::PaneTarget;
use crate::surface::{ghostty::GhosttySurface, PixelRect, SurfaceError, TabSpec, TerminalSurface};
use std::collections::HashMap;
use std::os::raw::c_void;
use std::path::PathBuf;
use warden_config::StackPane;

/// One probe-enabled tab's work item: `(id, dir, title, probe_cmd)`. The probe
/// runner substitutes `{dir}`/`{title}` into `probe_cmd` and runs it with cwd = dir.
pub type ProbeTarget = (String, std::path::PathBuf, String, String);

/// How a tab's session ends: a configured command to run (`dir`, `title`, `cmd` — the caller
/// substitutes `{dir}`/`{title}` and runs it with cwd = dir), the Rex sessions of these pane
/// keys to destroy (☠), or the project on `server` with these pane keys to sleep (⏻).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndTarget {
    Command(PathBuf, String, String),
    Rex(Vec<String>),
    RexSleep { server: String, panes: Vec<String> },
}

/// A Rex tab to sleep: its id, title and pane keys on `server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexTab {
    pub id: String,
    pub title: String,
    pub server: String,
    pub panes: Vec<String>,
}

/// How a window's running tabs sleep ([`Registry::window_sleep`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowSleep {
    /// The running Rex tabs.
    pub rex: Vec<RexTab>,
    /// The running plain tabs' `suspend` commands: `(tab id, dir, title, cmd)`.
    pub commands: Vec<(String, PathBuf, String, String)>,
    /// The titles of the running plain tabs with no `suspend`, which keep running.
    pub stays: Vec<String>,
}

impl WindowSleep {
    /// Why there is nothing here to sleep, if there isn't.
    pub fn why(&self) -> Option<&'static str> {
        match (&self.rex[..], &self.commands[..], &self.stays[..]) {
            ([], [], []) => Some("nothing is running"),
            ([], [], _) => Some("no running tab here has a suspend command"),
            _ => None,
        }
    }
}

/// A Rex pane's session to find or create — `RexHub::ensure_session`'s arguments — and the token
/// its answer carries back to [`Registry::rex_opened`]. A main pane holding agents (`agents`) is
/// opened by `RexHub::open_agents` instead, which reads `resume`; a split pane by
/// `RexHub::open_column`, which reads `stack`.
#[derive(Debug, Clone, PartialEq)]
pub struct RexOpen {
    pub pane_key: String,
    pub server: String,
    pub dir: PathBuf,
    pub startup: Option<String>,
    pub label: String,
    pub token: u64,
    /// The pane is a Rex tab's main pane, whose session's windows are its agent tabs.
    pub agents: bool,
    /// The tab's `resume` program as configured now.
    pub resume: Option<String>,
    /// The tab's configured split stack ([`stack_of`]): the panes a column session is created with.
    pub stack: Vec<StackPane>,
}

/// The pane stack tab `primary`'s split declares, empty when it declares none.
fn stack_of(primary: &TabSpec) -> Vec<StackPane> {
    primary
        .split
        .as_ref()
        .map(|s| s.panes.clone())
        .unwrap_or_default()
}

/// What an agent pane's open found: each live agent tab's terminal, in list order, and the one
/// to show. Empty when nothing is live (every tab asleep, or none yet on an automatic open).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentsOpened {
    pub agents: Vec<(String, PaneTarget)>,
    pub selected: Option<String>,
}

/// A Rex open's answer: the one terminal a pane shows, an agent pane's agents, or a split pane's
/// scratch column.
#[derive(Debug, Clone, PartialEq)]
pub enum RexAnswer {
    Pane(PaneTarget),
    Agents(AgentsOpened),
    Column(ColumnOpened),
}

/// The id of the All Agents tab, a window's one row listing every project's awake agent tabs.
pub const ALL_AGENTS_ID: &str = "warden:all-agents";

/// The All Agents tab's row title.
const ALL_AGENTS_TITLE: &str = "All Agents";

/// The Rex pane key and surface id of agent `record_id` in tab `tab_id`'s main pane. The one
/// spelling: the registry, the hub's per-agent bindings and size claims all use it.
pub(crate) fn agent_key(tab_id: &str, record_id: &str) -> String {
    format!("{tab_id}::agent:{record_id}")
}

/// The `(tab, record)` an [`agent_key`] names, or `None` for any other key. A record id never
/// holds the separator, so the last one splits it.
pub(crate) fn split_agent_key(key: &str) -> Option<(&str, &str)> {
    key.rsplit_once("::agent:")
}

/// The Rex pane key an agent slot of tab `tab_id` sizes and exit-checks: [`agent_key`] for a
/// project's, and for the All Agents tab's — whose `record_id` is already that key — the key
/// itself, so its claims land on the block the project's surface claims. Its surface key stays
/// `agent_key(ALL_AGENTS_ID, …)`, distinct from the project's.
fn agent_pane_key(tab_id: &str, record_id: &str) -> String {
    match tab_id {
        ALL_AGENTS_ID => record_id.to_owned(),
        _ => agent_key(tab_id, record_id),
    }
}

/// Whether a live Rex surface of tab `tab_id` on pane `key` sends its size when framed, given
/// whether that tab is the active one and the pane keys the screen `shown`. A project's surfaces
/// follow their panes' frames, hidden or not, except a hidden one whose block the screen shows
/// through another surface; the All Agents tab's only while it shows them. Its blocks are each a
/// project's, so a surface the user can't see sizing one would fight the one they can.
fn sends_size(tab_id: &str, key: &str, active: bool, shown: &[String]) -> bool {
    let on_screen = shown.iter().any(|k| k == key);
    match tab_id {
        ALL_AGENTS_ID => active && on_screen,
        _ => active || !on_screen,
    }
}

/// Starts a [`RexOpen`] somewhere that may block, and answers later through
/// [`Registry::rex_opened`] on the main thread. Must not block its caller, nor answer from
/// inside the call. `Err` (the reason) when it couldn't start, so nothing will answer.
pub type RexOpener = Box<dyn Fn(RexOpen) -> Result<(), String> + Send>;

/// What became of a Rex open's answer.
#[derive(Debug)]
pub enum RexLanded {
    /// The pane stopped waiting for it (unloaded, closed, removed, or opened again since).
    Stale,
    /// The session couldn't be opened; the tab's `warn` says why.
    Failed,
    /// The pane went live, or stayed cold because its surface failed to spawn.
    Opened(Result<(), SurfaceError>),
}

/// What became of a tab when one of its agents' relays exited ([`Registry::close_agent`]).
#[derive(Debug, PartialEq, Eq)]
pub enum AgentClosed {
    /// Another agent of the pane is live; the pane shows it if the closed one was on screen.
    PaneLive,
    /// Nothing live was left: the tab went cold, and the sidebar leans to this tab (as `unload`).
    PaneCold(Option<String>),
}

/// Where a Rex pane stands on its way to a session. Lives beside the slot, which stays `Cold`
/// until a surface exists.
#[derive(Debug, Clone, PartialEq)]
enum RexState {
    Idle,
    /// An open is in flight; only the answer carrying `token` lands.
    Opening {
        token: u64,
    },
    /// The session answered; the next spawn runs the relay on it.
    Ready(PaneTarget),
    /// An agent pane's open found nothing live (every agent asleep, or none yet). Only a user open
    /// asks again, which picks up a session made elsewhere meanwhile; no open wakes an agent.
    Asleep,
}

impl RexState {
    /// The token of the open in flight, if one is.
    fn opening(&self) -> Option<u64> {
        match self {
            RexState::Opening { token, .. } => Some(*token),
            _ => None,
        }
    }
}

/// The chrome-facing shape of a declared split — the two layout facts the chrome seeds the
/// divider from. `side` is the wire string the chrome's `.secondary-left` class keys on.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SplitLayoutDto {
    pub side: &'static str,
    pub size: f64,
}

/// The chrome-facing shape of a tab's scratch column: its scratch tabs, the selected one, and that
/// tab's blocks (`tiles`, layout order — block `i` is pane `1 + i`) and dividers. `rex` is false
/// for a plain tab's column, its one tab and one full-size block.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ColumnDto {
    pub tabs: Vec<ScratchTabDto>,
    pub selected: usize,
    pub tiles: Vec<Tile>,
    pub dividers: Vec<Divider>,
    pub rex: bool,
    /// Why the strip's `+` (New Scratch Tab) can't act yet, or `None`.
    pub new_blocked: Option<String>,
    /// The column's Rex pane key — for All Agents, its shown project's: which project's column
    /// this is.
    pub pane_key: String,
}

/// Why a Rex column whose open hasn't landed can't take a new scratch tab or pop out yet.
pub const COLUMN_OPENING: &str = "Scratch column is still opening";

/// Why a Rex column can't take another new scratch tab, split or tab close: Rex hasn't answered
/// the last one ([`Registry::begin_column_change`]).
pub const COLUMN_CHANGING: &str = "Waiting on Rex";

/// One scratch tab: its Rex window's label.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ScratchTabDto {
    pub label: String,
}

/// How the confirm row ends a tab's session: ⏻ `suspend` (restorable) or ☠ `destroy` (the tab's
/// `kill`). Deserialized from the chrome's `end_session` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndSession {
    Suspend,
    Destroy,
}

/// Display descriptor sent to the web chrome.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TabDto {
    pub id: String,
    pub title: String,
    /// Why the tab can't open as configured, or `None`: its dir is missing NOW (derived per render,
    /// see `tab_dtos`), or its Rex session couldn't be opened.
    pub warn: Option<String>,
    pub spawned: bool, // surface is live (load_on_open or already focused) vs cold/declared
    pub group: Option<String>, // [[window.group]] membership; None = loose (headerless)
    pub has_probe: bool, // a session-probe command is configured for this tab
    pub has_kill: bool, // ending the session by destroying it does something (`Registry::end_target`)
    pub has_suspend: bool, // ending the session by suspending it does something (`Registry::end_target`)
    pub has_cmd: bool,     // a startup command is configured (→ presence dot can offer restart)
    pub tree: bool,        // row belongs to a project-tree (root) section
    #[serde(rename = "treePath")]
    pub tree_path: Vec<String>, // folder segments between root and project
    /// The tab has moved to a pop-out's registry ([`Registry::take_tab`]) — it is present here as
    /// a placeholder only, has no local surface, and `spawned` is always false alongside this.
    pub detached: bool,
    /// Whether any block of this tab's scratch column is live — `false` both when the tab is
    /// unsplit (no column exists) and when every block is cold. `spawned` above is primary-only
    /// (see `tab_dtos`), so the chrome needs this alongside it to decide the column's own
    /// backstop art: a live primary beside a cold column still shows each block's
    /// `.scratch-empty` illustration.
    pub secondary_spawned: bool,
    /// Whether this tab STRUCTURALLY has a second pane — distinct from `secondary_spawned`
    /// above, which is that pane's LIVENESS. Both are needed: a hot-reload can open or close the
    /// column on a tab that stays selected (`split_tabs` / `unsplit_tabs`), and liveness alone
    /// can't tell the chrome its `splitById` flipped — it would render a divider over no second
    /// pane, or none beside one, until the next `onSelect`, which never comes if the tab stays
    /// selected. Carried on every snapshot, so `activate_tab`'s `res.split` is a fast path
    /// rather than the sole reconciler.
    pub split: bool,
    /// The config split's layout, or `None` for a tab whose config declares none. Present with
    /// `split: false` while a declared split's pane is closed (its shell exited).
    pub split_layout: Option<SplitLayoutDto>,
    /// The scratch column's tabs and blocks; `None` for an unsplit tab.
    pub column: Option<ColumnDto>,
    /// The main pane holds agent tabs, so the chrome shows the agent tab list beside it.
    pub agents: bool,
    /// The project's colours for the agent pane's summary block and identity tile
    /// (`project_colour`).
    pub colour: crate::project_colour::ProjectColour,
    /// The Rex server the tab lives on, `None` for a plain tab.
    pub server: Option<String>,
    /// This is the All Agents tab ([`ALL_AGENTS_ID`]).
    pub all_agents: bool,
    /// The agent key the All Agents tab's main pane shows; `None` for every other tab.
    pub agents_selected: Option<String>,
    /// Last-known session presence: `"on"` (live), `"ghost"` (crashed but restorable), `"off"`
    /// (confirmed absent), or `null` — the manager's `PresenceCache` (see manager.rs) has no
    /// record for this tab yet. `null` covers two different cases and the chrome renders them
    /// differently: `toComponentDto` (ui/index.html) passes `null` straight through only when
    /// `has_probe` is false (no probe configured, permanently), and chrome-core renders **no
    /// dot at all** for that; for a `has_probe: true` tab it instead floors `null` to `"off"`,
    /// so an unprobed tab paints a hollow ring — visually identical to a confirmed-absent
    /// session — until the first probe result overwrites it. The Registry never sets this
    /// field — it's `None` here and patched by the manager from the cache so a (re)opened
    /// window paints its dots on the first render instead of waiting for a post-boot probe
    /// emit.
    pub presence: Option<crate::probe::Presence>,
}

/// A tab's surface is live, cold, or out in a pop-out. Cold = not yet spawned, or
/// unloaded — retains its `TabSpec` on `TabEntry` so it can (re)spawn locally.
/// The `TabSpec` lives on `TabEntry`, not in the slot, so a cold tab always retains
/// what it needs to (re)spawn — `unload` returns a live tab to `Cold` without
/// losing its spec.
enum TabSlot {
    Spawned(GhosttySurface),
    Cold,
    /// The main pane of a placeholder ([`TabEntry::placeholder`]): the tab has moved whole to a
    /// pop-out's own `Registry`, PTYs intact. It keeps the tab's identity present so hot-reload
    /// `reconcile` counts it as still here (not missing → no respawn; not stale → no duplicate
    /// add), and [`Registry::adopt_tab`] replaces the whole entry when the tab comes home. Every
    /// local operation on it is a no-op: there is nothing here to spawn, show, kill, or free.
    /// Only a main pane is ever `Detached` — a placeholder carries no agents and no column.
    Detached,
}

/// Which of a tab's panes an operation means: its main pane, or block `i` (layout order) of its
/// column's selected scratch tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneIdx {
    Primary,
    Block(usize),
}

impl PaneIdx {
    /// The wire index the chrome and `set_hole_rect` use: 0 = primary, `1 + i` = block `i`. The
    /// one home for that mapping in both directions — every command and event that carries a pane
    /// number goes through these two.
    pub fn index(self) -> usize {
        match self {
            PaneIdx::Primary => 0,
            PaneIdx::Block(i) => 1 + i,
        }
    }
    /// Inverse of [`index`](Self::index). An index past the column's blocks names a block that
    /// isn't there, which every pane lookup answers as missing, never an error.
    pub fn from_index(i: usize) -> Self {
        match i {
            0 => PaneIdx::Primary,
            i => PaneIdx::Block(i - 1),
        }
    }
}

/// One agent tab of a Rex tab's main pane: its record, its own surface (a relay on the agent's
/// window's first terminal block, under [`agent_key`]), and the terminal it attaches. The target
/// is kept after a spawn, so a slot whose relay exits reattaches the same block when shown again.
struct AgentSlot {
    record_id: String,
    slot: TabSlot,
    rex: RexState,
}

/// One terminal within a tab: its spawn recipe plus its slot, and — for a pane
/// whose spec names a `server` — how far its Rex session has got.
///
/// A Rex tab's main pane ([`hosts_agents`]) shows its session's windows as agent tabs: `rex` is
/// the open of the whole pane, `agents` holds one slot per live agent the open found, and only
/// the `selected` one is ever on screen. Its own `slot` stays `Cold` (`Detached` in a placeholder).
struct Pane {
    spec: TabSpec,
    slot: TabSlot,
    rex: RexState,
    agents: Vec<AgentSlot>,
    selected: Option<String>,
    /// The rect this pane's hole last reported while its tab was on screen. Tabs' holes differ (an
    /// agent list, a summary strip, a split ratio), so a tab shown again frames here rather than
    /// at the window's latest hole: a pane framed at another tab's size and corrected one IPC
    /// round trip later resizes twice, and a Rex pane takes both sizes into its block, making its
    /// program reflow at the wrong size first.
    rect: Option<PixelRect>,
}

impl Pane {
    fn new(spec: TabSpec, slot: TabSlot) -> Pane {
        Pane {
            spec,
            slot,
            rex: RexState::Idle,
            agents: Vec::new(),
            selected: None,
            rect: None,
        }
    }

    fn agent(&self, record_id: &str) -> Option<&AgentSlot> {
        self.agents.iter().find(|a| a.record_id == record_id)
    }

    fn agent_mut(&mut self, record_id: &str) -> Option<&mut AgentSlot> {
        self.agents.iter_mut().find(|a| a.record_id == record_id)
    }

    /// The slot this pane puts on screen: the selected agent's while it holds agents, else its own.
    fn shown_slot(&self) -> Option<&TabSlot> {
        if self.agents.is_empty() {
            return Some(&self.slot);
        }
        Some(&self.agent(self.selected.as_deref()?)?.slot)
    }

    /// The live surface this pane puts on screen, if any.
    fn shown(&self) -> Option<&GhosttySurface> {
        match self.shown_slot()? {
            TabSlot::Spawned(s) => Some(s),
            _ => None,
        }
    }

    /// Every live surface of this pane, its own and its agents'.
    fn surfaces(&self) -> impl Iterator<Item = &GhosttySurface> {
        std::iter::once(&self.slot)
            .chain(self.agents.iter().map(|a| &a.slot))
            .filter_map(|s| match s {
                TabSlot::Spawned(s) => Some(s),
                _ => None,
            })
    }

    /// Whether any surface of this pane is live.
    fn live(&self) -> bool {
        self.surfaces().next().is_some()
    }

    /// Whether this main pane is up in this registry, so its tab's column may spawn beside it: a
    /// surface is live, or it is an agent pane whose agents are all asleep — open and blank,
    /// waiting on a row's click. Never in a placeholder: the column's surfaces would be born in a
    /// window the tab isn't showing in.
    fn holds_column(&self) -> bool {
        !matches!(self.slot, TabSlot::Detached) && (self.live() || self.rex == RexState::Asleep)
    }

    /// Close every live surface of this pane, leaving its slot `Cold`. Returns whether one was
    /// closed.
    fn close_live(&mut self) -> bool {
        let mut closed = false;
        let agents = self.agents.iter_mut().map(|a| &mut a.slot);
        for slot in std::iter::once(&mut self.slot).chain(agents) {
            if matches!(slot, TabSlot::Spawned(_)) {
                if let TabSlot::Spawned(s) = std::mem::replace(slot, TabSlot::Cold) {
                    s.close();
                    closed = true;
                }
            }
        }
        closed
    }
}

/// Who closes a scratch block ([`Registry::begin_close_block`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockClose {
    /// Rex, by the block's key.
    Rex(String),
    /// warden: a plain tab's one block.
    Plain,
}

/// One terminal of a scratch tab: its spawn recipe, slot and hole.
struct BlockSlot {
    /// The Rex block it attaches; `None` for a plain tab's one block.
    block_id: Option<String>,
    /// Its `id` is the surface's key: the column's own ([`secondary_id`]) for a plain tab's block,
    /// the block's [`block_key`] for a Rex one.
    spec: TabSpec,
    slot: TabSlot,
    /// As [`Pane::rect`], for this block's hole.
    rect: Option<PixelRect>,
}

impl BlockSlot {
    fn new(block_id: Option<String>, spec: TabSpec, slot: TabSlot) -> BlockSlot {
        BlockSlot {
            block_id,
            spec,
            slot,
            rect: None,
        }
    }

    fn surface(&self) -> Option<&GhosttySurface> {
        match &self.slot {
            TabSlot::Spawned(s) => Some(s),
            _ => None,
        }
    }
}

/// One scratch tab: a window of the column's Rex session, or a plain tab's only one.
struct ScratchTab {
    window_id: Option<String>,
    label: String,
    layout: Layout,
    /// One per block of `layout`, in layout order.
    blocks: Vec<BlockSlot>,
}

/// A tab's scratch column: the split pane. A Rex tab's is one Rex session (`session`, once its
/// open lands), whose windows are the scratch `tabs` and each window's blocks the panes stacked in
/// it; only the `selected` tab's blocks are on screen, the others stay spawned and hidden. A plain
/// tab's is one tab holding one block — the frame's scratch shell. `spec` is the column's own
/// ([`secondary_spec`]): what a plain block runs, and a Rex block's spec before its key. Its `id`
/// keys the column's surfaces; `pane_key` is the Rex pane the column opens and its blocks' Rex
/// keys ([`rex_key`](Self::rex_key)) — the same as `spec.id` for a tab's own column, the
/// project's for the All Agents tab's ([`for_project`](Self::for_project)).
struct Column {
    spec: TabSpec,
    pane_key: String,
    /// A Rex column's open in flight (`Idle` / `Opening` only: the answer lands in `session`).
    rex: RexState,
    session: Option<(rex_client::Endpoint, String)>,
    /// The revision of the snapshot `tabs` follows ([`ColumnOpened::revision`]).
    revision: (u64, u64),
    tabs: Vec<ScratchTab>,
    selected: usize,
    /// A Rex block to take focus once the shown scratch tab holds it ([`Registry::focus_block`]).
    pending_focus: Option<String>,
    /// A new scratch tab, split or tab close sent to Rex and not yet answered.
    changing: bool,
    /// The column's divider resizes, which run ungated: the latest one queued wins.
    resizes: ResizeQueue,
}

/// A column's resizes in the order they were queued ([`ResizeQueue::next`]). Each resize runs on
/// its own worker; two quick releases would otherwise interleave their `resize_pane` calls and
/// race their config writes, so a worker acts only while its turn is the latest, and one at a
/// time ([`ResizeTurn::hold`]).
#[derive(Clone, Default)]
pub struct ResizeQueue(std::sync::Arc<ResizeQueueInner>);

#[derive(Default)]
struct ResizeQueueInner {
    latest: std::sync::atomic::AtomicU64,
    running: std::sync::Mutex<()>,
}

impl ResizeQueue {
    /// Queue a resize: its turn, superseded by every turn queued after it.
    pub fn next(&self) -> ResizeTurn {
        use std::sync::atomic::Ordering;
        let seq = self.0.latest.fetch_add(1, Ordering::SeqCst) + 1;
        ResizeTurn {
            queue: self.clone(),
            seq,
        }
    }
}

/// One queued resize's place in its column's [`ResizeQueue`].
pub struct ResizeTurn {
    queue: ResizeQueue,
    seq: u64,
}

impl ResizeTurn {
    /// No resize was queued after this one.
    pub fn is_latest(&self) -> bool {
        self.queue
            .0
            .latest
            .load(std::sync::atomic::Ordering::SeqCst)
            == self.seq
    }

    /// Run alone among the column's resizes until the guard drops.
    pub fn hold(&self) -> std::sync::MutexGuard<'_, ()> {
        self.queue
            .0
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl std::fmt::Debug for ResizeTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ResizeTurn({})", self.seq)
    }
}

impl Column {
    /// A column running `spec`: a plain tab's one block, cold; a Rex tab's nothing until its open
    /// lands.
    fn new(spec: TabSpec) -> Column {
        let tabs = if spec.server.is_some() {
            Vec::new()
        } else {
            vec![ScratchTab {
                window_id: None,
                label: String::new(),
                layout: Layout::single(""),
                blocks: vec![BlockSlot::new(None, spec.clone(), TabSlot::Cold)],
            }]
        };
        Column {
            pane_key: spec.id.clone(),
            spec,
            rex: RexState::Idle,
            session: None,
            revision: (0, 0),
            tabs,
            selected: 0,
            pending_focus: None,
            changing: false,
            resizes: ResizeQueue::default(),
        }
    }

    /// The All Agents tab's view of `project`'s scratch column: `project`'s column spec under its
    /// own surface key ([`all_agents_column_id`]), on `project`'s column session.
    fn for_project(project: &TabSpec) -> Column {
        let mut spec = secondary_spec(project, &project.id);
        spec.id = all_agents_column_id(&project.id);
        let mut column = Column::new(spec);
        column.pane_key = secondary_id(&project.id);
        column
    }

    /// Block `b`'s Rex key — its [`block_key`] under this column's Rex pane — or `None` for a
    /// plain tab's block.
    fn rex_key(&self, b: &BlockSlot) -> Option<String> {
        rex_block_key(&self.pane_key, b)
    }

    /// Why this column can't take a new scratch tab, split or tab close now, or `None`.
    fn change_blocked(&self) -> Option<&'static str> {
        if self.opening() {
            Some(COLUMN_OPENING)
        } else if self.changing {
            Some(COLUMN_CHANGING)
        } else {
            None
        }
    }

    fn is_rex(&self) -> bool {
        self.spec.server.is_some()
    }

    /// Whether this is a Rex column whose open hasn't landed: no session, so no blocks yet.
    fn opening(&self) -> bool {
        self.is_rex() && self.session.is_none()
    }

    /// Rex block `block_id`'s slot spec: the column's, under the block's own key.
    fn rex_block(&self, block_id: &str, slot: TabSlot) -> BlockSlot {
        let mut spec = self.spec.clone();
        spec.id = block_key(&self.spec.id, block_id);
        BlockSlot::new(Some(block_id.to_owned()), spec, slot)
    }

    /// The selected scratch tab's blocks — what the column puts on screen.
    fn shown(&self) -> &[BlockSlot] {
        self.tabs
            .get(self.selected)
            .map_or(&[][..], |t| t.blocks.as_slice())
    }

    fn block(&self, i: usize) -> Option<&BlockSlot> {
        self.shown().get(i)
    }

    fn block_mut(&mut self, i: usize) -> Option<&mut BlockSlot> {
        self.tabs.get_mut(self.selected)?.blocks.get_mut(i)
    }

    /// Every block of every scratch tab.
    fn slots(&self) -> impl Iterator<Item = &BlockSlot> {
        self.tabs.iter().flat_map(|t| t.blocks.iter())
    }

    fn slots_mut(&mut self) -> impl Iterator<Item = &mut BlockSlot> {
        self.tabs.iter_mut().flat_map(|t| t.blocks.iter_mut())
    }

    fn surfaces(&self) -> impl Iterator<Item = &GhosttySurface> {
        self.slots().filter_map(BlockSlot::surface)
    }

    fn live(&self) -> bool {
        self.surfaces().next().is_some()
    }

    /// Close every live block, leaving its slot `Cold`. Returns whether one was closed.
    fn close_live(&mut self) -> bool {
        let mut closed = false;
        for b in self.slots_mut() {
            if matches!(b.slot, TabSlot::Spawned(_)) {
                if let TabSlot::Spawned(s) = std::mem::replace(&mut b.slot, TabSlot::Cold) {
                    s.close();
                    closed = true;
                }
            }
        }
        closed
    }

    /// Follow the session as Rex has it now: one scratch tab per window, each block keeping its
    /// slot (surface, hole) when it survives and starting cold when new; a block gone from the
    /// session has its surface closed. The selection stays on its window; when that window closed
    /// it leans to the one now in its place (the next, else the last), and a first landing picks
    /// Rex's active window.
    fn sync(&mut self, opened: ColumnOpened) {
        let was = self
            .tabs
            .get(self.selected)
            .and_then(|t| t.window_id.clone());
        let first = self.session.is_none() && self.tabs.is_empty();
        let mut old: Vec<BlockSlot> = std::mem::take(&mut self.tabs)
            .into_iter()
            .flat_map(|t| t.blocks)
            .collect();
        self.session = Some((opened.endpoint, opened.session_id));
        self.revision = opened.revision;
        for w in opened.windows {
            let blocks = w
                .layout
                .blocks()
                .iter()
                .map(|b| {
                    match old
                        .iter()
                        .position(|s| s.block_id.as_deref() == Some(b.as_str()))
                    {
                        Some(i) => old.remove(i),
                        None => self.rex_block(b, TabSlot::Cold),
                    }
                })
                .collect();
            self.tabs.push(ScratchTab {
                window_id: Some(w.window_id),
                label: w.label,
                layout: w.layout,
                blocks,
            });
        }
        for b in old {
            if let TabSlot::Spawned(s) = b.slot {
                s.close();
            }
        }
        let find = |id: &Option<String>| {
            id.as_ref().and_then(|id| {
                self.tabs
                    .iter()
                    .position(|t| t.window_id.as_ref() == Some(id))
            })
        };
        self.selected = match (find(&was), first) {
            (Some(i), _) => i,
            (None, true) => find(&opened.active).unwrap_or(0),
            (None, false) => self.selected.min(self.tabs.len().saturating_sub(1)),
        };
    }

    /// The Rex block that takes focus when shown block `i` leaves: the one before it in its
    /// scratch tab, else the one after, else the first of the tab the selection leans to when
    /// this one closes ([`sync`](Self::sync)) — the next, else the previous. `None` when the
    /// column holds no other block.
    fn heir(&self, i: usize) -> Option<&str> {
        let shown = self.shown();
        let beside = i
            .checked_sub(1)
            .and_then(|j| shown.get(j))
            .or_else(|| shown.get(i + 1));
        let lean = || {
            self.tabs
                .get(self.selected + 1)
                .or_else(|| self.selected.checked_sub(1).and_then(|j| self.tabs.get(j)))
        };
        beside
            .or_else(|| lean()?.blocks.first())?
            .block_id
            .as_deref()
    }

    /// Drop block `i` of the selected scratch tab, closing its surface; a tab left with no block
    /// goes, and the selection leans to the tab now in its place. Returns whether there was one.
    fn remove_block(&mut self, i: usize) -> bool {
        let Some(tab) = self.tabs.get_mut(self.selected) else {
            return false;
        };
        if i >= tab.blocks.len() {
            return false;
        }
        if let TabSlot::Spawned(s) = tab.blocks.remove(i).slot {
            s.close();
        }
        if tab.blocks.is_empty() {
            self.tabs.remove(self.selected);
            self.selected = self.selected.min(self.tabs.len().saturating_sub(1));
        }
        true
    }

    fn dto(&self) -> ColumnDto {
        let tab = self.tabs.get(self.selected);
        ColumnDto {
            tabs: self
                .tabs
                .iter()
                .map(|t| ScratchTabDto {
                    label: t.label.clone(),
                })
                .collect(),
            selected: self.selected,
            tiles: tab.map(|t| t.layout.tiles()).unwrap_or_default(),
            dividers: tab.map(|t| t.layout.dividers()).unwrap_or_default(),
            rex: self.is_rex(),
            new_blocked: self.change_blocked().map(str::to_owned),
            pane_key: self.pane_key.clone(),
        }
    }
}

/// The spec a tab's SECOND pane — its scratch column — runs: the tab's own shell, in the tab's
/// own dir, with the config split's `cmd` as its startup (none for a bare `split = true` — the
/// frame's scratch terminal), under the distinct id `"<tab>::2"`: a plain block's surface id,
/// which surface→tab routing (`locate_surface`) and the surface event sink key on, and, for a Rex
/// tab, its column's Rex pane key, so a reopened split reattaches the same session. The tab's
/// `server` carries over: a whole project lives on one server.
///
/// Every site that declares the column goes through here. None may re-derive it: two spellings
/// of one spec would drift the second pane's surface id, and a mismatched id routes its bell,
/// notification and child-exit to nothing.
fn secondary_spec(primary: &TabSpec, tab_id: &str) -> TabSpec {
    let mut spec = primary.clone();
    spec.id = secondary_id(tab_id);
    // The config split names what the second pane runs; without one it is a bare scratch shell.
    spec.startup = primary
        .split
        .as_ref()
        .and_then(|s| s.scratch_startup().map(String::from));
    spec.split = None;
    spec
}

/// Tab `tab_id`'s second pane's id (see [`secondary_spec`]), for a reader holding only the tab's
/// key, such as the unclaimed-session list counting a tab's Rex panes.
pub(crate) fn secondary_id(tab_id: &str) -> String {
    format!("{tab_id}::{SECONDARY_SUFFIX}")
}

const SECONDARY_SUFFIX: &str = "2";

/// The surface key of the All Agents tab's view of `project`'s scratch column
/// ([`Column::for_project`]), apart from the project's own ([`secondary_id`]) so each surface
/// routes to its own tab.
fn all_agents_column_id(project: &str) -> String {
    format!("{ALL_AGENTS_ID}::col:{}", secondary_id(project))
}

/// Block `b`'s Rex key under column Rex pane `pane_key` ([`Column::rex_key`]); `None` for a
/// plain block. Free of the column so a caller holding its slots mutably can compute it.
fn rex_block_key(pane_key: &str, b: &BlockSlot) -> Option<String> {
    Some(block_key(pane_key, b.block_id.as_deref()?))
}

/// The tab whose second pane `id` is ([`secondary_id`]), or `None` for any other id.
pub(crate) fn tab_of_secondary(id: &str) -> Option<&str> {
    id.strip_suffix(SECONDARY_SUFFIX)?.strip_suffix("::")
}

/// Whether pane `which` of the tab whose primary runs `primary` holds agent tabs: the main pane of
/// a Rex tab. An unclaimed session's row shows the one session it lists, and a split pane is one
/// terminal.
fn hosts_agents(primary: &TabSpec, which: PaneIdx) -> bool {
    which == PaneIdx::Primary
        && primary.server.is_some()
        && !crate::rex::unclaimed::is_unclaimed(
            &primary.id,
            &primary.dir,
            primary.server.as_deref(),
        )
}

/// The label of the Rex session pane `which` of tab `title` creates. Rex refuses a longer label,
/// so a long title is cut to fit, keeping the pane's suffix.
fn session_label(title: &str, which: PaneIdx) -> String {
    let suffix = match which {
        PaneIdx::Primary => " · main",
        PaneIdx::Block(_) => " · split",
    };
    let room = crate::rex::SESSION_LABEL_MAX.saturating_sub(suffix.chars().count());
    title.chars().take(room).chain(suffix.chars()).collect()
}

/// The token the next Rex open carries — process-wide, so no two registries (a re-popped tab's
/// fresh one under a reused label among them) ever wait on the same token.
static NEXT_REX_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hand `req` to `opener` under the next [`NEXT_REX_TOKEN`], returning that token, or why the
/// open couldn't start (no opener installed, or the opener refused).
fn start_open(opener: &Option<RexOpener>, req: RexOpen) -> Result<u64, String> {
    let Some(open) = opener else {
        return Err(format!("Rex server {}: no connection to Rex", req.server));
    };
    let token = NEXT_REX_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    log::info!("{:?}: opening Rex session on {}", req.label, req.server);
    open(RexOpen { token, ..req })?;
    Ok(token)
}

/// Whether `spec`'s presence comes from its `probe` command: it has one, and isn't a Rex tab.
fn runs_probe(spec: &TabSpec) -> bool {
    spec.probe.is_some() && spec.server.is_none()
}

/// The `suspend` command a plain tab offers ⏻ with. A Rex tab's ⏻ sleeps its project through
/// Rex instead (`EndTarget::RexSleep`), so its command is never run.
fn suspend_cmd(spec: &TabSpec) -> Option<&String> {
    spec.suspend.as_ref().filter(|_| spec.server.is_none())
}

/// The command ▶ start types into a tab's live shell. A Rex tab has none: its pane runs the
/// relay, so typed text lands in the session's running program, and opening the tab is its start.
fn start_cmd(spec: &TabSpec) -> Option<&String> {
    spec.startup.as_ref().filter(|_| spec.server.is_none())
}

/// Whether `spec` runs on a Rex server other than this Mac's, so its `dir` is a path there.
fn is_remote(spec: &TabSpec) -> bool {
    spec.server
        .as_deref()
        .is_some_and(|s| s != crate::rex::server::LOCAL)
}

/// A screen side, for moving keyboard focus between a tab's panes (⌥⌘← / ⌥⌘→).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// The pane to `side` of `focused`: the other pane when a split puts it there — on the left for
/// a `secondary_left` split's secondary, else on the right — or `None`.
pub(crate) fn pane_toward(
    split: bool,
    secondary_left: bool,
    focused: PaneIdx,
    side: Side,
) -> Option<PaneIdx> {
    if !split {
        return None;
    }
    let other = match focused {
        PaneIdx::Primary => PaneIdx::Block(0),
        PaneIdx::Block(_) => PaneIdx::Primary,
    };
    let other_is_left = (other == PaneIdx::Block(0)) == secondary_left;
    (other_is_left == (side == Side::Left)).then_some(other)
}

/// A tab owns a `primary` pane and, when split, a scratch `column`.
///
/// The column is the tab's only second pane: two columns side by side, or a split of the main
/// pane, are not representable. Splits beyond that live inside the column, as a Rex session's
/// layout — see docs/native-splits-direction.md.
struct TabEntry {
    id: String,
    title: String,
    primary: Pane,
    column: Option<Column>,
    /// Which pane has keyboard focus. Always `Primary` when `column` shows no block.
    focused: PaneIdx,
    /// Why the last Rex open for one of this tab's panes failed; cleared when one succeeds.
    rex_error: Option<String>,
}

impl TabEntry {
    fn block(&self, i: usize) -> Option<&BlockSlot> {
        self.column.as_ref()?.block(i)
    }

    /// Pane `which`'s own slot: the main pane's (not an agent's), or the block's.
    fn slot(&self, which: PaneIdx) -> Option<&TabSlot> {
        match which {
            PaneIdx::Primary => Some(&self.primary.slot),
            PaneIdx::Block(i) => Some(&self.block(i)?.slot),
        }
    }

    /// Whether pane `which` exists: the primary always, a block while the selected scratch tab
    /// has it.
    fn has_pane(&self, which: PaneIdx) -> bool {
        self.slot(which).is_some()
    }

    /// The hole pane `which` last reported ([`Pane::rect`]).
    fn pane_rect(&self, which: PaneIdx) -> Option<PixelRect> {
        match which {
            PaneIdx::Primary => self.primary.rect,
            PaneIdx::Block(i) => self.block(i)?.rect,
        }
    }

    /// The live surface pane `which` puts on screen, if any.
    fn shown(&self, which: PaneIdx) -> Option<&GhosttySurface> {
        match which {
            PaneIdx::Primary => self.primary.shown(),
            PaneIdx::Block(i) => self.block(i)?.surface(),
        }
    }

    /// Every live surface of this tab: the main pane's, then every scratch tab's blocks'.
    fn surfaces(&self) -> impl Iterator<Item = &GhosttySurface> {
        self.primary
            .surfaces()
            .chain(self.column.iter().flat_map(Column::surfaces))
    }

    /// Whether any surface of this tab is live.
    fn live(&self) -> bool {
        self.surfaces().next().is_some()
    }

    /// Close every live surface, leaving each slot `Cold`. Returns whether one was closed.
    fn close_live(&mut self) -> bool {
        let primary = self.primary.close_live();
        let column = self.column.as_mut().is_some_and(Column::close_live);
        primary || column
    }

    /// Every slot's key ([`Registry::surface_key`]) and pane: the main pane's own and its
    /// agents', then every block of every scratch tab, each as `Block(i)` of its own tab.
    fn keyed(&self) -> impl Iterator<Item = (SlotKey<'_>, PaneIdx, &TabSlot)> {
        let agents = self
            .primary
            .agents
            .iter()
            .map(|a| (SlotKey::Agent(&a.record_id), &a.slot));
        let main = std::iter::once((SlotKey::Spec(&self.primary.spec.id), &self.primary.slot))
            .chain(agents)
            .map(|(k, s)| (k, PaneIdx::Primary, s));
        let blocks = self.column.iter().flat_map(|c| {
            c.tabs.iter().flat_map(|t| {
                t.blocks
                    .iter()
                    .enumerate()
                    .map(|(i, b)| (SlotKey::Spec(&b.spec.id), PaneIdx::Block(i), &b.slot))
            })
        });
        main.chain(blocks)
    }

    /// [`keyed`](Self::keyed)'s slots, in its order and with its panes, mutably — for moving every
    /// surface a tab owns at once ([`Registry::adopt_tab`]). Rust can't lend one walk both ways,
    /// so `slots_mut_walks_every_slot_keyed_names` holds the two to the same slots.
    fn slots_mut(&mut self) -> impl Iterator<Item = (PaneIdx, &mut TabSlot)> {
        let agents = self.primary.agents.iter_mut().map(|a| &mut a.slot);
        let main = std::iter::once(&mut self.primary.slot)
            .chain(agents)
            .map(|s| (PaneIdx::Primary, s));
        let blocks = self.column.iter_mut().flat_map(|c| {
            c.tabs.iter_mut().flat_map(|t| {
                t.blocks
                    .iter_mut()
                    .enumerate()
                    .map(|(i, b)| (PaneIdx::Block(i), &mut b.slot))
            })
        });
        main.chain(blocks)
    }

    /// The placeholder a tab leaves behind when it moves to another window ([`Registry::take_tab`]):
    /// its spec and title, so `reconcile` still counts it present, and nothing else — its agents,
    /// column and surfaces all travel with it.
    fn placeholder(&self) -> TabEntry {
        TabEntry {
            id: self.id.clone(),
            title: self.title.clone(),
            primary: Pane::new(self.primary.spec.clone(), TabSlot::Detached),
            column: None,
            focused: PaneIdx::Primary,
            rex_error: None,
        }
    }

    /// Whether this tab is up: a surface is live, or its main pane is an agent pane whose agents
    /// all sleep — open and blank, waiting on a row's click ([`Pane::holds_column`]'s notion).
    fn up(&self) -> bool {
        self.live() || self.primary.holds_column()
    }

    /// Drop every Rex answer this tab is waiting on — its main pane's and agents' opens, its
    /// column's open and change. Each answers the window that asked, by label and that
    /// registry's token, so after a move none can land here: the next activate asks again.
    fn forget_in_flight(&mut self) {
        let opening = |rex: &mut RexState| {
            if rex.opening().is_some() {
                *rex = RexState::Idle;
            }
        };
        opening(&mut self.primary.rex);
        self.primary
            .agents
            .iter_mut()
            .for_each(|a| opening(&mut a.rex));
        if let Some(c) = self.column.as_mut() {
            opening(&mut c.rex);
            c.changing = false;
        }
    }

    /// Whether this is a placeholder for a tab whose surfaces are in another window.
    fn is_placeholder(&self) -> bool {
        matches!(self.primary.slot, TabSlot::Detached)
    }

    /// Whether this is the All Agents tab: a view of other tabs' agents, with no project, session
    /// or column of its own.
    fn is_all_agents(&self) -> bool {
        self.id == ALL_AGENTS_ID
    }

    /// The colour its row and its All Agents group show (`TabDto.colour`).
    fn colour(&self) -> crate::project_colour::ProjectColour {
        crate::project_colour::project_colour(&self.title, self.primary.spec.colour)
    }

    /// How to end this tab's session the `how` way, else `None` (a plain tab without that
    /// command). Any Rex tab ends through Rex: a destroy is its panes' Rex sessions — both pane
    /// keys, mapped or not, since a split's session outlives the split — and a suspend sleeps
    /// them. A plain tab runs its `kill` or `suspend` command. Independent of the surface being
    /// live — a session can exist while warden's surface is cold. The chrome's ☠ / ⏻ follow it
    /// (`TabDto::has_kill` / `has_suspend`).
    fn end_target(&self, how: EndSession) -> Option<EndTarget> {
        let spec = &self.primary.spec;
        if let Some(server) = &spec.server {
            let panes = vec![spec.id.clone(), secondary_id(&self.id)];
            return Some(match how {
                EndSession::Destroy => EndTarget::Rex(panes),
                EndSession::Suspend => EndTarget::RexSleep {
                    server: server.clone(),
                    panes,
                },
            });
        }
        let cmd = match how {
            EndSession::Suspend => suspend_cmd(spec),
            EndSession::Destroy => spec.kill.as_ref(),
        };
        cmd.map(|c| EndTarget::Command(spec.dir.clone(), self.title.clone(), c.clone()))
    }
}

/// One whole tab in transit between two windows' registries ([`Registry::take_tab`] →
/// [`Registry::adopt_tab`]): its entry with every surface, agent and scratch block, and the window
/// those surfaces are still in, so an adopt that fails partway can put them back. The entry is
/// boxed: `adopt_tab` hands the whole thing back in its `Err`.
pub struct MovedTab {
    entry: Box<TabEntry>,
    from: *mut c_void,
}

// SAFETY: as `Registry` — `from` is a raw `NSWindow *` only ever read on the main thread.
unsafe impl Send for MovedTab {}

impl MovedTab {
    pub fn id(&self) -> &str {
        &self.entry.id
    }

    /// The tab's main-pane spec: what the destination window is titled and keyed by.
    pub fn spec(&self) -> &TabSpec {
        &self.entry.primary.spec
    }

    /// Whether it is up ([`TabEntry::up`]) — a tab neither live nor an open agent pane has
    /// nothing for a pop-out to show.
    pub fn is_up(&self) -> bool {
        self.entry.up()
    }

    /// End the tab: close every surface it carries, leaving it cold. For a tab with no window
    /// left to land in, or one that can come home only cold.
    pub fn close(&mut self) {
        self.entry.close_live();
    }
}

/// A slot's key as [`TabEntry::keyed`] lends it: a spec id, or an agent's record id, whose key
/// ([`agent_key`]) is spelled only when it is asked for.
#[derive(Clone, Copy)]
enum SlotKey<'a> {
    Spec(&'a str),
    Agent(&'a str),
}

impl<'a> SlotKey<'a> {
    /// Whether this is `key`, for a slot of tab `tab_id`.
    fn is(self, tab_id: &str, key: &str) -> bool {
        match self {
            SlotKey::Spec(id) => id == key,
            SlotKey::Agent(record_id) => agent_key(tab_id, record_id) == key,
        }
    }

    /// The key itself, for a slot of tab `tab_id`.
    fn owned(self, tab_id: &str) -> String {
        match self {
            SlotKey::Spec(id) => id.to_owned(),
            SlotKey::Agent(record_id) => agent_key(tab_id, record_id),
        }
    }

    /// The agent record it names, for an agent's slot.
    fn agent(self) -> Option<&'a str> {
        match self {
            SlotKey::Spec(_) => None,
            SlotKey::Agent(record_id) => Some(record_id),
        }
    }
}

pub struct Registry {
    ns_window: *mut c_void,
    tabs: Vec<TabEntry>,
    active: Option<String>,
    /// Last reported rect per pane: the primary's, and each column block's by index. Per pane,
    /// not one, because a cold pane that spawns later must be born at ITS hole's size — using
    /// another pane's rect makes a freshly-spawned block render at the primary's width for one
    /// frame.
    last_rect: PixelRect,
    last_rect_blocks: Vec<PixelRect>,
    /// Opens Rex panes' sessions off this thread; `None` until the window installs one, and then
    /// a Rex pane can't open (its tab says so).
    rex_opener: Option<RexOpener>,
    /// The socket Rex panes' relays report to (`rex::reports`); none, they report nowhere.
    report_socket: Option<PathBuf>,
    /// The awake agent keys the last [`retain_all_agents`](Self::retain_all_agents) kept, in the
    /// combined list's order: where an agent that leaves had its neighbours.
    all_agents_order: Vec<String>,
}

// SAFETY: `ns_window` is a raw `NSWindow *` that is only ever read on the main
// thread (Tauri commands + setup all run there). The Mutex in ManagerState enforces
// exclusive access; nothing in Registry sends the pointer across threads.
unsafe impl Send for Registry {}

impl Registry {
    pub fn new(ns_window: *mut c_void, initial_rect: PixelRect) -> Self {
        Registry {
            ns_window,
            tabs: Vec::new(),
            active: None,
            last_rect: initial_rect,
            last_rect_blocks: Vec::new(),
            rex_opener: None,
            report_socket: None,
            all_agents_order: Vec::new(),
        }
    }

    /// Install what opens this window's Rex panes ([`RexOpener`]).
    pub fn set_rex_opener(&mut self, opener: RexOpener) {
        self.rex_opener = Some(opener);
    }

    /// Install the socket this window's Rex panes' relays report to ([`crate::rex::reports`]).
    pub fn set_report_socket(&mut self, path: Option<PathBuf>) {
        self.report_socket = path;
    }

    /// Add a tab. `load_on_open=true` spawns now (eager); `false` declares it
    /// (lazy — spawns on first `activate`). [spec §3]
    ///
    /// A failed *eager* spawn is non-fatal: the tab is still added as a **cold**
    /// entry (it shows in the sidebar and retries on next `activate`/focus) and
    /// the `SurfaceError` is returned for the caller to surface — never a panic,
    /// since one bad surface must not take down the window. A declared tab can't
    /// fail here (no spawn attempted) → always `Ok`. An eager Rex tab asks for its session here
    /// and spawns when the answer lands (`rex_opened`).
    pub fn add(&mut self, spec: &TabSpec, load_on_open: bool) -> Result<(), SurfaceError> {
        self.tabs.push(TabEntry {
            id: spec.id.clone(),
            title: spec.title.clone(),
            primary: Pane::new(spec.clone(), TabSlot::Cold),
            column: None,
            focused: PaneIdx::Primary,
            rex_error: None,
        });
        let mut err = None;
        if load_on_open {
            let idx = self.tabs.len() - 1;
            match self.ensure_spawned(idx, PaneIdx::Primary, true) {
                Ok(_) => self.tabs[idx].primary.surfaces().for_each(|s| s.hide()),
                Err(e) => err = Some(e),
            }
        }
        // A config split is STRUCTURAL: declare the pane now so the tab reads as split from its
        // first snapshot, and spawn it alongside an eager primary so `load_on_open` brings both
        // panes up together (a lazy tab's `activate` already spawns every cold pane). This eager
        // path (`load_on_open` + a config split) is pinned by inspection only — the registry
        // tests run against a null NSWindow and never spawn.
        if spec.split.is_some() {
            let idx = self.tabs.len() - 1;
            self.split(&spec.id);
            if self.tabs[idx].primary.holds_column() {
                match self.ensure_column(idx) {
                    Ok(_) => {
                        let column = self.tabs[idx].column.iter();
                        column.flat_map(Column::surfaces).for_each(|s| s.hide());
                    }
                    Err(e) => log::error!("column spawn failed for tab {:?}: {e}", spec.title),
                }
            }
        }
        err.map_or(Ok(()), Err)
    }

    /// Pin the All Agents tab first in the sidebar. Its main pane holds one agent slot per agent
    /// shown there ([`select_all_agent`](Self::select_all_agent)) and its spec is a stand-in —
    /// no `server`, no commands, `/` as its dir — so every per-project path (probes, ☠ / ⏻, Rex
    /// opens, a split, the dir check) finds nothing to do for it. Idempotent.
    pub fn add_all_agents(&mut self) {
        if self.tabs.iter().any(TabEntry::is_all_agents) {
            return;
        }
        let spec = TabSpec {
            colour: None,
            id: ALL_AGENTS_ID.to_owned(),
            title: ALL_AGENTS_TITLE.to_owned(),
            dir: PathBuf::from("/"),
            shell: String::new(),
            startup: None,
            group: None,
            probe: None,
            kill: None,
            suspend: None,
            tree: false,
            tree_path: Vec::new(),
            split: None,
            server: None,
            resume: None,
        };
        self.tabs.insert(
            0,
            TabEntry {
                id: spec.id.clone(),
                title: spec.title.clone(),
                primary: Pane::new(spec, TabSlot::Cold),
                column: None,
                focused: PaneIdx::Primary,
                rex_error: None,
            },
        );
    }

    /// Take the All Agents tab away, closing its surfaces. Idempotent.
    pub fn remove_all_agents(&mut self) {
        self.remove(ALL_AGENTS_ID);
        self.all_agents_order.clear();
    }

    /// Show agent `key` ([`agent_key`]) in the All Agents tab's main pane through its own surface
    /// on `target`, the agent's block, and hide the one shown before; the agent's project tab is
    /// untouched. The first time, or when the agent has moved to another block, the slot takes
    /// `target`; on screen its surface spawns if cold, else the choice waits for `activate`.
    /// `Err` when this window has no All Agents tab, or the surface failed to spawn.
    pub fn select_all_agent(&mut self, key: &str, target: PaneTarget) -> Result<(), String> {
        let idx = self
            .tabs
            .iter()
            .position(TabEntry::is_all_agents)
            .ok_or("this window has no All Agents tab")?;
        let pane = &mut self.tabs[idx].primary;
        let ready = RexState::Ready(target);
        match pane.agent_mut(key) {
            Some(a) if a.rex != ready => {
                if let TabSlot::Spawned(s) = std::mem::replace(&mut a.slot, TabSlot::Cold) {
                    s.close();
                }
                a.rex = ready;
            }
            Some(_) => {}
            None => pane.agents.push(AgentSlot {
                record_id: key.to_owned(),
                slot: TabSlot::Cold,
                rex: ready,
            }),
        }
        pane.selected = Some(key.to_owned());
        if self.active.as_deref() != Some(ALL_AGENTS_ID) {
            return Ok(());
        }
        let spawned = self.spawn_agent(idx, key);
        // A pane that was blank had no column beside it yet.
        if let Err(e) = self.show_column(idx) {
            log::error!("column spawn failed for tab {ALL_AGENTS_TITLE:?}: {e}");
        }
        spawned.map(|_| ()).map_err(|e| e.to_string())
    }

    /// Give the All Agents tab the scratch column of `project`, the shown agent's project, titled
    /// `title`: its own surfaces on `project`'s column session ([`Column::for_project`]), with
    /// `project`'s split mirrored onto the tab's stand-in spec, so its layout and its column's
    /// stack are `project`'s. The same project, run in the same dir, server, startup and shell,
    /// keeps its column, surfaces and all; another project's, or one whose run changed, is
    /// replaced. `None`, or a project with no split, drops the column, closing its
    /// surfaces. Beside a live main pane the column comes up now. No-op without an All Agents tab.
    pub fn set_all_agents_column(&mut self, project: Option<&TabSpec>, title: &str) {
        let Some(idx) = self.tabs.iter().position(TabEntry::is_all_agents) else {
            return;
        };
        let Some(p) = project.filter(|p| p.split.is_some()) else {
            self.drop_all_agents_column(idx);
            return;
        };
        let t = &mut self.tabs[idx];
        t.primary.spec.split = p.split.clone();
        let mut column = Column::for_project(p);
        column.spec.title = title.to_owned();
        // What the column's session runs in and with: a change is a different column.
        let runs = |s: &TabSpec| {
            (
                s.dir.clone(),
                s.server.clone(),
                s.startup.clone(),
                s.shell.clone(),
            )
        };
        if let Some(c) = t
            .column
            .as_mut()
            .filter(|c| c.pane_key == column.pane_key && runs(&c.spec) == runs(&column.spec))
        {
            c.spec.title = title.to_owned();
            return;
        }
        if let Some(mut old) = t.column.take() {
            old.close_live();
        }
        t.focused = PaneIdx::Primary;
        t.column = Some(column);
        if let Err(e) = self.show_column(idx) {
            log::error!("column spawn failed for tab {ALL_AGENTS_TITLE:?}: {e}");
        }
    }

    /// Take the All Agents tab (at `idx`) its column and mirrored split away, closing the
    /// column's surfaces.
    fn drop_all_agents_column(&mut self, idx: usize) {
        self.tabs[idx].primary.spec.split = None;
        self.close_column(ALL_AGENTS_ID);
    }

    /// Follow the combined list's awake agents, `awake` in its order: close every All Agents slot
    /// whose key isn't there. When the one shown went, the pane is left blank and the key to
    /// select instead comes back: the next agent after it in the list, else the one before, else
    /// the list's first. `None` when nothing shown went, nothing is awake, or there is no All
    /// Agents tab.
    pub fn retain_all_agents(&mut self, awake: &[String]) -> Option<String> {
        let idx = self.tabs.iter().position(TabEntry::is_all_agents)?;
        let order = std::mem::replace(&mut self.all_agents_order, awake.to_vec());
        let pane = &mut self.tabs[idx].primary;
        // The slots' own order stands in for a shown one the last list never held.
        let slots: Vec<String> = pane.agents.iter().map(|a| a.record_id.clone()).collect();
        let (kept, gone): (Vec<AgentSlot>, Vec<AgentSlot>) = std::mem::take(&mut pane.agents)
            .into_iter()
            .partition(|a| awake.contains(&a.record_id));
        pane.agents = kept;
        for a in gone {
            if let TabSlot::Spawned(s) = a.slot {
                s.close();
            }
        }
        let shown = pane.selected.clone()?;
        if awake.contains(&shown) {
            return None;
        }
        pane.selected = None;
        // The column is the shown agent's project's; a blank pane has none.
        self.drop_all_agents_column(idx);
        let order = if order.contains(&shown) { order } else { slots };
        let at = order.iter().position(|k| *k == shown)?;
        let still = |k: &&String| awake.contains(k);
        order[at + 1..]
            .iter()
            .find(still)
            .or_else(|| order[..at].iter().rev().find(still))
            .or(awake.first())
            .cloned()
    }

    /// The agent key the All Agents tab shows, on screen or not (`TabDto.agents_selected`).
    pub fn all_agents_selected(&self) -> Option<&str> {
        let t = self.tabs.iter().find(|t| t.is_all_agents())?;
        t.primary.selected.as_deref()
    }

    /// Whether tab `id` currently has a second pane. Unknown tab = false.
    pub fn is_split(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .is_some_and(|t| t.column.is_some())
    }

    /// Any-pane, not primary-only: a tab is "spawned" if any pane is live — the tab-row live
    /// dot (`activate_tab`'s `live`), so a split tab with only a column block live reads as
    /// spawned.
    pub fn is_spawned(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .is_some_and(TabEntry::live)
    }

    /// Give tab `id` its scratch column ([`Column::new`] over `secondary_spec`): a plain tab's one
    /// block runs the config split's `cmd` when it has one, else no startup command — the
    /// frame's scratch terminal; a Rex tab's opens its session when it first spawns. Idempotent:
    /// splitting an already split tab is a no-op, even if the chrome double-fires. Unknown tab is
    /// a no-op. Callers declare the split the tab's config resolves (`add`, `unload`,
    /// [`split_from_config`](Self::split_from_config), ⌘D reopening a closed one).
    ///
    /// The column is created **Cold**, not spawned: `activate` brings cold panes live, exactly
    /// as a lazily-added tab (`add(load_on_open = false)`) already works. Spawning here would
    /// make this method the only one in the file that must succeed against a live NSWindow,
    /// and would make it untestable — the registry tests run against a null window.
    /// The `split_pane` command calls `activate` right after, so the pane still comes
    /// up immediately for the user.
    ///
    /// Returns whether the tab is split now. An unclaimed Rex session's tab never is: its pane
    /// attaches the session it lists, and a second pane would have to make a session of its own.
    /// Nor does the All Agents tab gain one here: its column is its shown agent's project's
    /// ([`set_all_agents_column`](Self::set_all_agents_column)), so this only answers whether it
    /// has one.
    pub fn split(&mut self, id: &str) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if t.column.is_some() {
            return true;
        }
        if t.is_all_agents() {
            return false;
        }
        let p = &t.primary.spec;
        if crate::rex::unclaimed::is_unclaimed(&p.id, &p.dir, p.server.as_deref()) {
            return false;
        }
        t.column = Some(Column::new(secondary_spec(&t.primary.spec, id)));
        true
    }

    /// Give tab `id` the split its config just gained: record `split` on its spec and declare the
    /// column from it ([`split`](Self::split)). Beside a live primary the column comes up now —
    /// hidden on a background tab, shown on the active one — and the primary's PTY is never
    /// touched; a cold tab just gets the declaration and spawns both on activation. Returns
    /// whether the tab is split now (`false` for an unknown tab).
    pub fn split_from_config(&mut self, id: &str, split: &warden_config::Split) -> bool {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return false;
        };
        self.tabs[idx].primary.spec.split = Some(split.clone());
        if !self.split(id) {
            return false;
        }
        if self.tabs[idx].primary.holds_column() {
            if let Err(e) = self.ensure_column(idx) {
                log::error!(
                    "column spawn failed for tab {:?}: {e}",
                    self.tabs[idx].title
                );
            }
            if self.active.as_deref() == Some(id) {
                self.show_active();
            } else {
                let column = self.tabs[idx].column.iter();
                column.flat_map(Column::surfaces).for_each(|s| s.hide());
            }
        }
        true
    }

    /// Take away the split tab `id`'s config dropped: its column closes
    /// ([`close_column`](Self::close_column)) and its spec forgets the split, so a relaunch no
    /// longer re-declares it. Returns whether there was a column to close.
    pub fn unsplit(&mut self, id: &str) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        t.primary.spec.split = None;
        self.close_column(id)
    }

    /// Drop block `block` of tab `id`'s selected scratch tab, freeing its surface; a scratch tab
    /// left with no block goes, and a column left with no tab — a plain tab's, whose one block
    /// this always is — goes with it. Returns whether there was that block.
    ///
    /// Focus follows: off the closed block to the primary — the record, and, on the visible tab,
    /// the live surface's first responder too: the closed view held it, and with nothing taking
    /// it over the keystrokes go to the bare NSWindow, which beeps.
    pub fn close_block(&mut self, id: &str, block: usize) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        let Some(column) = t.column.as_mut() else {
            return false;
        };
        let tab_survives = column.shown().len() > 1;
        // `close()`, never a bare drop that lets `Drop` free it: `GhosttySurface::drop` treats
        // being dropped without `close()` as a registry bug and says so in debug builds, so a
        // plain drop made the second shell exiting — the way a split ends — print a false bug
        // report every time.
        if !column.remove_block(block) {
            return false;
        }
        if column.tabs.is_empty() {
            t.column = None;
        }
        let refocus = match t.focused {
            PaneIdx::Block(i) if tab_survives && i < block => PaneIdx::Block(i),
            PaneIdx::Block(i) if tab_survives && i > block => PaneIdx::Block(i - 1),
            _ => PaneIdx::Primary,
        };
        self.refocus(id, refocus);
        true
    }

    /// Close Pane for tab `id`'s focused pane (a right-click focuses the pane it opens on): `Ok`
    /// on a shown scratch block, `Err` with the reason while focus waits on a Rex column's open,
    /// `None` in the main pane — or an unknown tab.
    pub fn close_pane_item(&self, id: &str) -> Option<Result<(), String>> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let (PaneIdx::Block(i), Some(column)) = (t.focused, t.column.as_ref()) else {
            return None;
        };
        if column.opening() {
            return Some(Err(COLUMN_OPENING.to_owned()));
        }
        column.block(i).map(|_| Ok(()))
    }

    /// Start closing shown block `i` of tab `id`'s column: a Rex block is Rex's to close, by its
    /// key ([`block_key`]) — its relay's exit and the session's next view land it as a program's
    /// exit does — and focus on it moves to its heir now ([`hand_off_focus`](Self::hand_off_focus));
    /// a plain tab's is warden's, through [`close_block`](Self::close_block). `None` when there is
    /// no such block, or the column's open is still in flight.
    pub fn begin_close_block(&mut self, id: &str, i: usize) -> Option<BlockClose> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref().filter(|c| !c.opening())?;
        let Some(key) = column.rex_key(column.block(i)?) else {
            return Some(BlockClose::Plain);
        };
        if t.focused == PaneIdx::Block(i) {
            self.hand_off_focus(id, i);
        }
        Some(BlockClose::Rex(key))
    }

    /// Close the surface of every Rex column block whose Rex key is `key` ([`Column::rex_key`]) —
    /// a project's own and the All Agents tab's view of it — leaving each slot cold in place: its
    /// relay exited, and whether its block did is the hub's to find out
    /// (`rex::spawn::end_if_exited`) — the session's next view then drops the block, or its end
    /// drops the column ([`close_column`](Self::close_column)); a relay that left for any other
    /// reason reattaches when the tab is next shown. Focus on it stays in the column
    /// ([`hand_off_focus`](Self::hand_off_focus)). Returns whether a live block had that key.
    pub fn release_block(&mut self, key: &str) -> bool {
        let mut released = false;
        for id in self.tabs_holding_block(key) {
            released |= self.release_block_in(&id, key);
        }
        released
    }

    /// The tabs whose column holds a block with Rex key `key`, in any scratch tab.
    fn tabs_holding_block(&self, key: &str) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| {
                t.column
                    .as_ref()
                    .is_some_and(|c| c.slots().any(|b| c.rex_key(b).as_deref() == Some(key)))
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// [`release_block`](Self::release_block) in tab `id` alone.
    fn release_block_in(&mut self, id: &str, key: &str) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        let Some(column) = t.column.as_mut() else {
            return false;
        };
        let focused = match t.focused {
            PaneIdx::Block(i)
                if column
                    .block(i)
                    .is_some_and(|b| column.rex_key(b).as_deref() == Some(key)) =>
            {
                Some(i)
            }
            _ => None,
        };
        let pane_key = column.pane_key.clone();
        let Some(b) = column
            .slots_mut()
            .find(|b| rex_block_key(&pane_key, b).as_deref() == Some(key))
        else {
            return false;
        };
        if !matches!(b.slot, TabSlot::Spawned(_)) {
            return false;
        }
        if let TabSlot::Spawned(s) = std::mem::replace(&mut b.slot, TabSlot::Cold) {
            s.close();
        }
        if let Some(i) = focused {
            self.hand_off_focus(id, i);
        }
        true
    }

    /// Move tab `id`'s focus off its shown block `i`, which is leaving, to the column's heir
    /// ([`Column::heir`]): at once when the shown scratch tab holds it, and pinned as the pending
    /// focus so it holds through the view that drops `i` and shifts its neighbours. With no other
    /// block in the column, to the primary.
    fn hand_off_focus(&mut self, id: &str, i: usize) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let Some(column) = self.tabs[idx].column.as_mut() else {
            return self.refocus(id, PaneIdx::Primary);
        };
        let Some(heir) = column.heir(i).map(str::to_owned) else {
            return self.refocus(id, PaneIdx::Primary);
        };
        let shown = column
            .shown()
            .iter()
            .position(|b| b.block_id.as_deref() == Some(heir.as_str()));
        column.pending_focus = Some(heir);
        if let Some(j) = shown {
            self.refocus(id, PaneIdx::Block(j));
        }
    }

    /// Drop tab `id`'s whole scratch column, freeing its surfaces — its Rex session ended.
    /// Focus falls back to the primary, as [`close_block`](Self::close_block) leaves it. Returns
    /// whether there was one.
    pub fn close_column(&mut self, id: &str) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        let Some(mut column) = t.column.take() else {
            return false;
        };
        // `close()`, never a bare drop: `GhosttySurface::drop` treats being dropped without
        // `close()` as a registry bug and says so in debug builds.
        column.close_live();
        self.refocus(id, PaneIdx::Primary);
        true
    }

    /// Point tab `id`'s focus record at `which` and, on the visible tab, its live surface's first
    /// responder too.
    fn refocus(&mut self, id: &str, which: PaneIdx) {
        let is_active = self.active.as_deref() == Some(id);
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.focused = which;
        if is_active {
            if let Some(s) = t.shown(which) {
                s.focus();
            }
        }
    }

    /// The pane of tab `id` lying to `side` of its focused one, on screen: a config split with
    /// `side = "left"` draws its column first. From the primary that is the column's first block;
    /// from any block, the primary. `None` for an unknown tab, one whose column shows no block,
    /// or when the focused pane is already the one on that side.
    pub fn pane_to(&self, id: &str, side: Side) -> Option<PaneIdx> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let left = self.split_side(id) == Some(warden_config::SplitSide::Left);
        pane_toward(t.block(0).is_some(), left, t.focused, side)
    }

    /// Give pane `which` of tab `id` keyboard focus by focusing its shown surface; its
    /// `SurfaceSignal::Focused` then records the pane (`WindowManager::handle_surface_focused`).
    /// False when the pane has no live surface.
    pub fn focus_pane_surface(&self, id: &str, which: PaneIdx) -> bool {
        let Some(s) = self.shown_surface(id, which) else {
            return false;
        };
        s.focus();
        true
    }

    /// The live surface pane `which` of tab `id` puts on screen, if any.
    pub fn shown_surface(&self, id: &str, which: PaneIdx) -> Option<&GhosttySurface> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.shown(which))
    }

    /// Point keyboard focus at one of tab `id`'s panes. Returns false (and changes
    /// nothing) if that pane does not exist. Focus given here supersedes a block still waiting
    /// for it ([`focus_block`](Self::focus_block)).
    pub fn focus_pane(&mut self, id: &str, which: PaneIdx) -> bool {
        let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        if !t.has_pane(which) {
            return false;
        }
        // Only a move supersedes a pending block: warden's own refocus of the pane it already
        // had comes back here as a Focused echo and must not undo it.
        if t.focused != which {
            if let Some(c) = t.column.as_mut() {
                c.pending_focus = None;
            }
        }
        t.focused = which;
        true
    }

    /// Which pane of tab `id` has focus. `None` for an unknown tab.
    pub fn focused_pane(&self, id: &str) -> Option<PaneIdx> {
        self.tabs.iter().find(|t| t.id == id).map(|t| t.focused)
    }

    #[cfg(test)]
    pub fn secondary_spec_for_test(&self, id: &str) -> Option<TabSpec> {
        self.tabs
            .iter()
            .find(|t| t.id == id)?
            .column
            .as_ref()
            .map(|c| c.spec.clone())
    }

    /// Test-only: give tab `id`'s column one scratch tab holding the single Rex block `block`,
    /// as a landed view of its session would.
    #[cfg(test)]
    pub fn land_column_block_for_test(&mut self, id: &str, block: &str) {
        use crate::rex::layout::Frac;
        let column = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|t| t.column.as_mut())
            .expect("tab has a column");
        column.sync(ColumnOpened {
            endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
            session_id: "session:col".into(),
            windows: vec![crate::rex::column::ScratchWindow {
                window_id: "w1".into(),
                label: "w1".into(),
                layout: Layout::Block {
                    block_id: block.into(),
                    rect: Frac {
                        x: 0.0,
                        y: 0.0,
                        w: 1.0,
                        h: 1.0,
                    },
                },
            }],
            active: None,
            revision: (0, 0),
        });
    }

    /// Test-only: the keys of tab `id`'s selected scratch tab's blocks, in layout order.
    #[cfg(test)]
    pub fn scratch_block_keys(&self, id: &str) -> Vec<String> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.column.as_ref())
            .map(|c| c.shown().iter().map(|b| b.spec.id.clone()).collect())
            .unwrap_or_default()
    }

    /// Is tab `id` a placeholder — the tab moved whole into a pop-out's registry? The hot-reload
    /// reconcile (`manager::apply_tab_reconcile`) consults this to leave the placeholder alone: a
    /// config diff must never remove or respawn a tab whose surfaces it doesn't hold, or
    /// `adopt_tab` loses the slot the tab comes home to. `id` is the same `Tab::key`
    /// (`id`-else-normalized-`dir`) the registry keys every entry on.
    pub fn is_placeholder(&self, id: &str) -> bool {
        self.tabs.iter().any(|t| t.id == id && t.is_placeholder())
    }

    /// Whether this registry holds tab `id` itself — present, and not a placeholder for a tab
    /// moved to another window.
    pub fn holds_tab(&self, id: &str) -> bool {
        self.tabs.iter().any(|t| t.id == id && !t.is_placeholder())
    }

    /// Does tab `id` have a `probe` command (⇒ a presence dot the scheduler tracks)? `activate_tab`
    /// consults this so it only arms a session-start await when cold-spawning a tab that actually
    /// has a session to come up — a probe-less tab has no dot, so awaiting one would just burst to
    /// CAP for nothing. A Rex tab's dot comes from Rex, not the scheduler, so it never has one.
    /// Unknown id ⇒ `false`.
    pub fn tab_has_probe(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .any(|t| t.id == id && runs_probe(&t.primary.spec))
    }

    /// Stand tab `id`'s placeholder where its cold entry is: the tab is out in a pop-out while
    /// this window is rebuilt (closed, then reopened), so its row reads popped out, nothing here
    /// spawns for it, and [`adopt_tab`](Self::adopt_tab) has its slot to come home to. Call it on
    /// a cold entry only — a live surface would be dropped without `close()`. Unknown tab = no-op:
    /// it left the config while out, and its return drops it.
    pub fn stand_placeholder(&mut self, id: &str) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            *t = t.placeholder();
        }
    }

    /// Test-only: give tab `id`'s main pane cold agent slots for `records`, `selected` among them,
    /// with no terminal in hand — so nothing can spawn against the null test window.
    #[cfg(test)]
    pub fn force_agents(&mut self, id: &str, records: &[&str], selected: Option<&str>) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.primary.agents = records
                .iter()
                .map(|r| AgentSlot {
                    record_id: (*r).to_string(),
                    slot: TabSlot::Cold,
                    rex: RexState::Idle,
                })
                .collect();
            t.primary.selected = selected.map(str::to_string);
        }
    }

    /// Test-only: [`force_agents`](Self::force_agents) with each agent's terminal in hand, as an
    /// open leaves the ones not yet shown. Only safe on a tab that never goes on screen here.
    #[cfg(test)]
    pub fn force_ready_agents(&mut self, id: &str, records: &[&str], selected: Option<&str>) {
        self.force_agents(id, records, selected);
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            for a in &mut t.primary.agents {
                a.rex = RexState::Ready(PaneTarget {
                    endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
                    session_id: "session:s".into(),
                    block_id: format!("block:{}", a.record_id),
                });
            }
        }
    }

    /// The agent tab `id`'s main pane shows: its selected one, while the tab is the one on screen
    /// here. `activate` and `select_agent` show that agent's surface and hide the rest by it.
    pub fn visible_agent(&self, id: &str) -> Option<&str> {
        if self.active.as_deref() != Some(id) {
            return None;
        }
        let pane = &self.tabs.iter().find(|t| t.id == id)?.primary;
        pane.selected.as_deref().filter(|r| pane.agent(r).is_some())
    }

    /// The agent keys of tab `id`'s main pane ([`agent_pane_key`]), in list order; empty for a tab
    /// holding no agents.
    #[cfg(test)]
    pub fn agent_keys(&self, id: &str) -> Vec<String> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| {
                t.primary
                    .agents
                    .iter()
                    .map(|a| agent_pane_key(id, &a.record_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Show agent `record_id` in tab `id`'s main pane and hide its others. On the visible tab its
    /// surface spawns (attaching its terminal) if cold, is sized to the pane and takes focus when
    /// the main pane has it; off screen the choice waits for `activate`. Returns whether the tab
    /// has that agent; an unknown one changes nothing.
    pub fn select_agent(&mut self, id: &str, record_id: &str) -> Result<bool, SurfaceError> {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return Ok(false);
        };
        let pane = &mut self.tabs[idx].primary;
        if pane.agent(record_id).is_none() {
            return Ok(false);
        }
        pane.selected = Some(record_id.to_string());
        if self.active.as_deref() != Some(id) {
            return Ok(true);
        }
        let spawned = self.spawn_agent(idx, record_id);
        self.show_active();
        spawned.map(|_| true)
    }

    /// What a lifecycle op on tab `id`'s agent tabs needs to know of its main pane (as a user
    /// [`RexOpen`]), or `None` for a tab whose main pane holds no agent tabs — a placeholder's
    /// among them, whose agents are the pop-out's.
    pub fn agent_request(&self, id: &str) -> Option<RexOpen> {
        let t = self
            .tabs
            .iter()
            .find(|t| t.id == id && !t.is_placeholder())?;
        let spec = &t.primary.spec;
        if !hosts_agents(spec, PaneIdx::Primary) {
            return None;
        }
        Some(RexOpen {
            pane_key: spec.id.clone(),
            server: spec.server.clone()?,
            dir: spec.dir.clone(),
            startup: spec.startup.clone(),
            label: session_label(&t.title, PaneIdx::Primary),
            token: 0,
            agents: true,
            resume: spec.resume.clone(),
            stack: stack_of(spec),
        })
    }

    /// [`agent_request`](Self::agent_request) for every tab here whose main pane holds agent tabs,
    /// in sidebar order.
    pub fn agent_requests(&self) -> Vec<RexOpen> {
        self.tabs
            .iter()
            .filter_map(|t| self.agent_request(&t.id))
            .collect()
    }

    /// Every tab here whose main pane holds agent tabs, in sidebar order: the projects the All
    /// Agents list draws from.
    pub fn rex_projects(&self) -> Vec<crate::rex::all_agents::ProjectRef> {
        self.tabs
            .iter()
            .filter(|t| self.agent_request(&t.id).is_some())
            .map(|t| crate::rex::all_agents::ProjectRef {
                id: t.id.clone(),
                title: t.title.clone(),
                colour: t.colour().bar_bg,
            })
            .collect()
    }

    /// The configured tabs' ids in sidebar order: every tab but the pinned All Agents one, which
    /// no config order names.
    pub fn tab_order(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| !t.is_all_agents())
            .map(|t| t.id.clone())
            .collect()
    }

    /// The active tab when its main pane holds agent tabs — where ⌘T, ⌘⇧T and Sleep Agent act.
    pub fn active_agent_tab(&self) -> Option<&str> {
        let id = self.active.as_deref()?;
        self.agent_request(id).map(|_| id)
    }
    /// Follow a lifecycle op's answer in tab `id`'s main pane: one slot per live agent `found`
    /// lists, keeping each surface still on its terminal and closing the rest, and
    /// `found.selected` selected. On the visible tab the selected agent spawns and shows. With
    /// nothing live the pane settles asleep, so only a user open asks again. A pane holding no
    /// agents is left for its next open to reconcile unless it is on screen and either open and
    /// blank or `asked` (this window ran the op), so an answer this window didn't ask for never
    /// brings a cold tab live or settles a pane over its own open in flight. A placeholder is
    /// left alone: the pop-out holding the tab follows the op.
    pub fn sync_agents(
        &mut self,
        id: &str,
        found: AgentsOpened,
        asked: bool,
    ) -> Result<(), SurfaceError> {
        let Some(idx) = self
            .tabs
            .iter()
            .position(|t| t.id == id && !t.is_placeholder())
        else {
            return Ok(());
        };
        let active = self.active.as_deref() == Some(id);
        let pane = &mut self.tabs[idx].primary;
        let blank = pane.rex == RexState::Asleep;
        if !hosts_agents(&pane.spec, PaneIdx::Primary)
            || (pane.agents.is_empty() && !(active && (asked || blank)))
        {
            return Ok(());
        }
        let mut old = std::mem::take(&mut pane.agents);
        for (record_id, target) in found.agents {
            let ready = RexState::Ready(target);
            let slot = match old.iter().position(|a| a.record_id == record_id) {
                Some(i) => {
                    let mut a = old.remove(i);
                    if a.rex != ready {
                        // A surface here on another terminal (the agent was woken again) is
                        // stale.
                        if matches!(a.slot, TabSlot::Spawned(_)) {
                            if let TabSlot::Spawned(s) =
                                std::mem::replace(&mut a.slot, TabSlot::Cold)
                            {
                                s.close();
                            }
                        }
                        a.rex = ready;
                    }
                    a
                }
                None => AgentSlot {
                    record_id,
                    slot: TabSlot::Cold,
                    rex: ready,
                },
            };
            pane.agents.push(slot);
        }
        for a in old {
            if let TabSlot::Spawned(s) = a.slot {
                s.close();
            }
        }
        if let Some(selected) = found.selected {
            pane.selected = Some(selected);
        }
        if pane.agents.is_empty() {
            pane.selected = None;
            pane.rex = RexState::Asleep;
        } else if pane.rex.opening().is_none() {
            pane.rex = RexState::Idle;
        }
        if !active {
            return Ok(());
        }
        let spawned = match self.tabs[idx].primary.selected.clone() {
            Some(r) => self.spawn_agent(idx, &r).map(|_| ()),
            None => Ok(()),
        };
        // A pane that was blank had no column beside it yet.
        if self.tabs[idx].primary.holds_column() {
            if let Err(e) = self.ensure_column(idx) {
                log::error!(
                    "column spawn failed for tab {:?}: {e}",
                    self.tabs[idx].title
                );
            }
        }
        self.show_active();
        spawned
    }

    /// Close agent `record_id`'s surface in tab `id`'s main pane ahead of its window closing (sleep
    /// or close), so the relay's end isn't taken for the agent exiting. Its slot stays, cold, for
    /// the op's answer to settle ([`sync_agents`](Self::sync_agents)).
    pub fn release_agent(&mut self, id: &str, record_id: &str) {
        let Some(a) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|t| t.primary.agent_mut(record_id))
        else {
            return;
        };
        if matches!(a.slot, TabSlot::Spawned(_)) {
            if let TabSlot::Spawned(s) = std::mem::replace(&mut a.slot, TabSlot::Cold) {
                s.close();
            }
        }
    }

    /// Snapshot every tab for the chrome.
    ///
    /// `warn` is **derived here, per render** — deliberately not cached on the entry.
    /// A tab's directory can appear or vanish long after the tab is materialized, and
    /// `set_meta` relabels a kept tab without touching a cached flag, so a cached ⚠
    /// would outlive the directory arriving. The filesystem is the one
    /// source of truth for "does this dir exist"; don't reintroduce a copy. The cost is
    /// one `stat` per tab, and this runs per sidebar render (window init / reconcile /
    /// activate), not per frame. A remote Rex tab's dir is a path on its server, so it isn't
    /// checked here. A failed Rex open's reason outranks the dir check.
    ///
    /// A Rex tab always offers ☠ (it destroys the tab's Rex sessions) and a presence dot (from
    /// Rex, not its `probe`).
    pub fn tab_dtos(&self) -> Vec<TabDto> {
        self.tabs
            .iter()
            .map(|t| TabDto {
                id: t.id.clone(),
                title: t.title.clone(),
                warn: t.rex_error.clone().or_else(|| {
                    let spec = &t.primary.spec;
                    let unclaimed = crate::rex::unclaimed::is_unclaimed(
                        &spec.id,
                        &spec.dir,
                        spec.server.as_deref(),
                    );
                    (!is_remote(spec) && !unclaimed && !spec.dir.exists())
                        .then(|| format!("directory not found: {}", spec.dir.display()))
                }),
                spawned: t.live(),
                group: t.primary.spec.group.clone(),
                has_probe: t.primary.spec.probe.is_some() || t.primary.spec.server.is_some(),
                has_kill: t.end_target(EndSession::Destroy).is_some(),
                has_suspend: t.end_target(EndSession::Suspend).is_some(),
                has_cmd: start_cmd(&t.primary.spec).is_some(),
                tree: t.primary.spec.tree,
                tree_path: t.primary.spec.tree_path.clone(),
                detached: t.is_placeholder(),
                // Read straight off the `TabEntry` already in hand: re-finding `t` in `self.tabs`
                // by id for every row would turn this map into an O(n²) pass.
                secondary_spawned: t.column.as_ref().is_some_and(Column::live),
                split: t.column.is_some(),
                split_layout: t.primary.spec.split.as_ref().map(|s| SplitLayoutDto {
                    side: match s.side {
                        warden_config::SplitSide::Left => "left",
                        warden_config::SplitSide::Right => "right",
                    },
                    size: s.size,
                }),
                column: t.column.as_ref().map(Column::dto),
                agents: hosts_agents(&t.primary.spec, PaneIdx::Primary),
                colour: t.colour(),
                server: t.primary.spec.server.clone(),
                all_agents: t.is_all_agents(),
                agents_selected: t
                    .is_all_agents()
                    .then(|| t.primary.selected.clone())
                    .flatten(),
                presence: None, // filled by the manager's PresenceCache, not the Registry
            })
            .collect()
    }

    /// `(id, dir, title, probe_cmd)` for every tab with a configured probe — the
    /// work-list the probe runner snapshots. Includes cold tabs (a session can
    /// exist while warden's own surface is unloaded — that's the point). Excludes Rex tabs:
    /// Rex reports their sessions (`rex_tabs`). Excludes placeholders: a popped-out tab is probed
    /// in the pop-out holding it.
    pub fn probe_targets(&self) -> Vec<ProbeTarget> {
        self.tabs
            .iter()
            .filter(|t| runs_probe(&t.primary.spec) && !t.is_placeholder())
            .filter_map(|t| {
                t.primary.spec.probe.as_ref().map(|p| {
                    (
                        t.id.clone(),
                        t.primary.spec.dir.clone(),
                        t.title.clone(),
                        p.clone(),
                    )
                })
            })
            .collect()
    }

    /// How to end tab `id`'s session the `how` way ([`TabEntry::end_target`]), else `None` for an
    /// unknown tab too.
    pub fn end_target(&self, id: &str, how: EndSession) -> Option<EndTarget> {
        self.tabs.iter().find(|t| t.id == id)?.end_target(how)
    }

    /// How each of this window's tabs `running` picks (by id) sleeps, in sidebar order: the tabs
    /// out in a pop-out included, through their placeholders. All Agents has no session of its
    /// own, and an unclaimed row's session is no project of this window's, so neither is here.
    pub fn window_sleep(&self, running: &dyn Fn(&str) -> bool) -> WindowSleep {
        let mut out = WindowSleep::default();
        for t in &self.tabs {
            let spec = &t.primary.spec;
            let project = t.id != ALL_AGENTS_ID
                && !crate::rex::unclaimed::is_unclaimed(
                    &spec.id,
                    &spec.dir,
                    spec.server.as_deref(),
                );
            if !project || !running(&t.id) {
                continue;
            }
            match t.end_target(EndSession::Suspend) {
                Some(EndTarget::RexSleep { server, panes }) => {
                    out.rex.push(RexTab {
                        id: t.id.clone(),
                        title: t.title.clone(),
                        server,
                        panes,
                    });
                }
                Some(EndTarget::Command(dir, title, cmd)) => {
                    out.commands.push((t.id.clone(), dir, title, cmd));
                }
                Some(EndTarget::Rex(_)) | None => out.stays.push(t.title.clone()),
            }
        }
        out
    }

    /// Whether tab `id` has a terminal standing in this window.
    pub fn tab_live(&self, id: &str) -> bool {
        self.tabs.iter().any(|t| t.id == id && t.live())
    }

    /// Restart tab `id`'s session by typing its startup command into the **live** shell and
    /// submitting it (`TerminalSurface::run_command` — text inject + a real Enter keypress) — the
    /// runtime twin of how the tab launched. Preserves the terminal/scrollback (no respawn). Returns
    /// `false` (no-op) when the tab is unknown, has no startup command (`start_cmd`), or is cold — a cold tab has
    /// no shell to type into and is (re)started by activating it. The chrome only offers this on a
    /// live+startable tab with an absent session, so `false` means a stale/racing click.
    pub fn start_session(&self, id: &str) -> bool {
        let Some(t) = self.tabs.iter().find(|t| t.id == id) else {
            return false;
        };
        let Some(cmd) = start_cmd(&t.primary.spec) else {
            return false;
        };
        match &t.primary.slot {
            TabSlot::Spawned(s) => {
                s.run_command(cmd);
                true
            }
            TabSlot::Cold => false,
            TabSlot::Detached => false, // a placeholder: no local shell
        }
    }

    /// Apply a kept tab's in-place metadata (`TabMeta`, plus its derived `tree`/`tree_path`)
    /// from a hot-reload — NEVER the surface/PTY, so the edit takes effect live without respawn.
    /// Which changes arrive here: `warden_config::reconcile`. No-op if `id` is unknown.
    pub fn set_meta(
        &mut self,
        id: &str,
        meta: &warden_config::TabMeta,
        tree: bool,
        tree_path: Vec<String>,
    ) {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
            t.title = meta.title.clone();
            t.primary.spec.title = meta.title.clone();
            t.primary.spec.group = meta.group.clone();
            t.primary.spec.probe = meta.probe.clone();
            t.primary.spec.kill = meta.kill.clone();
            t.primary.spec.suspend = meta.suspend.clone();
            t.primary.spec.resume = meta.resume.clone();
            t.primary.spec.split = meta.split.clone();
            t.primary.spec.colour = meta.colour;
            // Tree-ness can flip on a kept tab when its group moves between a root
            // section and a plain group (curated↔discovered shadowing) — recomputed
            // upstream in `tab_ops`, so it must be applied here too, not left
            // stale from the prior render.
            t.primary.spec.tree = tree;
            t.primary.spec.tree_path = tree_path;
        }
    }

    /// Which side tab `id`'s config split puts its second pane on, or `None` for an unknown
    /// tab or one whose config declares no split.
    pub fn split_side(&self, id: &str) -> Option<warden_config::SplitSide> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.primary.spec.split.as_ref())
            .map(|s| s.side)
    }

    /// Ids of the tabs with a terminal standing — primary live here, or moved out to a pop-out
    /// (a placeholder) — in sidebar order. What `remember_tabs` records as "loaded". Never the All
    /// Agents tab: its surfaces follow the agents awake now, not a remembered session.
    pub fn loaded_ids(&self) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| (t.primary.live() || t.is_placeholder()) && !t.is_all_agents())
            .map(|t| t.id.clone())
            .collect()
    }

    /// Tab `id`'s (primary pane's) spec, or `None` if unknown.
    pub fn spec_of(&self, id: &str) -> Option<&TabSpec> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| &t.primary.spec)
    }

    /// The display title of tab `id`, or `None` if unknown.
    pub fn tab_title(&self, id: &str) -> Option<String> {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.title.clone())
    }

    /// Map a surface handle back to (tab id, which pane). Every pane and every agent of a main
    /// pane is searched — a secondary's or an agent's bell, notification or child-exit is
    /// otherwise silently unroutable, which is exactly how a split tab would stop badging.
    pub fn locate_surface(&self, surface_id: usize) -> Option<(String, PaneIdx)> {
        let (tab, which, _) = self.locate_key(&self.surface_key(surface_id)?)?;
        Some((tab, which))
    }

    /// The key of the live surface `surface_id`: its pane's spec id (the tab key for a main pane,
    /// `secondary_id` for a plain tab's column block, a Rex block's [`block_key`]) or, for an
    /// agent's surface, its [`agent_key`]. `None` if it isn't in this registry.
    pub fn surface_key(&self, surface_id: usize) -> Option<String> {
        let is = |slot: &TabSlot| matches!(slot, TabSlot::Spawned(s) if s.id() == surface_id);
        self.tabs.iter().find_map(|t| {
            t.keyed()
                .find_map(|(key, _, slot)| is(slot).then(|| key.owned(&t.id)))
        })
    }

    /// The tab, pane and — for an agent's key — agent record that key `key` names here. A block
    /// of a scratch tab not on screen is `Block(i)` of its own tab.
    pub fn locate_key(&self, key: &str) -> Option<(String, PaneIdx, Option<String>)> {
        self.tabs.iter().find_map(|t| {
            t.keyed().find_map(|(k, which, _)| {
                k.is(&t.id, key)
                    .then(|| (t.id.clone(), which, k.agent().map(str::to_string)))
            })
        })
    }

    /// Whether key `key` names an agent tab's slot here: a Rex main pane's agent, or one All
    /// Agents shows.
    pub fn is_agent_key(&self, key: &str) -> bool {
        self.locate_key(key)
            .is_some_and(|(_, _, agent)| agent.is_some())
    }

    /// Whether live surface `surface_id` is an agent tab's ([`is_agent_key`](Self::is_agent_key)).
    pub fn is_agent_surface(&self, surface_id: usize) -> bool {
        self.surface_key(surface_id)
            .is_some_and(|key| self.is_agent_key(&key))
    }

    /// The Rex pane key of live surface `surface_id` ([`surface_key`](Self::surface_key)): what
    /// its size claims and exit check name. For an All Agents surface that is the agent's own
    /// ([`agent_pane_key`]); for a column block's, its column's ([`Column::rex_key`]). `None` for
    /// a plain tab's surface.
    pub fn rex_key_of_surface(&self, surface_id: usize) -> Option<String> {
        let key = self.surface_key(surface_id)?;
        match self.locate_key(&key)? {
            (tab, _, Some(record)) if tab == ALL_AGENTS_ID => Some(agent_pane_key(&tab, &record)),
            (tab, PaneIdx::Block(_), _) => {
                let column = self.tabs.iter().find(|t| t.id == tab)?.column.as_ref()?;
                column.rex_key(column.slots().find(|b| b.spec.id == key)?)
            }
            (tab, _, _) => {
                self.spec_of(&tab)?.server.as_ref()?;
                Some(key)
            }
        }
    }

    /// The id of the tab owning the spawned surface with handle `surface_id`
    /// (`GhosttySurface::id`), if any — routes a per-surface signal (bell /
    /// notification) back to its tab. Thin wrapper over `locate_surface` for
    /// callers that don't care which pane.
    pub fn tab_of_surface(&self, surface_id: usize) -> Option<&str> {
        let (id, _) = self.locate_surface(surface_id)?;
        self.tabs.iter().find(|t| t.id == id).map(|t| t.id.as_str())
    }

    /// Whether live surface `surface_id` is in the on-screen tab where the user can see it: any
    /// main-pane surface of the active tab (its agents included), or one of its column's blocks
    /// that [`on_screen`](Self::on_screen) shows — not a block of a scratch tab not selected,
    /// which stays live but hidden.
    pub fn shows_surface(&self, surface_id: usize) -> bool {
        let Some((tab, which)) = self.locate_surface(surface_id) else {
            return false;
        };
        let Some(t) = self.tabs.iter().find(|t| t.id == tab) else {
            return false;
        };
        match which {
            PaneIdx::Primary => self.active.as_deref() == Some(tab.as_str()),
            PaneIdx::Block(_) => self.on_screen(t).iter().any(|(_, s)| s.id() == surface_id),
        }
    }

    /// The currently-active (on-screen) tab id, if any.
    pub fn active_tab(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// The last reported rect for whichever hole pane `which` occupies. A block whose index no
    /// hole has reported yet takes the nearest block hole before it: a column's, not the main
    /// pane's width.
    fn rect_for(&self, which: PaneIdx) -> PixelRect {
        match which {
            PaneIdx::Primary => self.last_rect,
            PaneIdx::Block(i) => self
                .last_rect_blocks
                .get(i)
                .or(self.last_rect_blocks.last())
                .copied()
                .unwrap_or(self.last_rect),
        }
    }

    /// Where tab `t`'s pane `which` frames: its own hole ([`Pane::rect`]), else the window's
    /// latest for that hole.
    fn tab_rect(&self, t: &TabEntry, which: PaneIdx) -> PixelRect {
        t.pane_rect(which).unwrap_or_else(|| self.rect_for(which))
    }

    /// Ensure the entry at `idx` is spawned (lazy materialization). A cold tab —
    /// never-opened or previously unloaded — spawns a fresh surface from its spec.
    /// A spawn failure leaves the tab cold and returns the error (the caller
    /// surfaces it); the tab can be retried by activating it again. Never panics.
    /// Spawn pane `which` of tab `idx` if it is `Cold`. Returns `true` iff it spawned **this
    /// call** (the pane was cold) — the signal `activate` forwards so a caller can arm a
    /// session-start await only when a fresh surface actually ran its `initial_input` (an
    /// already-live pane starts nothing). `Ok(false)`, never a panic, if the pane doesn't exist
    /// (e.g. `Block(0)` on an unsplit tab).
    ///
    /// A Rex pane (its spec names a `server`) needs its session first, and finding that is
    /// network work this (main) thread never waits on: a cold Rex pane with no session in hand
    /// asks the window's [`RexOpener`] for one and stays cold (`Ok(false)`) until
    /// [`rex_opened`](Self::rex_opened) lands the answer and spawns it. One open per pane is in
    /// flight at a time. With a session in hand it spawns `warden-relay` on it
    /// (`rex::spawn::effective_spec`), using the session up — the next spawn asks again, so an
    /// unload/relaunch reattaches whatever the session is by then.
    ///
    /// A main pane holding agents ([`hosts_agents`]) asks once for all of them
    /// (`RexOpen.agents`) and then spawns only its selected agent's surface. `auto` says warden,
    /// not the user, is opening it: after an open that found nothing live (`RexState::Asleep`)
    /// only a user open asks again.
    fn ensure_spawned(
        &mut self,
        idx: usize,
        which: PaneIdx,
        auto: bool,
    ) -> Result<bool, SurfaceError> {
        if let PaneIdx::Block(_) = which {
            return self.ensure_column(idx);
        }
        let all_agents = self.tabs[idx].is_all_agents();
        let agents = all_agents || hosts_agents(&self.tabs[idx].primary.spec, which);
        let stack = stack_of(&self.tabs[idx].primary.spec);
        let tab = &mut self.tabs[idx];
        let label = session_label(&tab.title, which);
        let pane = &mut tab.primary;
        if !matches!(pane.slot, TabSlot::Cold) {
            return Ok(false);
        }
        // The All Agents tab shows only agents' surfaces; with none chosen its pane stays blank.
        if all_agents && pane.agents.is_empty() {
            return Ok(false);
        }
        if agents && !pane.agents.is_empty() {
            let shown = pane
                .selected
                .clone()
                .filter(|r| pane.agent(r).is_some())
                .or_else(|| pane.agents.first().map(|a| a.record_id.clone()));
            pane.selected = shown.clone();
            return match shown {
                Some(r) => self.spawn_agent(idx, &r),
                None => Ok(false),
            };
        }
        let rex = std::mem::replace(&mut pane.rex, RexState::Idle);
        let spec = match (pane.spec.server.clone(), rex) {
            (None, _) => pane.spec.clone(),
            (Some(_), RexState::Ready(target)) => crate::rex::spawn::effective_spec(
                &pane.spec,
                &target,
                self.report_socket.as_deref(),
            ),
            (Some(_), RexState::Opening { token }) => {
                pane.rex = RexState::Opening { token };
                return Ok(false);
            }
            (Some(_), RexState::Asleep) if auto => {
                pane.rex = RexState::Asleep;
                return Ok(false);
            }
            (Some(server), RexState::Idle | RexState::Asleep) => {
                let req = RexOpen {
                    pane_key: pane.spec.id.clone(),
                    server,
                    dir: pane.spec.dir.clone(),
                    startup: pane.spec.startup.clone(),
                    label,
                    token: 0,
                    agents,
                    resume: pane.spec.resume.clone(),
                    stack,
                };
                match start_open(&self.rex_opener, req) {
                    Ok(token) => pane.rex = RexState::Opening { token },
                    Err(reason) => tab.rex_error = Some(reason),
                }
                return Ok(false);
            }
        };
        let rect = self.tab_rect(&self.tabs[idx], which);
        let s = GhosttySurface::new(self.ns_window, rect, &spec)?;
        log::info!("tab {:?}: spawned {which:?} terminal", self.tabs[idx].title);
        self.tabs[idx].primary.slot = TabSlot::Spawned(s);
        Ok(true)
    }

    /// Bring tab `idx`'s scratch column up: spawn every cold block of its selected scratch tab,
    /// each born at its own hole's rect. A Rex column with no session in hand asks for it first,
    /// as [`ensure_spawned`](Self::ensure_spawned) asks for a Rex pane's ([`RexOpen`] on the
    /// column's key, carrying the tab's `stack`), and spawns when the answer lands; with one, each
    /// block runs `warden-relay` on its own Rex block. Returns whether any block spawned this
    /// call; the first block that fails to spawn stops the rest, which stay cold.
    fn ensure_column(&mut self, idx: usize) -> Result<bool, SurfaceError> {
        let stack = stack_of(&self.tabs[idx].primary.spec);
        let tab = &mut self.tabs[idx];
        let all_agents = tab.is_all_agents();
        let Some(column) = tab.column.as_mut() else {
            return Ok(false);
        };
        // The All Agents tab's column is its project's session, under the project's title.
        let title = if all_agents {
            &column.spec.title
        } else {
            &tab.title
        };
        let label = session_label(title, PaneIdx::Block(0));
        if let (Some(server), None) = (column.spec.server.clone(), &column.session) {
            if column.rex.opening().is_some() {
                return Ok(false);
            }
            let req = RexOpen {
                pane_key: column.pane_key.clone(),
                server,
                dir: column.spec.dir.clone(),
                startup: column.spec.startup.clone(),
                label,
                token: 0,
                agents: false,
                resume: column.spec.resume.clone(),
                stack,
            };
            match start_open(&self.rex_opener, req) {
                Ok(token) => column.rex = RexState::Opening { token },
                Err(reason) => tab.rex_error = Some(reason),
            }
            return Ok(false);
        }
        let mut spawned = false;
        for i in 0..column.shown().len() {
            spawned |= self.spawn_block(idx, i)?;
        }
        Ok(spawned)
    }

    /// Spawn block `i` of tab `idx`'s selected scratch tab if it is cold: a plain block's spec, or
    /// a relay on its Rex block. Born at ITS OWN hole's rect — see `last_rect_blocks`. Returns
    /// whether it spawned this call.
    fn spawn_block(&mut self, idx: usize, i: usize) -> Result<bool, SurfaceError> {
        let t = &self.tabs[idx];
        let Some(column) = t.column.as_ref() else {
            return Ok(false);
        };
        let Some(b) = column.block(i).filter(|b| matches!(b.slot, TabSlot::Cold)) else {
            return Ok(false);
        };
        let spec = match (&column.session, &b.block_id) {
            (_, None) if !column.is_rex() => b.spec.clone(),
            (Some((endpoint, session_id)), Some(block_id)) => {
                let target = PaneTarget {
                    endpoint: endpoint.clone(),
                    session_id: session_id.clone(),
                    block_id: block_id.clone(),
                };
                crate::rex::spawn::effective_spec(&b.spec, &target, self.report_socket.as_deref())
            }
            // A Rex block with no session (or no block) in hand has nothing to attach yet.
            _ => return Ok(false),
        };
        let rect = self.tab_rect(t, PaneIdx::Block(i));
        let s = GhosttySurface::new(self.ns_window, rect, &spec)?;
        log::info!("tab {:?}: spawned column block {i} terminal", t.title);
        match self.tabs[idx].column.as_mut().and_then(|c| c.block_mut(i)) {
            Some(b) => b.slot = TabSlot::Spawned(s),
            None => s.close(),
        }
        Ok(true)
    }

    /// Spawn agent `record_id`'s surface in tab `idx`'s main pane if it is cold with its terminal
    /// in hand: a relay on that agent's block, under its [`agent_key`], born at the main pane's
    /// rect. Returns whether it spawned this call.
    fn spawn_agent(&mut self, idx: usize, record_id: &str) -> Result<bool, SurfaceError> {
        let t = &self.tabs[idx];
        let Some(a) = t.primary.agent(record_id) else {
            return Ok(false);
        };
        let (TabSlot::Cold, RexState::Ready(target)) = (&a.slot, &a.rex) else {
            return Ok(false);
        };
        let mut spec = t.primary.spec.clone();
        spec.id = agent_key(&t.id, record_id);
        let spec = crate::rex::spawn::effective_spec(&spec, target, self.report_socket.as_deref());
        let rect = self.tab_rect(t, PaneIdx::Primary);
        let s = GhosttySurface::new(self.ns_window, rect, &spec)?;
        log::info!(
            "tab {:?}: spawned agent {record_id:?} terminal",
            self.tabs[idx].title
        );
        match self.tabs[idx].primary.agent_mut(record_id) {
            Some(a) => a.slot = TabSlot::Spawned(s),
            None => s.close(),
        }
        Ok(true)
    }

    /// Kill tab `id`'s surface + PTY, returning it to cold (it respawns a fresh
    /// shell on next focus, exactly like a never-opened tab). No-op if the tab is
    /// unknown or already cold. If the killed tab was the active one, switch to an
    /// already-**live** neighbour so unloading never spawns a fresh surface just to
    /// fill the hole (see `shell_core::pick_live_neighbour`); return that neighbour's
    /// id for the chrome to move its highlight to. `None` if nothing live remains —
    /// the chrome then blanks the hole rather than waking a cold tab. A placeholder is left
    /// as it is: the tab's terminals are the pop-out's, and a cold entry here would look locally
    /// respawnable, spawning a second surface for the same identity.
    pub fn unload(&mut self, id: &str) -> Option<String> {
        let idx = self
            .tabs
            .iter()
            .position(|t| t.id == id && !t.is_placeholder())?;
        // Act on every pane: a cold split respawns split, so the column (if any) stays present
        // and only its slots move to `Cold` alongside the primary's.
        let t = &mut self.tabs[idx];
        let any_closed = t.close_live();
        let pane = &mut t.primary;
        // An open still in flight is no longer wanted: its answer lands stale.
        pane.rex = RexState::Idle;
        // The agents go with their surfaces; the next open reconciles them afresh.
        pane.agents.clear();
        pane.selected = None;
        // A Rex column lets go of its session as the main pane does: the next open finds whatever
        // the session is by then.
        if let Some(c) = t.column.as_mut().filter(|c| c.is_rex()) {
            c.rex = RexState::Idle;
            c.session = None;
            c.pending_focus = None;
            c.tabs.clear();
            c.selected = 0;
        }
        if matches!(t.focused, PaneIdx::Block(i) if t.block(i).is_none()) {
            t.focused = PaneIdx::Primary;
        }
        // The All Agents pane is blank now, so it has no shown project's column.
        if t.is_all_agents() {
            self.drop_all_agents_column(idx);
        }
        // A config split whose shell exited comes back on relaunch — this is the relaunch. Declared
        // cold; the next `activate` spawns it with the primary.
        if self.tabs[idx].column.is_none() && self.tabs[idx].primary.spec.split.is_some() {
            self.split(id);
        }
        if !any_closed {
            return None;
        }
        log::info!("tab {:?}: unloaded", self.tabs[idx].title);
        if self.active.as_deref() == Some(id) {
            return self.lean_to_live_neighbour(idx);
        }
        None
    }

    /// Land the answer to the Rex open `token` for pane `pane_key` (main thread). Stale unless
    /// that pane is still waiting on exactly that open. A failure leaves the pane cold with the
    /// reason on its tab's `warn`; the next activate asks again. A session brings the pane live:
    /// the visible tab is re-activated (shown and focused, as a click would have), any other is
    /// spawned hidden, and either way a Rex primary that just went live brings its declared
    /// split up after it, as `activate` would.
    ///
    /// An agent pane's answer gives it one slot per live agent and spawns only the selected one's
    /// surface. With nothing live the pane stays cold and settles `Asleep`: no automatic open asks
    /// again, and nothing is put on screen.
    pub fn rex_opened(
        &mut self,
        pane_key: &str,
        token: u64,
        result: Result<RexAnswer, String>,
    ) -> RexLanded {
        let waiting = |t: &TabEntry| {
            if t.primary.spec.id == pane_key && t.primary.rex.opening() == Some(token) {
                return Some(PaneIdx::Primary);
            }
            let c = t.column.as_ref()?;
            (c.pane_key == pane_key && c.rex.opening() == Some(token)).then_some(PaneIdx::Block(0))
        };
        let Some((idx, which)) = self
            .tabs
            .iter()
            .enumerate()
            .find_map(|(i, t)| Some((i, waiting(t)?)))
        else {
            return RexLanded::Stale;
        };
        if which != PaneIdx::Primary {
            return self.column_opened(idx, result);
        }
        let tab = &mut self.tabs[idx];
        let pane = &mut tab.primary;
        match result {
            Err(reason) => {
                pane.rex = RexState::Idle;
                tab.rex_error = Some(reason);
                RexLanded::Failed
            }
            Ok(answer) => {
                match answer {
                    RexAnswer::Pane(target) => pane.rex = RexState::Ready(target),
                    RexAnswer::Column(_) => {
                        pane.rex = RexState::Idle;
                        tab.rex_error = Some("Rex answered a main pane with a column".to_owned());
                        return RexLanded::Failed;
                    }
                    RexAnswer::Agents(found) => {
                        pane.agents = found
                            .agents
                            .into_iter()
                            .map(|(record_id, target)| AgentSlot {
                                record_id,
                                slot: TabSlot::Cold,
                                rex: RexState::Ready(target),
                            })
                            .collect();
                        pane.selected = found.selected;
                        // Every agent asleep: the pane stays blank, and the column comes up as
                        // beside a live one.
                        pane.rex = match pane.agents.is_empty() {
                            true => RexState::Asleep,
                            false => RexState::Idle,
                        };
                    }
                }
                tab.rex_error = None;
                let id = tab.id.clone();
                if self.active.as_deref() == Some(id.as_str()) {
                    return RexLanded::Opened(self.activate(&id).map(|_| ()));
                }
                // The column spawns only beside a primary live in this registry — the gate
                // `activate` and `ensure_spawned_by_id` share.
                let spawned = self.spawn_panes(idx, true).map(|_| ());
                self.tabs[idx].surfaces().for_each(|s| s.hide());
                RexLanded::Opened(spawned)
            }
        }
    }

    /// [`rex_opened`](Self::rex_opened) for tab `idx`'s column: its session's windows become the
    /// scratch tabs ([`Column::sync`]), and the blocks spawn beside a live primary — shown on the
    /// visible tab, hidden on any other.
    fn column_opened(&mut self, idx: usize, result: Result<RexAnswer, String>) -> RexLanded {
        let tab = &mut self.tabs[idx];
        let Some(column) = tab.column.as_mut() else {
            return RexLanded::Stale;
        };
        column.rex = RexState::Idle;
        let opened = match result {
            Ok(RexAnswer::Column(opened)) => opened,
            Ok(_) => {
                tab.rex_error = Some("Rex answered a column with a single pane".to_owned());
                return RexLanded::Failed;
            }
            Err(reason) => {
                tab.rex_error = Some(reason);
                return RexLanded::Failed;
            }
        };
        column.sync(opened);
        tab.rex_error = None;
        RexLanded::Opened(self.show_column(idx))
    }

    /// Bring tab `idx`'s column up after it changed: its selected scratch tab's cold blocks spawn
    /// beside a live primary, and the visible tab is put on screen again; any other's surfaces
    /// stay hidden.
    fn show_column(&mut self, idx: usize) -> Result<(), SurfaceError> {
        let t = &mut self.tabs[idx];
        if matches!(t.focused, PaneIdx::Block(i) if t.block(i).is_none()) {
            t.focused = match t.column.as_ref().map_or(0, |c| c.shown().len()) {
                0 => PaneIdx::Primary,
                n => PaneIdx::Block(n - 1),
            };
        }
        let spawned = if self.tabs[idx].primary.holds_column() {
            self.ensure_column(idx).map(|_| ())
        } else {
            Ok(())
        };
        if self.active.as_deref() == Some(self.tabs[idx].id.as_str()) {
            self.show_active();
        } else {
            self.tabs[idx].surfaces().for_each(|s| s.hide());
        }
        spawned
    }

    /// Follow tab `id`'s column session as Rex has it now (`opened`, from the hub's view of it):
    /// surviving blocks keep their surfaces, gone ones close, new ones come up cold — and spawn
    /// at once when the tab is on screen — and the selection stays on its window or leans to its
    /// neighbour ([`Column::sync`]). A tab with no Rex column, or whose column's open is still in
    /// flight or not yet made, is left for that open to land; a snapshot older than the one the
    /// column follows — read on a worker before it, posted after — is ignored.
    pub fn sync_column(&mut self, id: &str, opened: ColumnOpened) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let Some(column) = self.tabs[idx].column.as_mut() else {
            return;
        };
        if !column.is_rex() || column.session.is_none() || opened.revision < column.revision {
            return;
        }
        column.sync(opened);
        self.take_pending_focus(idx);
        if let Err(e) = self.show_column(idx) {
            log::error!("couldn't open a scratch block of tab {id:?}: {e}");
        }
    }

    /// Give Rex block `block_id` of tab `id`'s column keyboard focus: now, when the shown scratch
    /// tab holds it, else once a [`sync_column`](Self::sync_column) shows it — a block Rex just
    /// made reaches warden with its next view.
    pub fn focus_block(&mut self, id: &str, block_id: &str) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let Some(column) = self.tabs[idx].column.as_mut() else {
            return;
        };
        column.pending_focus = Some(block_id.to_owned());
        if self.take_pending_focus(idx) && self.active.as_deref() == Some(id) {
            self.show_active();
        }
    }

    /// Move tab `idx`'s focus to its column's pending block when the shown scratch tab holds
    /// it, clearing the pending one. Returns whether it moved.
    fn take_pending_focus(&mut self, idx: usize) -> bool {
        let t = &mut self.tabs[idx];
        let Some(column) = t.column.as_mut() else {
            return false;
        };
        let Some(i) = column.pending_focus.as_deref().and_then(|b| {
            column
                .shown()
                .iter()
                .position(|s| s.block_id.as_deref() == Some(b))
        }) else {
            return false;
        };
        column.pending_focus = None;
        t.focused = PaneIdx::Block(i);
        true
    }

    /// Tab `id`'s Rex column's session, `(server, session id)`, once its open has landed.
    fn column_session(&self, id: &str) -> Option<(String, String)> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref()?;
        let (_, session) = column.session.as_ref()?;
        Some((column.spec.server.clone()?, session.clone()))
    }

    /// The tabs whose Rex column is `server`'s session `session_id`.
    pub fn columns_on(&self, server: &str, session_id: &str) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|t| {
                self.column_session(&t.id)
                    .is_some_and(|(s, sid)| s == server && sid == session_id)
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// Show scratch tab `tab` of tab `id`'s column: its blocks spawn if cold and the tab is on
    /// screen, and the other scratch tabs' surfaces hide. Focus in the column moves to the new
    /// tab's first block. Returns each newly shown live Rex block's size, framed at its own hole,
    /// for `rex::size` to send as [`set_pane_frame`](Self::set_pane_frame)'s are; `None` when the
    /// column has no such tab.
    pub fn select_scratch(&mut self, id: &str, tab: usize) -> Option<Vec<PaneSize>> {
        let idx = self.tabs.iter().position(|t| t.id == id)?;
        let t = &mut self.tabs[idx];
        let column = t.column.as_mut().filter(|c| tab < c.tabs.len())?;
        column.selected = tab;
        if let PaneIdx::Block(_) = t.focused {
            t.focused = PaneIdx::Block(0);
        }
        if let Err(e) = self.show_column(idx) {
            log::error!("couldn't open a scratch block of tab {id:?}: {e}");
        }
        let column = self.tabs[idx].column.as_ref()?;
        if !column.is_rex() {
            return Some(Vec::new());
        }
        Some(
            column
                .shown()
                .iter()
                .filter_map(|b| PaneSize::of(column.rex_key(b)?, b.surface()?))
                .collect(),
        )
    }

    /// Tab `id`'s Rex column as `(pane key, dir, server)` — what a new scratch tab opens on — or
    /// `None` for a tab with no column, a plain one, or a Rex one whose open hasn't landed. The
    /// server is the column's own, so All Agents names its shown project's.
    pub fn rex_column(&self, id: &str) -> Option<(String, PathBuf, String)> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref().filter(|c| c.is_rex() && !c.opening())?;
        Some((
            column.pane_key.clone(),
            column.spec.dir.clone(),
            column.spec.server.clone()?,
        ))
    }

    /// Why tab `id`'s Rex column can't take a new scratch tab, split or tab close now: still
    /// opening, or Rex hasn't answered the last one. `None` when it can, or there's no Rex column.
    pub fn column_change_blocked(&self, id: &str) -> Option<&'static str> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        t.column.as_ref().filter(|c| c.is_rex())?.change_blocked()
    }

    /// Which Rex answer tab `id`'s column waits on: an open ([`COLUMN_OPENING`]) or a change
    /// ([`COLUMN_CHANGING`]). `None` when none is pending — a column whose open failed included.
    pub fn column_in_flight(&self, id: &str) -> Option<&'static str> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref().filter(|c| c.is_rex())?;
        if column.rex.opening().is_some() {
            Some(COLUMN_OPENING)
        } else if column.changing {
            Some(COLUMN_CHANGING)
        } else {
            None
        }
    }

    /// Mark tab `id`'s Rex column as waiting on a change sent to Rex, until
    /// [`end_column_change`](Self::end_column_change): one at a time, so a press repeated while
    /// Rex is slow doesn't queue a second split behind the first. `Err` is why it can't start.
    pub fn begin_column_change(&mut self, id: &str) -> Result<(), String> {
        if let Some(why) = self.column_change_blocked(id) {
            return Err(why.to_owned());
        }
        let column = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|t| t.column.as_mut())
            .filter(|c| c.is_rex())
            .ok_or("this tab has no Rex scratch column")?;
        column.changing = true;
        Ok(())
    }

    /// Queue a divider resize of tab `id`'s Rex column: its turn, which any resize queued after
    /// it supersedes. `None` without a Rex column.
    pub fn queue_column_resize(&self, id: &str) -> Option<ResizeTurn> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref().filter(|c| c.is_rex())?;
        Some(column.resizes.next())
    }

    /// Rex answered tab `id`'s column change, or it failed: the column takes the next one.
    pub fn end_column_change(&mut self, id: &str) {
        if let Some(c) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|t| t.column.as_mut())
        {
            c.changing = false;
        }
    }

    /// [`rex_column`](Self::rex_column) for a column holding no scratch tab, with the tab's
    /// configured stack: what `RexHub::column_fill` refills it as.
    pub fn empty_rex_column(&self, id: &str) -> Option<(String, PathBuf, Vec<StackPane>)> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        t.column.as_ref().filter(|c| c.tabs.is_empty())?;
        let (key, dir, _) = self.rex_column(id)?;
        Some((key, dir, stack_of(&t.primary.spec)))
    }

    /// The Rex block tab `id`'s focused pane shows, when that is a block of a Rex column.
    pub fn focused_rex_block(&self, id: &str) -> Option<String> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        self.rex_block_id(id, t.focused)
    }

    /// The Rex block pane `pane` of tab `id` shows, when that is a block of a Rex column.
    pub fn rex_block_id(&self, id: &str, pane: PaneIdx) -> Option<String> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let PaneIdx::Block(i) = pane else {
            return None;
        };
        let column = t.column.as_ref().filter(|c| c.is_rex())?;
        column.block(i)?.block_id.clone()
    }

    /// Divider `split_id` of the scratch tab that tab `id`'s column shows.
    pub fn column_divider(&self, id: &str, split_id: &str) -> Option<Divider> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref()?;
        column
            .tabs
            .get(column.selected)?
            .layout
            .dividers()
            .into_iter()
            .find(|d| d.split_id == split_id)
    }

    /// Whether tab `id`'s Rex column shows its session's first window — the one its configured
    /// stack opened as.
    pub fn column_shows_first_window(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .find(|t| t.id == id)
            .and_then(|t| t.column.as_ref())
            .is_some_and(|c| c.is_rex() && !c.tabs.is_empty() && c.selected == 0)
    }

    /// Which scratch tab of tab `id`'s column is Rex window `window_id`.
    pub fn scratch_tab_of_window(&self, id: &str, window_id: &str) -> Option<usize> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        t.column
            .as_ref()?
            .tabs
            .iter()
            .position(|s| s.window_id.as_deref() == Some(window_id))
    }

    /// The Rex window scratch tab `tab` of tab `id`'s landed column is.
    pub fn scratch_window(&self, id: &str, tab: usize) -> Option<String> {
        let t = self.tabs.iter().find(|t| t.id == id)?;
        let column = t.column.as_ref().filter(|c| c.is_rex() && !c.opening())?;
        column.tabs.get(tab)?.window_id.clone()
    }

    /// Whether tab `id` is waiting on a Rex open for its primary pane — cold, with nothing on
    /// screen yet, though activated.
    pub fn is_connecting(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .any(|t| t.id == id && t.primary.rex.opening().is_some())
    }

    /// `(tab id, server)` for every Rex tab, in sidebar order — whose presence Rex reports.
    pub fn rex_tabs(&self) -> Vec<(String, String)> {
        self.tabs
            .iter()
            .filter_map(|t| Some((t.id.clone(), t.primary.spec.server.clone()?)))
            .collect()
    }

    /// Tab `id`, the active one, came home with nothing up: lean to a live neighbour as
    /// [`unload`](Self::unload) does, returning it. `None` for an unknown tab too.
    pub fn lean_away(&mut self, id: &str) -> Option<String> {
        let idx = self.tabs.iter().position(|t| t.id == id)?;
        self.lean_to_live_neighbour(idx)
    }

    /// The active tab at `idx` just lost its terminal: move `active` to an already-**live**
    /// neighbour and return its id, or `None` (hole left blank) when nothing live remains — never
    /// spawning a cold tab just to fill the hole.
    fn lean_to_live_neighbour(&mut self, idx: usize) -> Option<String> {
        self.active = None;
        let live: Vec<bool> = self.tabs.iter().map(TabEntry::live).collect();
        let n = shell_core::pick_live_neighbour(idx, &live)?;
        let next = self.tabs[n].id.clone();
        // The neighbour is already live (pick_live_neighbour only returns spawned tabs), so
        // this activate never spawns and can't fail.
        let _ = self.activate(&next);
        Some(next)
    }

    /// Move tab `id` out of this registry whole, for another window to
    /// [`adopt`](Self::adopt_tab): its entry leaves with every surface (none closed — the PTYs are
    /// what a move preserves), agent and scratch block, and a [`placeholder`](TabEntry::placeholder)
    /// stands at its index, so the row stays where it was and `reconcile` counts the tab present.
    /// `None` for an unknown id or a placeholder: a tab already out has nothing here to move. Nor
    /// does the All Agents tab move: its surfaces show other tabs' agents in this window.
    pub fn take_tab(&mut self, id: &str) -> Option<MovedTab> {
        let idx = self
            .tabs
            .iter()
            .position(|t| t.id == id && !t.is_placeholder() && !t.is_all_agents())?;
        let placeholder = self.tabs[idx].placeholder();
        let entry = Box::new(std::mem::replace(&mut self.tabs[idx], placeholder));
        Some(MovedTab {
            entry,
            from: self.ns_window,
        })
    }

    /// Take in a tab another registry [`took`](Self::take_tab): its live surfaces move into this
    /// window at this window's holes, then the entry fills its placeholder here, or — in a
    /// registry with no tabs, a fresh pop-out — becomes its one tab, active. Each pane forgets the
    /// hole it last reported, which was the other window's, and frames at this window's.
    ///
    /// `Err` hands the tab back: when this registry has tabs but no placeholder for it (reconcile
    /// removed it while it was out) nothing moves; when a surface won't move, every surface
    /// already moved goes back to the window it came from, hidden. Where to land is decided before
    /// any surface moves, so a refusal never strands a surface in a window with no row for it.
    ///
    /// Every pane of the tab ends up shown or hidden as [`show_active`](Self::show_active) says,
    /// since a reparent un-hides each view it moves — a hidden agent's or scratch tab's included.
    pub fn adopt_tab(&mut self, mut tab: MovedTab) -> Result<(), MovedTab> {
        let landing = self
            .tabs
            .iter()
            .position(|t| t.id == tab.entry.id && t.is_placeholder());
        if landing.is_none() && !self.tabs.is_empty() {
            return Err(tab);
        }
        if tab.from != self.ns_window {
            let rects: Vec<PixelRect> = tab
                .entry
                .slots_mut()
                .map(|(which, _)| self.rect_for(which))
                .collect();
            let mut moved = Vec::new();
            let mut failed = None;
            for (i, ((_, slot), rect)) in tab.entry.slots_mut().zip(&rects).enumerate() {
                let TabSlot::Spawned(s) = slot else { continue };
                match s.reparent(self.ns_window, *rect) {
                    Ok(()) => moved.push(i),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = failed {
                log::error!(
                    "tab {:?}: move refused, a surface won't move: {e}",
                    tab.entry.title
                );
                // The rect is a stopgap: whichever registry adopts the tab next frames every
                // surface it shows ([`show_active`](Self::show_active)). Hidden, because the
                // reparent un-hid it and the window it is back in holds only a placeholder for it,
                // so nothing there would hide it from over that window's own tab.
                let (from, title) = (tab.from, tab.entry.title.clone());
                for (i, (_, slot)) in tab.entry.slots_mut().enumerate() {
                    if !moved.contains(&i) {
                        continue;
                    }
                    if let TabSlot::Spawned(s) = slot {
                        if let Err(e) = s.reparent(from, rects[i]) {
                            log::error!("tab {title:?}: a surface won't move back: {e}");
                        }
                        s.hide();
                    }
                }
                return Err(tab);
            }
        }
        tab.entry.forget_in_flight();
        // The holes the tab last reported were the other window's; framing there first and
        // correcting a round trip later is the double resize `Pane::rect` exists to prevent.
        tab.entry.primary.rect = None;
        if let Some(c) = tab.entry.column.as_mut() {
            c.slots_mut().for_each(|b| b.rect = None);
        }
        let id = tab.entry.id.clone();
        match landing {
            Some(idx) => self.tabs[idx] = *tab.entry,
            None => {
                self.tabs.push(*tab.entry);
                self.active = Some(id);
            }
        }
        self.show_active();
        Ok(())
    }

    /// Whether this registry's one tab is up ([`TabEntry::up`]) — a pop-out's, whose window has
    /// nothing left to show once it isn't. `false` for a registry holding any other number of
    /// tabs.
    pub fn sole_tab_up(&self) -> bool {
        matches!(self.tabs.as_slice(), [t] if t.up())
    }

    /// Turn tab `id`'s placeholder back into a cold entry: the tab it stood for is gone from
    /// wherever it went, and the row must stop reading popped out. A declared split comes back
    /// declared, cold. No-op for an unknown tab or one that isn't a placeholder.
    pub fn clear_placeholder(&mut self, id: &str) {
        let Some(t) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == id && t.is_placeholder())
        else {
            return;
        };
        t.primary.slot = TabSlot::Cold;
        if t.primary.spec.split.is_some() {
            self.split(id);
        }
    }

    /// Bring tab `id` live in place if it is `Cold`, spawning its surface(s) against this
    /// window — so a never-opened tab can be popped out (pop-out then moves the whole tab,
    /// [`take_tab`](Self::take_tab)). No-op for a pane already `Spawned`, for a placeholder (its
    /// terminals are in another window — never respawn a second one), and for an unknown `id`.
    ///
    /// A split tab's column is spawned too, best-effort: its error is discarded rather than
    /// shadowing the primary's — the same asymmetry `activate` uses, and for the same reason: a
    /// column that won't spawn must not cost the user the pop-out.
    ///
    /// Warden, not the user, is bringing the tab up (`load_on_open` turned on, a pop-out), so an
    /// agent pane left `Asleep` stays so.
    pub fn ensure_spawned_by_id(&mut self, id: &str) -> Result<(), SurfaceError> {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return Ok(());
        };
        let spawned = self.spawn_panes(idx, true).map(|_| ());
        // A new surface lands visible over the active tab's hole; a background tab's stays
        // hidden until it is activated (a pop-out's reparent un-hides its own).
        if self.active.as_deref() != Some(id) {
            self.tabs[idx].surfaces().for_each(|s| s.hide());
        }
        spawned
    }

    /// Spawn tab `idx`'s primary, then its column best-effort, returning the primary's
    /// result — the one answer to "may this registry birth a column surface?", which
    /// `activate`, `ensure_spawned_by_id` and a landed open all ask. The column is gated on the
    /// main pane being up **in this registry** ([`Pane::holds_column`]), never a placeholder's.
    fn spawn_panes(&mut self, idx: usize, auto: bool) -> Result<bool, SurfaceError> {
        let primary = self.ensure_spawned(idx, PaneIdx::Primary, auto);
        if self.tabs[idx].primary.holds_column() {
            if let Err(e) = self.ensure_column(idx) {
                log::error!(
                    "column spawn failed for tab {:?}: {e}",
                    self.tabs[idx].title
                );
            }
        }
        primary
    }

    /// Show + focus tab `id` (spawning it if cold) and hide the rest. Returns `Ok(true)` iff this call
    /// spawned a **fresh** surface (the tab was cold) — so the caller can arm a session-start await
    /// only when `initial_input` actually ran; `Ok(false)` for a warm tab-switch. An unknown id is a
    /// no-op `Ok(false)`.
    ///
    /// If the lazy spawn fails the tab is marked active anyway but stays cold, so the hole shows
    /// the blank placeholder; the error is returned for the caller to surface, and re-activating
    /// retries.
    ///
    /// Warden itself shows the tab (a window's first tab, a hot reload, a landed open), so an
    /// agent pane left `Asleep` stays so; [`activate_user`](Self::activate_user) is the user
    /// selecting it.
    pub fn activate(&mut self, id: &str) -> Result<bool, SurfaceError> {
        self.activate_as(id, true)
    }

    /// [`activate`](Self::activate) for the user selecting tab `id`: an `Asleep` agent pane asks
    /// the hub again, which still wakes nothing.
    pub fn activate_user(&mut self, id: &str) -> Result<bool, SurfaceError> {
        self.activate_as(id, false)
    }

    fn activate_as(&mut self, id: &str, auto: bool) -> Result<bool, SurfaceError> {
        let Some(idx) = self.tabs.iter().position(|t| t.id == id) else {
            return Ok(false);
        };
        // Spawn every cold pane; a secondary failure doesn't block showing the tab.
        let spawned = self.spawn_panes(idx, auto);
        self.active = Some(id.to_string());
        self.show_active();
        spawned
    }

    /// Put the active tab on screen and every other surface away: its main pane shows its one
    /// surface — a main pane holding agents, its [`visible_agent`](Self::visible_agent)'s — and
    /// its column the selected scratch tab's blocks, each sized to its own hole; every other
    /// surface (other scratch tabs' blocks, other agents, other tabs) hides.
    fn show_active(&self) {
        for t in &self.tabs {
            let shown = self.on_screen(t);
            for s in t.surfaces() {
                match shown.iter().find(|(_, v)| std::ptr::eq(*v, s)) {
                    Some(&(which, _)) => {
                        // This tab's own hole, per pane (`tab_rect`): another tab's or another
                        // pane's rect is a wrong size the page corrects a round trip later, a
                        // second resize.
                        s.set_frame(self.tab_rect(t, which));
                        s.show();
                        // Show every pane of the active tab, but focus only the one `focused`
                        // names — focusing each in turn would hand focus to whichever pane
                        // iterates last, by construction order.
                        if which == t.focused {
                            s.focus();
                        }
                    }
                    None => s.hide(),
                }
            }
        }
    }

    /// The surfaces tab `t` puts on screen, each with its pane: none unless it is the active tab;
    /// else its main pane's (its visible agent's, while it holds agents) and its column's selected
    /// scratch tab's live blocks, in layout order.
    fn on_screen<'a>(&self, t: &'a TabEntry) -> Vec<(PaneIdx, &'a GhosttySurface)> {
        if self.active.as_deref() != Some(t.id.as_str()) {
            return Vec::new();
        }
        let pane = &t.primary;
        let main = match self.visible_agent(&t.id) {
            Some(r) => pane.agent(r).and_then(|a| match &a.slot {
                TabSlot::Spawned(s) => Some(s),
                _ => None,
            }),
            None if pane.agents.is_empty() => pane.shown(),
            None => None,
        };
        let blocks = t.column.iter().flat_map(|c| {
            c.shown()
                .iter()
                .enumerate()
                .filter_map(|(i, b)| Some((PaneIdx::Block(i), b.surface()?)))
        });
        main.map(|s| (PaneIdx::Primary, s))
            .into_iter()
            .chain(blocks)
            .collect()
    }

    /// Apply a hole's rect to the pane that occupies it, and remember it for later spawns.
    /// Returns the pane's new size when it is a live Rex pane, for `rex::size` to send while
    /// warden owns its block. A block index past the active tab's selected scratch tab (the
    /// column's first hole always counts) names no hole and is ignored.
    pub fn set_pane_frame(&mut self, which: PaneIdx, rect: PixelRect) -> Vec<PaneSize> {
        let idx = self
            .active
            .as_deref()
            .and_then(|a| self.tabs.iter().position(|t| t.id == a));
        match which {
            PaneIdx::Primary => self.last_rect = rect,
            PaneIdx::Block(i) => {
                let holes = idx
                    .and_then(|x| self.tabs[x].column.as_ref())
                    .map_or(0, |c| c.shown().len())
                    .max(1);
                if i >= holes {
                    return Vec::new();
                }
                let last = self.rect_for(which);
                if self.last_rect_blocks.len() <= i {
                    self.last_rect_blocks.resize(i + 1, last);
                }
                self.last_rect_blocks[i] = rect;
            }
        }
        match idx {
            Some(idx) => self.frame_pane(idx, which, rect),
            None => Vec::new(),
        }
    }

    /// The page's measure of each hidden tab's holes (`measureTabs` in `ui/index.html`): frame
    /// those tabs' surfaces there while they are off screen, so a Rex pane's relay and program
    /// redraw at the new size before the tab is shown, not after. The active tab is
    /// [`set_pane_frame`](Self::set_pane_frame)'s, and a pane already at its rect is left alone.
    /// Returns each reframed live Rex surface's size, as `set_pane_frame` does. A block with no
    /// measure (`None`) keeps its rect, and the blocks after it their own indices.
    pub fn set_tab_rects(
        &mut self,
        rects: &HashMap<String, (PixelRect, Vec<Option<PixelRect>>)>,
    ) -> Vec<PaneSize> {
        let mut sizes = Vec::new();
        for idx in 0..self.tabs.len() {
            let t = &self.tabs[idx];
            if self.active.as_deref() == Some(t.id.as_str()) {
                continue;
            }
            let Some((primary, blocks)) = rects.get(&t.id) else {
                continue;
            };
            let panes = std::iter::once((PaneIdx::Primary, *primary)).chain(
                blocks
                    .iter()
                    .enumerate()
                    .filter_map(|(i, r)| Some((PaneIdx::Block(i), (*r)?))),
            );
            for (which, rect) in panes {
                let t = &self.tabs[idx];
                if t.has_pane(which) && t.pane_rect(which) != Some(rect) {
                    sizes.extend(self.frame_pane(idx, which, rect));
                }
            }
        }
        sizes
    }

    /// Frame every surface of tab `idx`'s pane `which` — for the main pane its own and each
    /// agent's, shown or not; for a block, the block's — at `rect`, and remember it as that pane's
    /// hole ([`Pane::rect`]). Returns the size of each live Rex surface that sends one
    /// ([`sends_size`]), for `rex::size` to send while warden owns its block.
    fn frame_pane(&mut self, idx: usize, which: PaneIdx, rect: PixelRect) -> Vec<PaneSize> {
        let shown = self.shown_rex_keys();
        let active = self.active.as_deref() == Some(self.tabs[idx].id.as_str());
        let t = &mut self.tabs[idx];
        let rex = t.primary.spec.server.is_some();
        let mut sizes = Vec::new();
        let mut size = |key: String, s: &GhosttySurface| {
            if sends_size(&t.id, &key, active, &shown) {
                sizes.extend(PaneSize::of(key, s));
            }
        };
        match which {
            PaneIdx::Primary => {
                let pane = &mut t.primary;
                pane.rect = Some(rect);
                if let TabSlot::Spawned(s) = &pane.slot {
                    s.set_frame(rect);
                    if rex {
                        size(pane.spec.id.clone(), s);
                    }
                }
                for a in &pane.agents {
                    if let TabSlot::Spawned(s) = &a.slot {
                        s.set_frame(rect);
                        size(agent_pane_key(&t.id, &a.record_id), s);
                    }
                }
            }
            PaneIdx::Block(i) => {
                let Some(column) = t.column.as_mut() else {
                    return sizes;
                };
                let pane_key = column.pane_key.clone();
                let Some(b) = column.block_mut(i) else {
                    return sizes;
                };
                b.rect = Some(rect);
                if let TabSlot::Spawned(s) = &b.slot {
                    s.set_frame(rect);
                    if let Some(key) = rex_block_key(&pane_key, b) {
                        size(key, s);
                    }
                }
            }
        }
        sizes
    }

    /// The Rex pane keys of the surfaces the active tab puts on screen ([`on_screen`](Self::on_screen)).
    fn shown_rex_keys(&self) -> Vec<String> {
        self.shown_rex().into_iter().map(|(k, _)| k).collect()
    }

    /// Each live Rex surface the active tab puts on screen, at its size, for `rex::size` to send
    /// while warden owns its block — after a tab switch. A block two of this window's tabs show
    /// (a project's agent, and All Agents) is sized only by the surface on screen, so a switch is
    /// where the newly shown one's size goes back to it; a claim waits on the user's next turn to
    /// the pane, which may never come to a pane the switch didn't focus.
    pub fn shown_rex_sizes(&self) -> Vec<PaneSize> {
        self.shown_rex()
            .into_iter()
            .filter_map(|(k, s)| PaneSize::of(k, s))
            .collect()
    }

    /// The live Rex surfaces the active tab puts on screen, with their Rex pane keys.
    fn shown_rex(&self) -> Vec<(String, &GhosttySurface)> {
        let Some(t) = self
            .active
            .as_deref()
            .and_then(|a| self.tabs.iter().find(|t| t.id == a))
        else {
            return Vec::new();
        };
        self.on_screen(t)
            .into_iter()
            .filter_map(|(_, s)| Some((self.rex_key_of_surface(s.id())?, s)))
            .collect()
    }

    /// The size of the live Rex pane surface `surface_id` shows, or `None` when it shows a plain
    /// pane or isn't in this registry.
    pub fn rex_size_of_surface(&self, surface_id: usize) -> Option<PaneSize> {
        let key = self.rex_key_of_surface(surface_id)?;
        let s = self
            .tabs
            .iter()
            .find_map(|t| t.surfaces().find(|s| s.id() == surface_id))?;
        PaneSize::of(key, s)
    }

    /// Agent `record_id`'s relay in tab `id`'s main pane exited: close its surface and drop its
    /// slot (its window is let go on a worker, `rex::spawn::end_if_exited`). When it was the
    /// selected one the pane selects its nearest running agent — live, or with its terminal in
    /// hand — and, on screen, spawns and shows it; with none running the pane goes cold as
    /// [`unload`](Self::unload) leaves it. `None` for an unknown agent.
    ///
    /// This pick stays apart from `rex::lifecycle::settle`, the records' decider: it chooses among
    /// slots by whether each has a terminal in hand, which no record carries, and the pane must
    /// show something now, before the worker's pass settles the records and `sync_agents` lands.
    ///
    /// In the All Agents tab only the surface closes: its slot stays, cold and still selected,
    /// for [`retain_all_agents`](Self::retain_all_agents) to drop and lean from once the agent
    /// leaves the awake list, or to reattach when shown again if it didn't. The tab never goes
    /// cold.
    pub fn close_agent(&mut self, id: &str, record_id: &str) -> Option<AgentClosed> {
        if id == ALL_AGENTS_ID {
            let t = self.tabs.iter().find(|t| t.id == id)?;
            t.primary.agent(record_id)?;
            self.release_agent(id, record_id);
            return Some(AgentClosed::PaneLive);
        }
        let idx = self.tabs.iter().position(|t| t.id == id)?;
        let pane = &mut self.tabs[idx].primary;
        let at = pane.agents.iter().position(|a| a.record_id == record_id)?;
        // Every agent but this one that can be shown, in list order: live, or still running in
        // Rex with its terminal in hand (only the selected agent ever has a surface).
        let showable: Vec<bool> = pane
            .agents
            .iter()
            .enumerate()
            .map(|(i, a)| {
                i != at
                    && matches!(
                        (&a.slot, &a.rex),
                        (TabSlot::Spawned(_), _) | (TabSlot::Cold, RexState::Ready(_))
                    )
            })
            .collect();
        let column_live = self.tabs[idx].column.as_ref().is_some_and(Column::live);
        if !showable.contains(&true) && !column_live {
            // The pane's last running agent, with nothing else of the tab running: it ends as
            // the tab's does.
            return Some(AgentClosed::PaneCold(self.unload(id)));
        }
        let pane = &mut self.tabs[idx].primary;
        if pane.selected.as_deref() == Some(record_id) {
            pane.selected = shell_core::pick_live_neighbour(at, &showable)
                .map(|n| pane.agents[n].record_id.clone());
        }
        if let TabSlot::Spawned(s) = pane.agents.remove(at).slot {
            s.close();
        }
        if self.active.as_deref() == Some(id) {
            if let Some(next) = self.tabs[idx].primary.selected.clone() {
                if let Err(e) = self.spawn_agent(idx, &next) {
                    log::error!("couldn't open agent {next:?} of tab {id:?}: {e}");
                }
            }
            if !self.tabs[idx].primary.live() && !column_live {
                // Its surface is already closed, so `unload` finds nothing to close and leaves
                // the sidebar where it is; lean from here, as it would have.
                let next = self.unload(id);
                let next = match next {
                    None if self.active.as_deref() == Some(id) => self.lean_to_live_neighbour(idx),
                    next => next,
                };
                return Some(AgentClosed::PaneCold(next));
            }
            self.show_active();
        }
        Some(AgentClosed::PaneLive)
    }

    #[cfg(test)]
    pub fn last_rect_for_test(&self, which: PaneIdx) -> PixelRect {
        self.rect_for(which)
    }

    #[cfg(test)]
    pub fn tab_rect_for_test(&self, id: &str, which: PaneIdx) -> PixelRect {
        let t = self.tabs.iter().find(|t| t.id == id).expect("tab");
        self.tab_rect(t, which)
    }

    /// Remove a tab; close its surface if spawned.
    pub fn remove(&mut self, id: &str) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            let mut entry = self.tabs.remove(pos);
            log::info!("tab {:?}: removed", entry.title);
            entry.close_live();
            if self.active.as_deref() == Some(id) {
                self.active = None;
            }
        }
    }

    /// Reorder entries to match `order` (by id). Ids not in `order` keep their
    /// relative order, appended after the ordered ones. The All Agents tab stays first.
    pub fn reorder(&mut self, order: &[String]) {
        self.tabs.sort_by_key(|t| {
            let at = order.iter().position(|o| o == &t.id).unwrap_or(usize::MAX);
            (!t.is_all_agents(), at)
        });
    }

    /// Destroy all surfaces (called on window close / app exit).
    pub fn close_all(&mut self) {
        for mut entry in self.tabs.drain(..) {
            entry.close_live();
        }
        self.active = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{PixelRect, TabSpec};
    use std::path::PathBuf;

    /// Reads only the tests need.
    trait TestReads {
        /// The agent tab `id`'s main pane has selected, on screen or not; `None` for a pane
        /// holding no agents.
        fn selected_agent(&self, id: &str) -> Option<&str>;
        /// The Rex pane key of tab `id`'s pane `which` (the main pane's `TabSpec.id`, a block's
        /// column's), or `None` when the tab has no such pane or column, or isn't a Rex tab.
        fn rex_pane_key(&self, id: &str, which: PaneIdx) -> Option<String>;
    }

    impl TestReads for Registry {
        fn selected_agent(&self, id: &str) -> Option<&str> {
            let pane = &self.tabs.iter().find(|t| t.id == id)?.primary;
            pane.selected.as_deref().filter(|r| pane.agent(r).is_some())
        }

        fn rex_pane_key(&self, id: &str, which: PaneIdx) -> Option<String> {
            let t = self.tabs.iter().find(|t| t.id == id)?;
            let spec = &t.primary.spec;
            spec.server.as_ref()?;
            Some(match which {
                PaneIdx::Primary => spec.id.clone(),
                PaneIdx::Block(_) => t.column.as_ref()?.pane_key.clone(),
            })
        }
    }

    fn rect() -> PixelRect {
        PixelRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        }
    }
    fn spec(id: &str, dir: &str) -> TabSpec {
        TabSpec {
            colour: None,
            id: id.into(),
            title: id.into(),
            dir: PathBuf::from(dir),
            shell: "fish".into(),
            startup: None,
            group: None,
            probe: None,
            kill: None,
            suspend: None,
            tree: false,
            tree_path: Vec::new(),
            split: None,
            server: None,
            resume: None,
        }
    }
    fn spec_with_probe(id: &str, dir: &str, probe: Option<&str>) -> TabSpec {
        TabSpec {
            colour: None,
            id: id.to_string(),
            title: id.to_string(),
            dir: PathBuf::from(dir),
            shell: "sh".to_string(),
            startup: None,
            group: None,
            probe: probe.map(String::from),
            kill: None,
            suspend: None,
            tree: false,
            tree_path: Vec::new(),
            split: None,
            server: None,
            resume: None,
        }
    }

    #[test]
    fn a_new_tab_is_unsplit() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert!(!r.is_split("a"));
    }

    #[test]
    fn is_split_of_unknown_tab_is_false() {
        let r = Registry::new(std::ptr::null_mut(), rect());
        assert!(!r.is_split("nope"));
    }

    #[test]
    fn declared_tab_is_not_spawned() {
        // ns_window is never dereferenced for a declared (load_on_open=false) tab.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        assert!(!r.is_spawned("t0"));
        // It still shows up in the chrome DTOs.
        let dtos = r.tab_dtos();
        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].id, "t0");
        // A declared tab is cold: the live-dot flag is false until it spawns.
        assert!(!dtos[0].spawned, "declared tab must report spawned = false");
    }

    #[test]
    fn missing_dir_sets_warn_flag() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/no/such/dir/xyz"), false);
        assert!(r.tab_dtos()[0].warn.is_some(), "missing dir must set warn");
    }

    #[test]
    fn warn_tracks_the_dir_live_in_both_directions() {
        // `warn` is derived per render, never cached at add-time. Caching it made the
        // marker lie whenever the directory's existence changed *after* the tab was
        // materialized — the real case: a config edit declared a tab 34s before the
        // repo was cloned into place, so the ⚠ stuck for the rest of the session.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", dir.to_str().unwrap()), false);
        assert!(r.tab_dtos()[0].warn.is_some(), "absent at add time → warn");

        std::fs::create_dir(&dir).unwrap();
        assert!(
            r.tab_dtos()[0].warn.is_none(),
            "dir appeared after add → warn must clear without re-adding the tab"
        );

        std::fs::remove_dir(&dir).unwrap();
        assert!(
            r.tab_dtos()[0].warn.is_some(),
            "dir removed after add → warn must return"
        );
    }

    #[test]
    fn remove_drops_declared_entry() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        let _ = r.add(&spec("t1", "/tmp"), false);
        r.remove("t0");
        let ids: Vec<_> = r.tab_dtos().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["t1".to_string()]);
    }

    #[test]
    fn reorder_reorders_declared_entries() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("a", "/tmp"), false);
        let _ = r.add(&spec("b", "/tmp"), false);
        r.reorder(&["b".to_string(), "a".to_string()]);
        let ids: Vec<_> = r.tab_dtos().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["b".to_string(), "a".to_string()]);
    }

    #[test]
    fn tab_dto_carries_the_project_colour() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s = spec("t0", "/tmp");
        s.colour = Some(warden_config::Colour {
            r: 0x0f,
            g: 0x8a,
            b: 0x8a,
        });
        let _ = r.add(&s, false);
        assert_eq!(r.tab_dtos()[0].colour.bar_bg, "#0f8a8a");
        let meta = |title: &str| warden_config::TabMeta {
            colour: None,
            title: title.to_string(),
            group: None,
            probe: None,
            kill: None,
            suspend: None,
            resume: None,
            split: None,
        };
        r.set_meta("t0", &meta("alpha"), false, vec![]);
        let alpha = r.tab_dtos()[0].colour.bar_bg.clone();
        assert_ne!(alpha, "#0f8a8a", "unpinning derives from the title");
        r.set_meta("t0", &meta("beta"), false, vec![]);
        assert_ne!(
            r.tab_dtos()[0].colour.bar_bg,
            alpha,
            "a new title, a new hue"
        );
    }

    #[test]
    fn set_meta_updates_spec_without_touching_surface() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        assert_eq!(r.tab_dtos()[0].group, None);
        assert!(!r.tab_dtos()[0].has_probe && !r.tab_dtos()[0].has_kill);
        r.set_meta(
            "t0",
            &warden_config::TabMeta {
                colour: None,
                title: "Renamed".to_string(),
                group: Some("backend".into()),
                probe: Some("probe-x".into()),
                kill: Some("kill-y".into()),
                suspend: None,
                resume: None,
                split: None,
            },
            true,
            vec!["gh".into(), "lockyc".into()],
        );
        let d = &r.tab_dtos()[0];
        assert_eq!(d.title, "Renamed", "title relabeled in place");
        assert_eq!(d.group.as_deref(), Some("backend"));
        assert!(d.has_probe, "probe applied in place");
        assert!(d.has_kill, "kill applied in place");
        assert!(d.tree, "tree-ness applied in place");
        assert_eq!(d.tree_path, vec!["gh".to_string(), "lockyc".to_string()]);
        // No respawn — a cold tab stays cold.
        assert!(!r.is_spawned("t0"));
        // Unknown id is a no-op (doesn't panic).
        r.set_meta(
            "nope",
            &warden_config::TabMeta {
                colour: None,
                title: "x".to_string(),
                group: None,
                probe: None,
                kill: None,
                suspend: None,
                resume: None,
                split: None,
            },
            false,
            Vec::new(),
        );
    }

    #[test]
    fn unload_of_cold_tab_is_noop() {
        // A declared (never-spawned) tab has no surface to kill: unload reports no
        // active change and the tab stays put and cold.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        assert_eq!(r.unload("t0"), None);
        assert!(!r.is_spawned("t0"));
        assert_eq!(r.tab_dtos().len(), 1);
    }

    #[test]
    fn unload_of_unknown_tab_is_noop() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        assert_eq!(r.unload("nope"), None);
        assert_eq!(r.tab_dtos().len(), 1);
    }

    // --- detach / attach (pop a tab out) -------------------------------------
    //
    // A real `Spawned` slot needs a live `GhosttySurface`, which needs AppKit — unconstructable
    // in this unit-test process (ns_window is null; every test in this file stays on
    // load_on_open=false for exactly this reason). A placeholder needs none: `stand_placeholder`
    // (or `take_tab` of a cold tab) stands one, and these prove every local operation leaves it
    // alone. Moving a *live* tab between windows needs a real surface, so it's covered by the
    // by-eye checks in docs/native-splits-direction.md instead.

    #[test]
    fn a_placeholder_of_a_split_tab_reads_as_popped_out_and_unsplit() {
        // What the chrome sees for a popped-out split: one popped-out row, no local surface and
        // no column here — the whole tab, column included, is in the pop-out.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        r.split("t0");
        r.stand_placeholder("t0");
        let dto = r.tab_dtos().into_iter().find(|d| d.id == "t0").unwrap();
        assert!(dto.detached);
        assert!(!dto.spawned);
        assert!(!dto.secondary_spawned);
        assert!(!dto.split);
    }

    #[test]
    fn secondary_spec_is_the_split_panes_spec() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        r.split("t0");
        let from_split = r.secondary_spec_for_test("t0").unwrap();
        let derived = secondary_spec(&spec("t0", "/tmp"), "t0");
        assert_eq!(from_split.id, derived.id, "same surface id");
        assert_eq!(from_split.dir, derived.dir);
        assert_eq!(from_split.startup, derived.startup);
        assert_eq!(derived.id, "t0::2");
        assert!(derived.startup.is_none(), "the second pane runs a shell");
    }

    #[test]
    fn a_placeholder_is_still_listed_by_describe() {
        // reconcile-relevant: the placeholder keeps the tab present (not
        // missing → no respawn attempt; not stale → no duplicate add).
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        let _ = r.add(&spec("t1", "/tmp"), false);
        r.stand_placeholder("t0");
        let dtos = r.tab_dtos();
        assert_eq!(dtos.len(), 2, "the placeholder is listed, not dropped");
        let t0 = dtos.iter().find(|d| d.id == "t0").unwrap();
        assert!(t0.detached, "detached: true");
        assert!(!t0.spawned, "spawned: false alongside detached: true");
        assert!(!r.holds_tab("t0") && r.holds_tab("t1"));
    }

    #[test]
    fn unload_of_a_placeholder_is_a_noop() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        r.stand_placeholder("t0");
        assert_eq!(r.unload("t0"), None, "no local surface to kill");
        assert!(r.is_placeholder("t0"), "still a placeholder, not cold");
    }

    #[test]
    fn ensure_spawned_by_id_never_respawns_a_placeholder_or_panics_on_unknown() {
        // Pop-out calls this to bring a COLD tab live before moving it. A placeholder's
        // terminals are in another window — a spawn here would duplicate them — and an unknown
        // id is a clean no-op. The Cold→spawn path needs AppKit and is GUI-only.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        r.stand_placeholder("t0");
        assert!(r.ensure_spawned_by_id("t0").is_ok());
        assert!(r.is_placeholder("t0"), "still a placeholder, not respawned");
        assert!(!r.is_spawned("t0"), "no second surface spawned here");
        assert!(
            r.ensure_spawned_by_id("does-not-exist").is_ok(),
            "unknown id is a clean no-op"
        );
    }

    #[test]
    fn stand_placeholder_makes_a_rebuilt_tab_read_as_popped_out() {
        // An origin window rebuilt while one of its tabs is still popped out: the tab's
        // terminals are in the pop-out, so the rebuilt row must be the placeholder `take_tab`
        // leaves — never a cold slot `activate` would spawn a second terminal into.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut split = spec("t0", "/tmp");
        split.split = Some(warden_config::Split {
            side: warden_config::SplitSide::Right,
            size: 0.5,
            panes: vec![warden_config::StackPane {
                size: 1.0,
                startup: None,
            }],
        });
        r.add(&split, false).unwrap();
        r.stand_placeholder("t0");
        assert!(r.is_placeholder("t0"));
        assert!(r.activate("t0").is_ok());
        assert!(r.ensure_spawned_by_id("t0").is_ok());
        assert!(!r.is_spawned("t0"), "a popped-out tab never spawns locally");
        assert!(r.tab_dtos()[0].detached, "the row renders popped out");
        assert!(!r.is_split("t0"), "its column is the pop-out's");
    }

    #[test]
    fn stand_placeholder_of_unknown_tab_is_a_noop() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.stand_placeholder("nope");
        assert!(r.tab_dtos().is_empty());
    }

    #[test]
    fn tab_dto_carries_the_structural_split_flag_not_just_liveness() {
        // `split` is STRUCTURE (does a secondary pane exist), `secondary_spawned` is LIVENESS.
        // Forwarding only the second is what let a hot-reload rebuild (remove + add → unsplit)
        // leave the chrome rendering a divider over a tab with no second pane.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        let dto = |r: &Registry| r.tab_dtos().into_iter().find(|d| d.id == "a").unwrap();
        assert!(!dto(&r).split, "a fresh tab is unsplit");
        r.split("a");
        let d = dto(&r);
        assert!(d.split, "structurally split the instant `split` runs…");
        assert!(!d.secondary_spawned, "…even though nothing is live yet");
        r.close_block("a", 0);
        assert!(!dto(&r).split);
    }

    #[test]
    fn start_session_noop_for_a_placeholder() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut with_cmd = spec("t0", "/tmp");
        with_cmd.startup = Some("amux".into());
        let _ = r.add(&with_cmd, false);
        r.stand_placeholder("t0");
        assert!(
            !r.start_session("t0"),
            "no local shell to type into once popped out"
        );
    }

    #[test]
    fn remove_of_a_placeholder_does_not_panic_and_drops_it() {
        // Must not attempt to free anything (there is no surface here to
        // free — it lives in the pop-out's registry).
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        let _ = r.add(&spec("t1", "/tmp"), false);
        r.stand_placeholder("t0");
        r.remove("t0");
        let ids: Vec<_> = r.tab_dtos().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, vec!["t1".to_string()]);
    }

    #[test]
    fn close_all_with_a_placeholder_does_not_panic() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec("t0", "/tmp"), false);
        r.stand_placeholder("t0");
        r.close_all();
        assert_eq!(r.tab_dtos().len(), 0);
    }

    #[test]
    fn has_probe_flag_reflects_spec() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec_with_probe("t0", "/tmp", Some("x")), false);
        let _ = r.add(&spec_with_probe("t1", "/tmp", None), false);
        let dtos = r.tab_dtos();
        assert!(dtos[0].has_probe);
        assert!(!dtos[1].has_probe);
    }

    #[test]
    fn probe_targets_lists_only_probe_enabled_tabs() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec_with_probe("t0", "/tmp/a", Some("cmd-a")), false);
        let _ = r.add(&spec_with_probe("t1", "/tmp/b", None), false);
        let targets = r.probe_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].0, "t0");
        assert_eq!(targets[0].1, PathBuf::from("/tmp/a"));
        assert_eq!(targets[0].2, "t0"); // title (= id here)
        assert_eq!(targets[0].3, "cmd-a");
    }

    #[test]
    fn end_flags_reflect_spec_independently() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s_kill = spec("t0", "/tmp");
        s_kill.kill = Some("kill-cmd {dir}".into());
        let mut s_suspend = spec("t1", "/tmp");
        s_suspend.suspend = Some("suspend-cmd".into());
        let _ = r.add(&s_kill, false);
        let _ = r.add(&s_suspend, false);
        let _ = r.add(&spec("t2", "/tmp"), false); // neither
        let d = r.tab_dtos();
        assert!(d[0].has_kill && !d[0].has_suspend);
        assert!(!d[1].has_kill && d[1].has_suspend);
        assert!(!d[2].has_kill && !d[2].has_suspend);
    }

    #[test]
    fn end_target_picks_the_command_for_how() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s = spec("t0", "/tmp/a");
        s.kill = Some("kill {title}".into());
        s.suspend = Some("suspend {title}".into());
        let _ = r.add(&s, false);
        let mut only_kill = spec("t1", "/tmp/b");
        only_kill.kill = Some("kill".into());
        let _ = r.add(&only_kill, false);
        let at = |cmd: &str| {
            Some(EndTarget::Command(
                std::path::PathBuf::from("/tmp/a"),
                "t0".to_string(),
                cmd.to_string(),
            ))
        };
        assert_eq!(r.end_target("t0", EndSession::Destroy), at("kill {title}"));
        assert_eq!(
            r.end_target("t0", EndSession::Suspend),
            at("suspend {title}")
        );
        assert_eq!(r.end_target("t1", EndSession::Suspend), None); // no suspend command
        assert_eq!(r.end_target("nope", EndSession::Destroy), None); // unknown id
    }

    #[test]
    fn window_sleep_sorts_tabs_by_how_they_end() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        let rex = |id: &str, server: &str| {
            let mut s = spec(id, "/tmp");
            s.server = Some(server.into());
            s
        };
        let mut plain = spec("plain", "/tmp/a");
        plain.suspend = Some("suspend {title}".into());
        let mut unclaimed = rex("rex:session:phone", "local");
        unclaimed.dir = PathBuf::new();
        for s in [
            rex("one", "local"),
            rex("two", "box"),
            rex("cold", "local"),
            rex("three", "local"),
            plain,
            spec("bare", "/tmp/b"),
            unclaimed,
        ] {
            let _ = r.add(&s, false);
        }
        let got = r.window_sleep(&|id| id != "cold");
        let tab = |id: &str, server: &str| RexTab {
            id: id.into(),
            title: id.into(),
            server: server.into(),
            panes: vec![id.to_owned(), secondary_id(id)],
        };
        assert_eq!(
            got.rex,
            [
                tab("one", "local"),
                tab("two", "box"),
                tab("three", "local")
            ]
        );
        assert_eq!(
            got.commands,
            [(
                "plain".to_owned(),
                PathBuf::from("/tmp/a"),
                "plain".to_owned(),
                "suspend {title}".to_owned()
            )]
        );
        assert_eq!(got.stays, ["bare"]);
        assert_eq!(got.why(), None);
    }

    #[test]
    fn window_sleep_includes_a_popped_out_tab() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s = spec("out", "/tmp");
        s.server = Some("local".into());
        r.add(&s, false).unwrap();
        r.stand_placeholder("out");
        assert_eq!(r.window_sleep(&|_| true).rex[0].id, "out");
    }

    #[test]
    fn window_sleep_says_why_nothing_sleeps() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("bare", "/tmp"), false).unwrap();
        assert_eq!(r.window_sleep(&|_| false).why(), Some("nothing is running"));
        assert_eq!(
            r.window_sleep(&|_| true).why(),
            Some("no running tab here has a suspend command")
        );
    }

    #[test]
    fn has_cmd_flag_reflects_startup() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s_with = spec("t0", "/tmp");
        s_with.startup = Some("amux".into());
        let _ = r.add(&s_with, false);
        let _ = r.add(&spec("t1", "/tmp"), false); // startup: None
        let dtos = r.tab_dtos();
        assert!(dtos[0].has_cmd);
        assert!(!dtos[1].has_cmd);
    }

    #[test]
    fn respawn_sequence_replaces_spec_for_same_id() {
        // `manager.rs`'s `TabOp` respawn step is exactly this sequence —
        // `remove(id)` then `add(&new_spec, ..)` — applied to a kept tab whose terminal
        // spec (e.g. `dir`) changed but whose id (identity) is unchanged. Prove it swaps
        // the underlying spec in place, with no stray duplicate entry left behind. This
        // is the smallest real unit that proves the respawn mechanic without an
        // AppHandle/WindowManager::apply (which needs a live Tauri app).
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let _ = r.add(&spec_with_probe("t0", "/tmp/old", Some("probe-cmd")), false);
        let _ = r.add(
            &spec_with_probe("t1", "/tmp/other", Some("probe-cmd")),
            false,
        );

        r.remove("t0");
        let _ = r.add(&spec_with_probe("t0", "/tmp/new", Some("probe-cmd")), false);

        let dtos = r.tab_dtos();
        assert_eq!(
            dtos.len(),
            2,
            "respawn must not leave a stray duplicate entry"
        );

        let targets = r.probe_targets();
        let t0_dir = targets.iter().find(|t| t.0 == "t0").unwrap().1.clone();
        assert_eq!(
            t0_dir,
            PathBuf::from("/tmp/new"),
            "respawn must replace the spec (new dir), not keep the stale one"
        );
        assert!(
            !r.is_spawned("t0"),
            "load_on_open=false respawn stays cold until next activate"
        );
    }

    #[test]
    fn start_session_noop_when_cold_no_cmd_or_unknown() {
        // Declared tabs are cold (no ns_window deref). start_session sends nothing and reports false
        // for: a cold tab (even with a startup cmd), a tab without a startup cmd, and an unknown id.
        // The live-send path needs a real surface, so it isn't exercised here (same as focus/spawn).
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut with_cmd = spec("t0", "/tmp");
        with_cmd.startup = Some("amux".into());
        let _ = r.add(&with_cmd, false); // cold, has cmd
        let _ = r.add(&spec("t1", "/tmp"), false); // cold, no cmd
        assert!(!r.start_session("t0"), "cold tab: nothing to type into");
        assert!(
            !r.start_session("t1"),
            "no startup command → nothing to send"
        );
        assert!(!r.start_session("nope"), "unknown id");
    }

    // --- split / close_block / focus_pane -------------------------------------

    #[test]
    fn split_adds_a_secondary_and_close_removes_it() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.split("a");
        assert!(r.is_split("a"));
        assert!(r.close_block("a", 0));
        assert!(!r.is_split("a"));
    }

    fn spec_with_split(id: &str, cmd: Option<&str>) -> TabSpec {
        let mut s = spec(id, "/tmp/a");
        s.split = Some(warden_config::Split {
            side: warden_config::SplitSide::Left,
            size: 0.3,
            panes: vec![warden_config::StackPane {
                size: 1.0,
                startup: cmd.map(String::from),
            }],
        });
        s
    }

    #[test]
    fn add_with_config_split_declares_the_secondary_cold_with_its_cmd() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_split("a", Some("scratch")), false)
            .unwrap();
        assert!(
            r.is_split("a"),
            "a config split is declared at add, not on first ⌘D"
        );
        let sec = r.secondary_spec_for_test("a").unwrap();
        assert_eq!(sec.id, "a::2");
        assert_eq!(sec.startup.as_deref(), Some("scratch"));
        assert_eq!(
            sec.split, None,
            "the second pane carries no split of its own"
        );
        let dto = &r.tab_dtos()[0];
        assert!(dto.split && !dto.secondary_spawned);
        let layout = dto.split_layout.as_ref().unwrap();
        assert_eq!((layout.side, layout.size), ("left", 0.3));
    }

    #[test]
    fn config_split_closed_by_x_comes_back_on_unload() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_split("a", None), false).unwrap();
        assert!(r.close_block("a", 0));
        assert!(!r.is_split("a"));
        // Nothing is live, so `unload` returns None — but it still re-declares the pane, which
        // is what "a closed pane holds only until the tab is relaunched" means structurally.
        assert_eq!(r.unload("a"), None);
        assert!(r.is_split("a"));
        assert_eq!(r.tab_dtos()[0].split_layout.as_ref().unwrap().size, 0.3);
    }

    #[test]
    fn split_from_config_declares_the_column_with_the_new_split() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        let split = spec_with_split("a", Some("scratch")).split.unwrap();
        assert!(r.split_from_config("a", &split));
        assert!(r.is_split("a"));
        assert_eq!(
            r.secondary_spec_for_test("a").unwrap().startup.as_deref(),
            Some("scratch")
        );
        let dto = &r.tab_dtos()[0];
        assert_eq!(dto.split_layout.as_ref().unwrap().side, "left");
        // A cold tab only gets the declaration: nothing spawned.
        assert!(!dto.spawned && !dto.secondary_spawned);
        assert!(!r.split_from_config("nope", &split));
    }

    #[test]
    fn unsplit_closes_the_column_and_forgets_the_split() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_split("a", None), false).unwrap();
        assert!(r.unsplit("a"));
        assert!(!r.is_split("a"));
        assert!(r.tab_dtos()[0].split_layout.is_none());
        // Gone for good: a relaunch no longer re-declares it.
        r.unload("a");
        assert!(!r.is_split("a"));
        assert!(!r.unsplit("a"), "nothing left to close");
    }

    #[test]
    fn set_meta_updates_the_split_layout_live() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_split("a", None), false).unwrap();
        r.set_meta(
            "a",
            &warden_config::TabMeta {
                colour: None,
                group: None,
                probe: None,
                kill: None,
                suspend: None,
                resume: None,
                title: "a".into(),
                split: Some(warden_config::Split {
                    side: warden_config::SplitSide::Right,
                    size: 0.6,
                    panes: vec![warden_config::StackPane {
                        size: 1.0,
                        startup: None,
                    }],
                }),
            },
            false,
            Vec::new(),
        );
        let layout = r.tab_dtos()[0].split_layout.clone().unwrap();
        assert_eq!((layout.side, layout.size), ("right", 0.6));
    }

    #[test]
    fn split_twice_is_a_noop_not_a_third_pane() {
        // "Not a third pane" is enforced by the TYPE, not this assertion — `TabEntry.secondary`
        // is `Option<Pane>`, not a `Vec`, so a third pane is unrepresentable regardless of how
        // many times `split` runs. What this proves is the idempotency half: a second `split`
        // call doesn't somehow clear `secondary` back to `None`.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.split("a");
        r.split("a");
        assert!(r.is_split("a"));
    }

    #[test]
    fn close_block_on_unsplit_tab_is_false() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert!(!r.close_block("a", 0));
    }

    #[test]
    fn the_secondary_runs_a_bare_shell_in_the_tabs_dir() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s = spec("a", "/tmp/a");
        s.startup = Some("amux".into());
        r.add(&s, false).unwrap();
        r.split("a");
        let sec = r.secondary_spec_for_test("a").expect("secondary present");
        assert_eq!(sec.dir, std::path::PathBuf::from("/tmp/a"));
        assert_eq!(sec.shell, s.shell);
        assert_eq!(
            sec.startup, None,
            "the scratch pane must not inherit the tab's cmd"
        );
        assert_ne!(sec.id, s.id, "panes need distinct ids for surface routing");
    }

    #[test]
    fn closing_the_secondary_returns_focus_to_the_primary() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.split("a");
        assert!(r.focus_pane("a", PaneIdx::Block(0)));
        assert_eq!(r.focused_pane("a"), Some(PaneIdx::Block(0)));
        r.close_block("a", 0);
        assert_eq!(r.focused_pane("a"), Some(PaneIdx::Primary));
    }

    #[test]
    fn a_fresh_split_pane_is_cold_not_live() {
        // `is_spawned` is any-pane (see its own doc comment), but that's sufficient here: with
        // `ns_window` null and no `activate` call, neither pane can leave `Cold`, so "not spawned
        // at all" already proves both the fresh secondary and the lazily-added primary are cold.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.split("a");
        assert!(r.is_split("a"));
        assert!(!r.is_spawned("a"), "split must not spawn either pane");
    }

    #[test]
    fn focusing_a_missing_secondary_is_refused() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert!(!r.focus_pane("a", PaneIdx::Block(0)));
        assert_eq!(r.focused_pane("a"), Some(PaneIdx::Primary));
    }

    // --- activate's show/focus loop must honour `focused`, not "last spawned wins" ---
    //
    // `activate` focuses only the pane `t.focused` names, by pairing each surface it shows with
    // its `PaneIdx` and comparing that against it.
    //
    // That cannot be exercised through `Registry::activate` itself in this file's unit
    // tests: every test here runs against `ns_window = null` so panes never leave `Cold`
    // (see the detach/attach block earlier in this file): `GhosttySurface::new` refuses a null
    // window, so `activate` on a cold tab spawns nothing and there is no surface to show or
    // focus. So this test pins the one ingredient that *is* safely testable: that
    // `TabEntry::keyed()` pairs each pane with its own correct `PaneIdx`, primary first, blocks
    // in layout order — the same indexing `on_screen` gives the shown blocks. A wrong pairing
    // here (e.g. two blocks swapped) is exactly the kind of bug that would silently misroute
    // focus; the `.focus()`/`.show()` call sequencing itself is GUI-only verifiable, the same
    // boundary already documented for `attach`/`detach`.
    #[test]
    fn keyed_pairs_each_pane_with_its_own_idx_primary_first() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        let idxs = |r: &Registry, id: &str| -> Vec<(String, PaneIdx)> {
            let t = r.tabs.iter().find(|t| t.id == id).unwrap();
            t.keyed().map(|(k, w, _)| (k.owned(&t.id), w)).collect()
        };
        assert_eq!(
            idxs(&r, "a"),
            [("a".into(), PaneIdx::Primary)],
            "unsplit tab"
        );

        r.split("a");
        assert_eq!(
            idxs(&r, "a"),
            [
                ("a".into(), PaneIdx::Primary),
                ("a::2".into(), PaneIdx::Block(0))
            ],
            "split tab: primary then its block"
        );

        let r = landed_column(vec![scratch("w1", &["x", "y"])]);
        assert_eq!(
            idxs(&r, "t"),
            [
                ("t".into(), PaneIdx::Primary),
                ("t::2#x".into(), PaneIdx::Block(0)),
                ("t::2#y".into(), PaneIdx::Block(1))
            ]
        );
    }

    // --- per-pane geometry ------------------------------------------------------

    #[test]
    fn a_pane_rect_is_remembered_for_later_spawns() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        let wide = PixelRect {
            x: 1.0,
            y: 2.0,
            width: 300.0,
            height: 400.0,
        };
        r.set_pane_frame(PaneIdx::Primary, wide);
        assert_eq!(r.last_rect_for_test(PaneIdx::Primary), wide);
    }

    #[test]
    fn pane_rects_are_remembered_independently() {
        // `last_rect`/`last_rect_blocks` are two fields; this pins that they don't alias.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        let wide = PixelRect {
            x: 1.0,
            y: 2.0,
            width: 300.0,
            height: 400.0,
        };
        let narrow = PixelRect {
            x: 5.0,
            y: 6.0,
            width: 30.0,
            height: 40.0,
        };
        r.set_pane_frame(PaneIdx::Primary, wide);
        r.set_pane_frame(PaneIdx::Block(0), narrow);
        assert_eq!(r.last_rect_for_test(PaneIdx::Primary), wide);
        assert_eq!(r.last_rect_for_test(PaneIdx::Block(0)), narrow);
    }

    #[test]
    fn a_tab_comes_back_at_its_own_hole_not_the_last_tabs() {
        // Tabs' holes differ (an agent list, a split): a tab shown again must frame at the rect
        // its own hole last reported, not at the tab switched away from's.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.add(&spec("b", "/tmp/b"), false).unwrap();
        let full = PixelRect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        };
        let half = PixelRect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 600.0,
        };
        r.active = Some("a".into());
        r.set_pane_frame(PaneIdx::Primary, full);
        r.active = Some("b".into());
        r.set_pane_frame(PaneIdx::Primary, half);
        assert_eq!(r.tab_rect_for_test("a", PaneIdx::Primary), full);
        assert_eq!(r.tab_rect_for_test("b", PaneIdx::Primary), half);
        // A tab never framed yet starts at the window's latest hole.
        r.add(&spec("c", "/tmp/c"), false).unwrap();
        assert_eq!(r.tab_rect_for_test("c", PaneIdx::Primary), half);
    }

    #[test]
    fn the_pages_measure_frames_hidden_tabs_but_not_the_active_one() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.add(&spec("b", "/tmp/b"), false).unwrap();
        r.split("b");
        let shown = PixelRect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        };
        let measured = PixelRect {
            width: 400.0,
            ..shown
        };
        r.active = Some("a".into());
        r.set_pane_frame(PaneIdx::Primary, shown);
        r.set_tab_rects(&HashMap::from([
            ("a".to_string(), (measured, vec![])),
            ("b".to_string(), (measured, vec![Some(measured)])),
            ("gone".to_string(), (measured, vec![])),
        ]));
        assert_eq!(
            r.tab_rect_for_test("a", PaneIdx::Primary),
            shown,
            "the active tab's hole is set_pane_frame's"
        );
        assert_eq!(r.tab_rect_for_test("b", PaneIdx::Primary), measured);
        assert_eq!(r.tab_rect_for_test("b", PaneIdx::Block(0)), measured);
    }

    // --- surface→tab routing ------------------------------------------------------

    #[test]
    fn pane_index_round_trips() {
        assert_eq!(PaneIdx::Primary.index(), 0);
        assert_eq!(PaneIdx::Block(0).index(), 1);
        assert_eq!(PaneIdx::Block(2).index(), 3);
        for i in 0..5 {
            assert_eq!(PaneIdx::from_index(i).index(), i);
        }
        assert_eq!(PaneIdx::from_index(0), PaneIdx::Primary);
        assert_eq!(PaneIdx::from_index(1), PaneIdx::Block(0));
    }

    #[test]
    fn pane_toward_is_by_screen_side() {
        use PaneIdx::Primary;
        const SECONDARY: PaneIdx = PaneIdx::Block(0);
        assert_eq!(
            pane_toward(false, false, Primary, Side::Right),
            None,
            "unsplit"
        );
        assert_eq!(
            pane_toward(false, true, Primary, Side::Left),
            None,
            "unsplit"
        );
        // A right split: primary left, secondary right.
        assert_eq!(
            pane_toward(true, false, Primary, Side::Right),
            Some(SECONDARY)
        );
        assert_eq!(pane_toward(true, false, Primary, Side::Left), None);
        assert_eq!(
            pane_toward(true, false, SECONDARY, Side::Left),
            Some(Primary)
        );
        // A left split: secondary left, primary right.
        assert_eq!(
            pane_toward(true, true, Primary, Side::Left),
            Some(SECONDARY)
        );
        assert_eq!(pane_toward(true, true, Primary, Side::Right), None);
        assert_eq!(
            pane_toward(true, true, SECONDARY, Side::Right),
            Some(Primary)
        );
    }

    #[test]
    fn split_side_reports_the_config_split_only() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_split("a", None), false).unwrap(); // side = Left
        r.add(&spec("b", "/tmp/b"), false).unwrap();
        r.split("b"); // a column with no declared split has no side — never mirrored
        assert_eq!(r.split_side("a"), Some(warden_config::SplitSide::Left));
        assert_eq!(r.split_side("b"), None);
        assert_eq!(r.split_side("nope"), None);
    }

    #[test]
    fn locate_surface_is_none_for_an_unknown_id() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert_eq!(r.locate_surface(999_999), None);
    }

    fn rex_spec(id: &str, server: &str) -> TabSpec {
        let mut s = spec(id, "/tmp");
        s.server = Some(server.into());
        s.startup = Some("amux".into());
        s
    }

    /// A registry whose Rex opener records each request instead of opening anything.
    fn rex_registry() -> (Registry, std::sync::Arc<std::sync::Mutex<Vec<RexOpen>>>) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let log = asked.clone();
        r.set_rex_opener(Box::new(move |req| {
            log.lock().unwrap().push(req);
            Ok(())
        }));
        (r, asked)
    }

    #[test]
    fn probe_targets_excludes_server_tabs() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec_with_probe("plain", "/tmp", Some("p")), false)
            .unwrap();
        let mut rex = spec_with_probe("rex", "/tmp", Some("p"));
        rex.server = Some("local".into());
        r.add(&rex, false).unwrap();
        let ids: Vec<String> = r.probe_targets().into_iter().map(|t| t.0).collect();
        assert_eq!(ids, ["plain"]);
        assert!(
            !r.tab_has_probe("rex"),
            "no probe runs, so no probe burst awaits it"
        );
    }

    #[test]
    fn end_target_destroy_on_server_tab_is_rex_destroy() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut rex = rex_spec("rex", "local");
        rex.kill = Some("k".into());
        rex.suspend = Some("s".into());
        r.add(&rex, false).unwrap();
        let mut plain = spec("plain", "/tmp");
        plain.kill = Some("k".into());
        r.add(&plain, false).unwrap();

        assert_eq!(
            r.end_target("rex", EndSession::Destroy),
            Some(EndTarget::Rex(vec!["rex".into(), "rex::2".into()]))
        );
        assert_eq!(
            r.end_target("rex", EndSession::Suspend),
            Some(EndTarget::RexSleep {
                server: "local".into(),
                panes: vec!["rex".into(), "rex::2".into()],
            }),
            "⏻ sleeps the project through Rex; its suspend command is not run"
        );
        assert!(r.tab_dtos()[0].has_suspend);
        assert_eq!(
            r.end_target("plain", EndSession::Destroy),
            Some(EndTarget::Command(
                "/tmp".into(),
                "plain".into(),
                "k".into()
            ))
        );
    }

    #[test]
    fn remote_rex_tab_sleeps_through_rex() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("remote", "remote-host"), false).unwrap();
        assert!(r.tab_dtos()[0].has_suspend, "no suspend command needed");
        assert_eq!(
            r.end_target("remote", EndSession::Suspend),
            Some(EndTarget::RexSleep {
                server: "remote-host".into(),
                panes: vec!["remote".into(), "remote::2".into()],
            })
        );
    }

    #[test]
    fn a_server_tab_offers_destroy_and_a_presence_dot() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("rex", "local"), false).unwrap();
        let dto = &r.tab_dtos()[0];
        assert!(dto.has_kill, "☠ destroys its Rex sessions");
        assert!(dto.has_probe, "its dot comes from Rex");
    }

    #[test]
    fn a_server_tab_never_offers_start() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("rex", "local"), false).unwrap();
        assert!(
            !r.tab_dtos()[0].has_cmd,
            "opening a Rex tab is its start; typing cmd would land in the running program"
        );
        assert!(!r.start_session("rex"));
    }

    #[test]
    fn a_long_title_caps_the_session_label() {
        let (mut r, asked) = rex_registry();
        let mut s = rex_spec("t", "local");
        s.title = "é".repeat(200);
        r.add(&s, false).unwrap();
        let _ = r.activate("t");
        let asked = asked.lock().unwrap();
        let label = &asked[0].label;
        assert_eq!(label.chars().count(), crate::rex::SESSION_LABEL_MAX);
        assert!(label.starts_with('é'));
    }

    #[test]
    fn activating_a_server_tab_asks_for_its_session_and_stays_cold() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        assert!(!r.activate("t").unwrap(), "nothing spawned yet");
        assert!(r.is_connecting("t"));
        assert!(!r.tab_dtos()[0].spawned);
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 1);
            let req = &asked[0];
            assert_eq!(req.pane_key, "t");
            assert_eq!(req.server, "local");
            assert_eq!(req.dir, PathBuf::from("/tmp"));
            assert_eq!(req.startup.as_deref(), Some("amux"));
            assert_eq!(req.label, "t · main");
        }
        let _ = r.activate("t");
        assert_eq!(
            asked.lock().unwrap().len(),
            1,
            "one open in flight per pane"
        );
    }

    /// A re-popped tab gets a fresh registry under the same label, so a stale answer must never
    /// carry a token the new registry has handed out.
    #[test]
    fn two_registries_never_hand_out_the_same_token() {
        let (mut a, asked_a) = rex_registry();
        let (mut b, asked_b) = rex_registry();
        a.add(&rex_spec("t", "local"), true).unwrap();
        b.add(&rex_spec("t", "local"), true).unwrap();
        let ta = asked_a.lock().unwrap()[0].token;
        let tb = asked_b.lock().unwrap()[0].token;
        assert_ne!(ta, tb);
    }

    #[test]
    fn an_eager_server_tab_asks_at_add() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), true).unwrap();
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(r.is_connecting("t"));
    }

    #[test]
    fn a_failed_open_warns_with_its_reason_and_retries_on_activate() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        let _ = r.activate("t");
        let req = asked.lock().unwrap()[0].clone();
        let landed = r.rex_opened(
            &req.pane_key,
            req.token,
            Err("Rex server unreachable: local".into()),
        );
        assert!(matches!(landed, RexLanded::Failed));
        assert!(!r.is_connecting("t"));
        assert_eq!(
            r.tab_dtos()[0].warn.as_deref(),
            Some("Rex server unreachable: local")
        );
        let _ = r.activate("t");
        assert_eq!(asked.lock().unwrap().len(), 2, "activating again retries");
    }

    #[test]
    fn rex_column_opens_on_secondary_key() {
        let (mut r, asked) = rex_registry();
        r.add(&split_rex_spec("t", 3), false).unwrap();
        // The split pane opens beside a live primary, which needs AppKit: ask for it directly.
        assert!(!r.ensure_spawned(0, PaneIdx::Block(0), false).unwrap());
        let req = column_open(&asked);
        assert_eq!(req.pane_key, secondary_id("t"));
        assert_eq!(
            req.stack.len(),
            3,
            "the column's open carries the tab's stack"
        );
        assert!(!req.agents);
    }

    // --- the scratch column ---------------------------------------------------------

    /// Blocks `ids` stacked top to bottom in equal shares of `y..y + h`, as Rex lays out a stack.
    fn stack_view(ids: &[&str], y: f64, h: f64) -> crate::rex::layout::Layout {
        use crate::rex::layout::{Dir, Frac, Layout};
        let frac = |y, h| Frac {
            x: 0.0,
            y,
            w: 1.0,
            h,
        };
        if let [only] = ids {
            return Layout::Block {
                block_id: (*only).into(),
                rect: frac(y, h),
            };
        }
        let top = h / ids.len() as f64;
        Layout::Split {
            split_id: format!("split-{}", ids[0]),
            dir: Dir::Vertical,
            ratio: 1.0 / ids.len() as f64,
            rect: frac(y, h),
            before: Box::new(stack_view(&ids[..1], y, top)),
            after: Box::new(stack_view(&ids[1..], y + top, h - top)),
        }
    }

    fn scratch(window: &str, blocks: &[&str]) -> crate::rex::column::ScratchWindow {
        crate::rex::column::ScratchWindow {
            window_id: window.into(),
            label: format!("label {window}"),
            layout: stack_view(blocks, 0.0, 1.0),
        }
    }

    fn opened(windows: Vec<crate::rex::column::ScratchWindow>) -> ColumnOpened {
        ColumnOpened {
            endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
            session_id: "session:col".into(),
            windows,
            active: None,
            revision: (0, 0),
        }
    }

    /// Rex tab `id` with a config split of `panes` stack panes.
    fn split_rex_spec(id: &str, panes: usize) -> TabSpec {
        let mut s = rex_spec(id, "local");
        s.split = Some(warden_config::Split {
            side: warden_config::SplitSide::Right,
            size: 0.4,
            panes: (0..panes)
                .map(|i| warden_config::StackPane {
                    size: 1.0 / panes as f64,
                    startup: Some(format!("cmd {i}")),
                })
                .collect(),
        });
        s
    }

    /// The open the column of a recorded registry asked for.
    fn column_open(asked: &std::sync::Mutex<Vec<RexOpen>>) -> RexOpen {
        asked
            .lock()
            .unwrap()
            .iter()
            .find(|q| tab_of_secondary(&q.pane_key).is_some())
            .cloned()
            .expect("the split pane's open")
    }

    /// A registry holding Rex tab `t`, off screen, whose column's open landed with `windows`.
    fn landed_column(windows: Vec<crate::rex::column::ScratchWindow>) -> Registry {
        let (mut r, asked) = rex_registry();
        r.add(&split_rex_spec("t", 3), false).unwrap();
        r.ensure_spawned(0, PaneIdx::Block(0), false).unwrap();
        let req = column_open(&asked);
        let landed = r.rex_opened(
            &req.pane_key,
            req.token,
            Ok(RexAnswer::Column(opened(windows))),
        );
        assert!(matches!(landed, RexLanded::Opened(Ok(()))));
        r
    }

    #[test]
    fn column_landed_declares_one_slot_per_block() {
        let r = landed_column(vec![scratch("w1", &["a", "b", "c"]), scratch("w2", &["d"])]);
        let d = &r.tab_dtos()[0];
        let col = d.column.as_ref().expect("a column");
        assert!(col.rex);
        assert_eq!(col.tabs.len(), 2);
        assert_eq!(col.tabs[1].label, "label w2");
        assert_eq!(col.selected, 0);
        assert_eq!(col.tiles.len(), 3);
        assert_eq!(col.dividers.len(), 2);
        assert!(d.split && !d.secondary_spawned && d.warn.is_none());
        assert_eq!(
            r.scratch_block_keys("t"),
            ["t::2#a", "t::2#b", "t::2#c"],
            "each block answers to its own key"
        );
        assert_eq!(
            r.locate_key("t::2#b"),
            Some(("t".to_string(), PaneIdx::Block(1), None))
        );
    }

    #[test]
    fn sync_column_ignores_a_snapshot_older_than_the_one_it_holds() {
        let at = |revision, windows| ColumnOpened {
            revision,
            ..opened(windows)
        };
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        r.sync_column("t", at((1, 5), vec![scratch("w1", &["a", "n"])]));
        // A worker's read from before that view lands after it.
        r.sync_column("t", at((1, 4), vec![scratch("w1", &["a"])]));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#a", "t::2#n"]);
        // The same view again applies; so does any from a newer connection.
        r.sync_column("t", at((1, 5), vec![scratch("w1", &["a", "n", "m"])]));
        assert_eq!(r.scratch_block_keys("t").len(), 3);
        r.sync_column("t", at((2, 1), vec![scratch("w1", &["a"])]));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#a"]);
    }

    #[test]
    fn sync_column_keeps_surviving_blocks() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b", "c"])]);
        let at = |x: f64| PixelRect {
            x,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        // The tab is off screen: the page's measure frames each block where it stands.
        r.set_tab_rects(&HashMap::from([(
            "t".to_string(),
            (rect(), vec![Some(at(1.0)), Some(at(2.0)), Some(at(3.0))]),
        )]));
        r.sync_column("t", opened(vec![scratch("w1", &["a", "c", "e"])]));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#a", "t::2#c", "t::2#e"]);
        assert_eq!(r.tab_rect_for_test("t", PaneIdx::Block(0)), at(1.0));
        assert_eq!(
            r.tab_rect_for_test("t", PaneIdx::Block(1)),
            at(3.0),
            "c keeps its own slot"
        );
        assert_eq!(r.tab_dtos()[0].column.as_ref().unwrap().tiles.len(), 3);
    }

    #[test]
    fn sync_column_drops_closed_window_and_leans() {
        let three = || {
            vec![
                scratch("w1", &["a"]),
                scratch("w2", &["b"]),
                scratch("w3", &["c"]),
            ]
        };
        let mut r = landed_column(three());
        assert!(r.select_scratch("t", 1).is_some());
        r.focus_pane("t", PaneIdx::Block(0));
        // w2's last block exited, and Rex closed it: its neighbour shows.
        r.sync_column(
            "t",
            opened(vec![scratch("w1", &["a"]), scratch("w3", &["c"])]),
        );
        let col = r.tab_dtos()[0].column.clone().unwrap();
        assert_eq!((col.tabs.len(), col.selected), (2, 1));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#c"]);
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));

        // The last tab closing leans back to the one before it.
        r.sync_column("t", opened(vec![scratch("w1", &["a"])]));
        let col = r.tab_dtos()[0].column.clone().unwrap();
        assert_eq!((col.tabs.len(), col.selected), (1, 0));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#a"]);

        // A selection whose window survives stays on it as others come and go.
        r.sync_column("t", opened(three()));
        assert!(r.select_scratch("t", 2).is_some());
        r.sync_column(
            "t",
            opened(vec![scratch("w2", &["b"]), scratch("w3", &["c"])]),
        );
        assert_eq!(r.tab_dtos()[0].column.as_ref().unwrap().selected, 1);
    }

    #[test]
    fn select_scratch_switches_tiles() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"]), scratch("w2", &["c"])]);
        assert!(r.select_scratch("t", 1).is_some());
        let col = r.tab_dtos()[0].column.clone().unwrap();
        assert_eq!(col.selected, 1);
        assert_eq!(col.tiles.len(), 1);
        assert_eq!(col.tiles[0].block_id, "c");
        assert!(col.dividers.is_empty());
        assert_eq!(r.scratch_block_keys("t"), ["t::2#c"]);
        assert!(r.select_scratch("t", 2).is_none(), "no third tab");
        assert!(r.select_scratch("nope", 0).is_none());
        assert_eq!(r.tab_dtos()[0].column.as_ref().unwrap().selected, 1);
    }

    #[test]
    fn plain_tab_column_is_one_block() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert!(r.tab_dtos()[0].column.is_none());
        r.split("a");
        let col = r.tab_dtos()[0].column.clone().expect("a column");
        assert!(!col.rex);
        assert_eq!((col.tabs.len(), col.selected), (1, 0));
        assert_eq!(col.tiles.len(), 1);
        assert_eq!(
            col.tiles[0].rect,
            crate::rex::layout::Frac {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0
            }
        );
        assert!(col.dividers.is_empty());
        assert_eq!(r.scratch_block_keys("a"), ["a::2"]);
        assert!(r.select_scratch("a", 1).is_none());
        assert_eq!(
            r.rex_column("a"),
            None,
            "a plain column has no session to act on"
        );
        r.focus_pane("a", PaneIdx::Block(0));
        assert_eq!(r.focused_rex_block("a"), None);
    }

    #[test]
    fn a_rex_column_names_its_key_dir_focused_block_and_dividers() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"]), scratch("w2", &["c"])]);
        assert_eq!(
            r.rex_column("t"),
            Some((
                "t::2".to_string(),
                PathBuf::from("/tmp"),
                "local".to_string()
            ))
        );
        assert_eq!(r.rex_column("nope"), None);
        assert_eq!(r.focused_rex_block("t"), None, "the primary has focus");
        assert!(r.focus_pane("t", PaneIdx::Block(1)));
        assert_eq!(r.focused_rex_block("t").as_deref(), Some("b"));
        let d = r
            .column_divider("t", "split-a")
            .expect("the selected tab's divider");
        assert_eq!(
            (d.before_block.as_str(), d.after_block.as_str()),
            ("a", "b")
        );
        assert!(r.column_divider("t", "split-x").is_none());
        assert_eq!(r.scratch_tab_of_window("t", "w2"), Some(1));
        assert_eq!(r.scratch_tab_of_window("t", "w9"), None);
        assert!(r.column_shows_first_window("t"));
        // Another scratch tab's dividers aren't on screen to drag.
        r.select_scratch("t", 1);
        assert!(r.column_divider("t", "split-a").is_none());
        assert!(!r.column_shows_first_window("t"));
        assert!(!r.column_shows_first_window("nope"));
    }

    #[test]
    fn a_split_block_takes_focus_once_rex_shows_it() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"])]);
        r.focus_pane("t", PaneIdx::Block(0));
        // Rex made `n` below `a`; its view hasn't said so yet.
        r.focus_block("t", "n");
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));
        r.sync_column("t", opened(vec![scratch("w1", &["a", "n", "b"])]));
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(1)));
        // Taken once: a later view doesn't pull focus back.
        r.focus_pane("t", PaneIdx::Block(2));
        r.sync_column("t", opened(vec![scratch("w1", &["a", "n", "b"])]));
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(2)));
        // A block already shown takes focus at once.
        r.focus_block("t", "a");
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));
    }

    #[test]
    fn a_rex_tab_with_no_column_has_none_to_act_on() {
        let (mut r, _) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        assert_eq!(r.rex_column("t"), None);
    }

    #[test]
    fn a_block_with_no_measure_keeps_its_rect_and_its_neighbours_their_index() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b", "c"])]);
        let at = |x: f64| PixelRect {
            x,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        r.set_tab_rects(&HashMap::from([(
            "t".to_string(),
            (rect(), vec![Some(at(1.0)), Some(at(2.0)), Some(at(3.0))]),
        )]));
        r.set_tab_rects(&HashMap::from([(
            "t".to_string(),
            (rect(), vec![Some(at(4.0)), None, Some(at(6.0))]),
        )]));
        assert_eq!(r.tab_rect_for_test("t", PaneIdx::Block(0)), at(4.0));
        assert_eq!(r.tab_rect_for_test("t", PaneIdx::Block(1)), at(2.0));
        assert_eq!(r.tab_rect_for_test("t", PaneIdx::Block(2)), at(6.0));
    }

    #[test]
    fn pane_to_crosses_into_column_and_between_blocks() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        assert_eq!(r.pane_to("a", Side::Right), None, "unsplit");
        r.split("a");
        assert_eq!(r.pane_to("a", Side::Right), Some(PaneIdx::Block(0)));
        assert_eq!(r.pane_to("a", Side::Left), None);

        let mut r = landed_column(vec![scratch("w1", &["a", "b", "c"])]);
        assert_eq!(r.pane_to("t", Side::Right), Some(PaneIdx::Block(0)));
        assert!(r.focus_pane("t", PaneIdx::Block(2)));
        assert_eq!(r.pane_to("t", Side::Left), Some(PaneIdx::Primary));
        assert_eq!(r.pane_to("t", Side::Right), None);
        assert!(!r.focus_pane("t", PaneIdx::Block(3)), "no fourth block");
    }

    #[test]
    fn a_rex_column_before_its_open_lands_has_no_block() {
        let (mut r, _) = rex_registry();
        r.add(&split_rex_spec("t", 2), false).unwrap();
        assert!(r.is_split("t"));
        let col = r.tab_dtos()[0].column.clone().unwrap();
        assert!(col.rex && col.tabs.is_empty() && col.tiles.is_empty());
        assert_eq!(r.pane_to("t", Side::Right), None);
        // Nothing to add a scratch tab to yet.
        assert_eq!(col.new_blocked.as_deref(), Some(COLUMN_OPENING));
        assert_eq!(r.rex_column("t"), None);
        let landed = landed_column(vec![scratch("w1", &["a"])]);
        assert_eq!(
            landed.tab_dtos()[0].column.as_ref().unwrap().new_blocked,
            None
        );
    }

    #[test]
    fn a_rex_column_takes_one_change_at_a_time() {
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        r.begin_column_change("t").expect("first change");
        assert_eq!(r.column_change_blocked("t"), Some(COLUMN_CHANGING));
        assert_eq!(
            r.begin_column_change("t"),
            Err(COLUMN_CHANGING.to_owned()),
            "a repeat while Rex is slow queues nothing"
        );
        assert_eq!(
            r.tab_dtos()[0]
                .column
                .as_ref()
                .unwrap()
                .new_blocked
                .as_deref(),
            Some(COLUMN_CHANGING)
        );
        r.end_column_change("t");
        assert_eq!(r.column_change_blocked("t"), None);
        r.begin_column_change("t").expect("the next change");
    }

    #[test]
    fn close_pane_item_on_a_scratch_block() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"])]);
        assert_eq!(r.close_pane_item("t"), None, "the main pane has none");
        assert_eq!(r.close_pane_item("nope"), None);
        assert!(r.focus_pane("t", PaneIdx::Block(1)));
        assert_eq!(r.close_pane_item("t"), Some(Ok(())));
        assert_eq!(
            r.begin_close_block("t", 1),
            Some(BlockClose::Rex("t::2#b".into())),
            "Rex closes it by its block key"
        );
        assert_eq!(
            r.focused_pane("t"),
            Some(PaneIdx::Block(0)),
            "focus leaves it for its heir at once"
        );
        assert_eq!(r.begin_close_block("t", 2), None, "no third block");
    }

    #[test]
    fn close_pane_item_on_a_plain_secondary() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp/a"), false).unwrap();
        r.split("a");
        assert!(r.focus_pane("a", PaneIdx::Block(0)));
        assert_eq!(r.close_pane_item("a"), Some(Ok(())));
        assert_eq!(r.begin_close_block("a", 0), Some(BlockClose::Plain));
        assert!(r.close_block("a", 0));
        assert!(!r.is_split("a"));
        assert_eq!(r.close_pane_item("a"), None);
    }

    #[test]
    fn the_column_session_ending_drops_the_column() {
        let mut r = landed_column(vec![scratch("w1", &["a"]), scratch("w2", &["b"])]);
        r.focus_pane("t", PaneIdx::Block(0));
        assert!(r.close_column("t"));
        assert!(!r.is_split("t"));
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Primary));
        assert!(!r.close_column("t"));
    }

    #[test]
    fn closing_a_block_of_a_rex_column_leans_within_it() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"]), scratch("w2", &["c"])]);
        assert!(r.close_block("t", 0));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#b"]);
        assert!(r.close_block("t", 0), "w1's last block: w1 goes");
        let col = r.tab_dtos()[0].column.clone().unwrap();
        assert_eq!((col.tabs.len(), col.selected), (1, 0));
        assert_eq!(r.scratch_block_keys("t"), ["t::2#c"]);
        assert!(r.close_block("t", 0), "the last block: the column goes");
        assert!(!r.is_split("t"));
    }

    #[test]
    fn a_leaving_block_hands_focus_to_its_neighbour_in_the_column() {
        // The one before it in its scratch tab, kept through the view that drops it.
        let mut r = landed_column(vec![scratch("w1", &["a", "b", "c"])]);
        r.focus_pane("t", PaneIdx::Block(1));
        r.hand_off_focus("t", 1);
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));
        r.sync_column("t", opened(vec![scratch("w1", &["a", "c"])]));
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));

        // The first block: the one after it, which the view then moves up.
        let mut r = landed_column(vec![scratch("w1", &["a", "b", "c"])]);
        r.focus_pane("t", PaneIdx::Block(0));
        r.hand_off_focus("t", 0);
        r.sync_column("t", opened(vec![scratch("w1", &["b", "c"])]));
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Block(0)));
        assert_eq!(r.focused_rex_block("t").as_deref(), Some("b"));

        // A scratch tab's last block: the first block of the tab the column leans to.
        let mut r = landed_column(vec![
            scratch("w1", &["a"]),
            scratch("w2", &["b"]),
            scratch("w3", &["c", "d"]),
        ]);
        r.select_scratch("t", 1);
        r.focus_pane("t", PaneIdx::Block(0));
        r.hand_off_focus("t", 0);
        r.sync_column(
            "t",
            opened(vec![scratch("w1", &["a"]), scratch("w3", &["c", "d"])]),
        );
        assert_eq!(r.focused_rex_block("t").as_deref(), Some("c"));
        // …the one before it, when it was the last tab.
        r.focus_pane("t", PaneIdx::Block(1));
        r.sync_column(
            "t",
            opened(vec![scratch("w1", &["a"]), scratch("w3", &["d"])]),
        );
        r.hand_off_focus("t", 0);
        r.sync_column("t", opened(vec![scratch("w1", &["a"])]));
        assert_eq!(r.focused_rex_block("t").as_deref(), Some("a"));

        // The column's only block: the primary.
        r.hand_off_focus("t", 0);
        assert_eq!(r.focused_pane("t"), Some(PaneIdx::Primary));
    }

    #[test]
    fn a_pending_focus_dies_with_the_users_own_focus_and_the_unload() {
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        let pending = |r: &Registry| r.tabs[0].column.as_ref().unwrap().pending_focus.clone();
        r.focus_block("t", "ghost");
        assert_eq!(pending(&r).as_deref(), Some("ghost"));
        assert!(r.focus_pane("t", PaneIdx::Block(0)));
        assert_eq!(pending(&r), None);
        r.focus_block("t", "ghost");
        // The echo of the focus the pane already had leaves it alone; a move clears it.
        assert!(r.focus_pane("t", PaneIdx::Block(0)));
        assert_eq!(pending(&r).as_deref(), Some("ghost"));
        assert!(r.focus_pane("t", PaneIdx::Primary));
        assert_eq!(pending(&r), None);
        r.focus_block("t", "ghost");
        r.unload("t");
        assert_eq!(pending(&r), None);
    }

    #[test]
    fn a_frame_for_a_block_the_column_lacks_is_ignored() {
        let mut r = landed_column(vec![scratch("w1", &["a", "b"])]);
        r.active = Some("t".into());
        let at = |x: f64| PixelRect {
            x,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        r.set_pane_frame(PaneIdx::Block(1), at(1.0));
        assert_eq!(r.last_rect_for_test(PaneIdx::Block(1)), at(1.0));
        r.set_pane_frame(PaneIdx::Block(1_000_000), at(2.0));
        assert_eq!(
            r.last_rect_blocks.len(),
            2,
            "no hole past the column's blocks"
        );
        // No active tab: the column's first hole is still remembered.
        r.active = None;
        r.set_pane_frame(PaneIdx::Block(0), at(3.0));
        r.set_pane_frame(PaneIdx::Block(1), at(4.0));
        assert_eq!(r.last_rect_for_test(PaneIdx::Block(0)), at(3.0));
        assert_eq!(r.last_rect_for_test(PaneIdx::Block(1)), at(1.0));
    }

    #[test]
    fn an_open_answering_after_unload_is_ignored() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        let _ = r.activate("t");
        let req = asked.lock().unwrap()[0].clone();
        r.unload("t");
        assert!(!r.is_connecting("t"));
        let target = crate::rex::PaneTarget {
            endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
            session_id: "session:s".into(),
            block_id: "block:b".into(),
        };
        let landed = r.rex_opened(&req.pane_key, req.token, Ok(RexAnswer::Pane(target)));
        assert!(matches!(landed, RexLanded::Stale));
        assert!(!r.tab_dtos()[0].spawned);
    }

    fn unclaimed_spec(session: &str) -> TabSpec {
        let mut s = rex_spec(&format!("rex:{session}"), "local");
        s.dir = PathBuf::new();
        s.startup = None;
        s
    }

    #[test]
    fn an_unclaimed_session_tab_has_no_dir_to_miss() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&unclaimed_spec("session:x"), false).unwrap();
        assert_eq!(r.tab_dtos()[0].warn, None);
    }

    #[test]
    fn an_unclaimed_session_tab_refuses_a_split() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&unclaimed_spec("session:x"), false).unwrap();
        r.add(&rex_spec("t", "local"), false).unwrap();
        assert!(
            !r.split("rex:session:x"),
            "its session is shown, never one made for a split"
        );
        assert!(!r.is_split("rex:session:x"));
        assert!(r.split("t"));
        assert!(r.split("t"), "already split");
    }

    #[test]
    fn a_remote_tabs_dir_is_not_checked_here() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut remote = rex_spec("remote", "remote-host");
        remote.dir = PathBuf::from("/no/such/dir/xyz");
        r.add(&remote, false).unwrap();
        let mut local = rex_spec("local", "local");
        local.dir = PathBuf::from("/no/such/dir/xyz");
        r.add(&local, false).unwrap();
        let dtos = r.tab_dtos();
        assert_eq!(dtos[0].warn, None, "a remote dir lives on its server");
        assert!(dtos[1].warn.is_some(), "a local server's dir is this Mac's");
    }

    #[test]
    fn rex_pane_keys_are_the_pane_spec_ids() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.add(&spec("plain", "/tmp"), false).unwrap();
        r.split("t");
        assert_eq!(r.rex_pane_key("t", PaneIdx::Primary).as_deref(), Some("t"));
        assert_eq!(
            r.rex_pane_key("t", PaneIdx::Block(0)).as_deref(),
            Some("t::2")
        );
        assert_eq!(r.rex_pane_key("plain", PaneIdx::Primary), None);
        assert_eq!(r.rex_tabs(), [("t".to_string(), "local".to_string())]);
    }

    // --- agent tabs (a Rex tab's main pane) ----------------------------------
    //
    // A landed agent answer with live agents spawns a relay surface, which needs AppKit; these
    // tests reach agent slots through `force_agents` (no target, so nothing can spawn) or an
    // answer with nothing live, and read which agent a pane shows from `visible_agent`, the
    // decision `activate` and `select_agent` show and hide surfaces by.

    fn nothing_live(r: &mut Registry, req: &RexOpen) -> RexLanded {
        r.rex_opened(
            &req.pane_key,
            req.token,
            Ok(RexAnswer::Agents(AgentsOpened::default())),
        )
    }

    #[test]
    fn selecting_agent_hides_others() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.add(&rex_spec("u", "local"), false).unwrap();
        r.force_agents("t", &["r1", "r2", "r3"], Some("r1"));
        let _ = r.activate("t");
        assert_eq!(r.visible_agent("t"), Some("r1"));
        assert!(r.select_agent("t", "r2").unwrap());
        assert_eq!(
            r.visible_agent("t"),
            Some("r2"),
            "only the selected one shows"
        );
        assert!(
            !r.select_agent("t", "gone").unwrap(),
            "an unknown agent changes nothing"
        );
        assert!(!r.select_agent("nope", "r1").unwrap());
        assert_eq!(r.visible_agent("t"), Some("r2"));
        assert_eq!(
            r.agent_keys("t"),
            ["t::agent:r1", "t::agent:r2", "t::agent:r3"]
        );
        // Another tab on screen hides every agent of this one; selection survives.
        r.force_agents("u", &["x"], Some("x"));
        let _ = r.activate("u");
        assert_eq!(r.visible_agent("t"), None);
        assert!(r.select_agent("t", "r3").unwrap());
        assert_eq!(
            r.visible_agent("t"),
            None,
            "selecting off screen shows nothing"
        );
        let _ = r.activate("t");
        assert_eq!(r.visible_agent("t"), Some("r3"));
    }

    #[test]
    fn locate_surface_finds_agent_key() {
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        r.force_agents("t", &["r1"], Some("r1"));
        let at = |key: &str| r.locate_key(key);
        assert_eq!(
            at(&agent_key("t", "r1")),
            Some(("t".to_string(), PaneIdx::Primary, Some("r1".to_string())))
        );
        assert_eq!(
            at("t::2#a"),
            Some(("t".to_string(), PaneIdx::Block(0), None))
        );
        assert_eq!(at("t::2"), None, "a Rex column's own key is no surface's");
        assert_eq!(at("t"), Some(("t".to_string(), PaneIdx::Primary, None)));
        assert_eq!(at(&agent_key("t", "zz")), None);
        assert_eq!(agent_key("t", "r1"), "t::agent:r1");
    }

    #[test]
    fn only_an_agents_key_is_an_agents() {
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        r.force_agents("t", &["r1"], Some("r1"));
        assert!(r.is_agent_key(&agent_key("t", "r1")));
        assert!(!r.is_agent_key("t::2#a"), "a scratch block");
        assert!(!r.is_agent_key("t"), "the main pane's own slot");
        assert!(!r.is_agent_key(&agent_key("t", "zz")), "no such agent");
    }

    #[test]
    fn auto_open_after_restart_asks_once() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), true).unwrap();
        let req = asked.lock().unwrap()[0].clone();
        assert!(req.agents, "an eager add is an agent-pane open");
        // Every record came back asleep: the hub found nothing live.
        assert!(matches!(
            nothing_live(&mut r, &req),
            RexLanded::Opened(Ok(()))
        ));
        // build_window's activate and a hot reload's spawn don't ask again.
        let _ = r.activate("t");
        let _ = r.ensure_spawned_by_id("t");
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(!r.is_spawned("t"), "no surface");
        assert!(!r.is_connecting("t"));
        assert!(r.agent_keys("t").is_empty());
    }

    #[test]
    fn an_asleep_pane_still_opens_its_column() {
        let (mut r, asked) = rex_registry();
        let mut s = rex_spec("t", "local");
        s.split = Some(warden_config::Split {
            side: warden_config::SplitSide::Right,
            size: 0.6,
            panes: vec![warden_config::StackPane {
                size: 1.0,
                startup: None,
            }],
        });
        r.add(&s, false).unwrap();
        let _ = r.activate_user("t");
        let req = asked.lock().unwrap()[0].clone();
        assert!(req.agents);
        nothing_live(&mut r, &req);
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "the column opens beside the blank pane");
        assert_eq!(asked[1].pane_key, secondary_id("t"));
    }

    #[test]
    fn a_user_open_of_an_asleep_pane_asks_again() {
        // A user open asks the hub once more, with the tab's `resume` as configured now; the hub
        // wakes nothing (`rex::agent_open`).
        let (mut r, asked) = rex_registry();
        let mut s = rex_spec("t", "local");
        s.resume = Some("old-wrapper".into());
        r.add(&s, true).unwrap();
        let req = asked.lock().unwrap()[0].clone();
        nothing_live(&mut r, &req);
        r.set_meta(
            "t",
            &warden_config::TabMeta {
                colour: None,
                title: "t".into(),
                group: None,
                probe: None,
                kill: None,
                suspend: None,
                resume: Some("agent-wrapper".into()),
                split: None,
            },
            false,
            Vec::new(),
        );
        assert!(
            !r.activate_user("t").unwrap(),
            "nothing on screen until the answer"
        );
        assert!(r.is_connecting("t"));
        let _ = r.activate_user("t");
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "one open in flight");
        assert_eq!(asked[1].resume.as_deref(), Some("agent-wrapper"));
    }

    #[test]
    fn a_user_open_during_an_auto_open_takes_its_asleep_answer() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), true).unwrap();
        let first = asked.lock().unwrap()[0].clone();
        // The user clicks while the automatic open is still in flight.
        let _ = r.activate_user("t");
        assert_eq!(
            asked.lock().unwrap().len(),
            1,
            "one open in flight per pane"
        );
        nothing_live(&mut r, &first);
        assert_eq!(asked.lock().unwrap().len(), 1, "the pane stays blank");
        assert!(!r.is_connecting("t"));
    }

    #[test]
    fn an_auto_open_landing_asleep_with_no_click_stays_asleep() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), true).unwrap();
        let first = asked.lock().unwrap()[0].clone();
        let _ = r.activate("t");
        nothing_live(&mut r, &first);
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert!(!r.is_connecting("t"));
    }

    #[test]
    fn an_exited_agent_leans_to_a_running_one_not_yet_shown() {
        // Only the selected agent has a surface; the others are running in Rex with their
        // terminal in hand. The shown one exiting must not take the pane cold.
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_ready_agents("t", &["r1", "r2", "r3"], Some("r2"));
        assert_eq!(r.close_agent("t", "r2"), Some(AgentClosed::PaneLive));
        assert_eq!(r.agent_keys("t"), ["t::agent:r1", "t::agent:r3"]);
        assert_eq!(r.selected_agent("t"), Some("r1"), "leans up the list");
        // With nothing else running, the pane goes cold.
        r.force_agents("t", &["r1", "r2"], Some("r1"));
        assert_eq!(r.close_agent("t", "r1"), Some(AgentClosed::PaneCold(None)));
        assert!(r.agent_keys("t").is_empty());
        assert_eq!(r.close_agent("t", "gone"), None);
    }

    fn target(block: &str) -> PaneTarget {
        PaneTarget {
            endpoint: rex_client::Endpoint::Unix("/x.sock".into()),
            session_id: "session:s".into(),
            block_id: block.into(),
        }
    }

    #[test]
    fn sync_follows_an_ops_answer_off_screen() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_ready_agents("t", &["r1", "r2"], Some("r1"));
        let found = AgentsOpened {
            agents: vec![
                ("r2".into(), target("block:r2")),
                ("r3".into(), target("block:r3")),
            ],
            selected: Some("r3".into()),
        };
        r.sync_agents("t", found, true).unwrap();
        assert_eq!(r.agent_keys("t"), ["t::agent:r2", "t::agent:r3"]);
        assert_eq!(r.selected_agent("t"), Some("r3"));
    }

    /// A popped-out tab's agents are the pop-out's: an op's answer landing in every window
    /// holding the tab passes over the origin's placeholder, and no op is asked of it.
    #[test]
    fn sync_and_agent_request_leave_a_placeholder_alone() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.stand_placeholder("t");
        r.active = Some("t".into());
        let found = AgentsOpened {
            agents: vec![("a".into(), target("block:a"))],
            selected: Some("a".into()),
        };
        r.sync_agents("t", found, true).unwrap();
        assert!(r.agent_keys("t").is_empty(), "nothing to spawn here");
        assert_eq!(r.agent_request("t"), None);
        assert_eq!(r.active_agent_tab(), None);
    }

    #[test]
    fn sync_leaves_an_unopened_pane_to_its_open() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&rex_spec("t", "local"), false).unwrap();
        let found = AgentsOpened {
            agents: vec![("r1".into(), target("block:r1"))],
            selected: Some("r1".into()),
        };
        r.sync_agents("t", found, true).unwrap();
        assert!(r.agent_keys("t").is_empty());
    }

    #[test]
    fn sync_with_nothing_live_leaves_the_pane_asleep() {
        let (mut r, asked) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_ready_agents("t", &["r1"], Some("r1"));
        r.sync_agents("t", AgentsOpened::default(), true).unwrap();
        assert!(r.agent_keys("t").is_empty());
        let _ = r.activate("t");
        assert!(
            asked.lock().unwrap().is_empty(),
            "warden's own open doesn't ask again"
        );
        let _ = r.activate_user("t");
        assert_eq!(
            asked.lock().unwrap().len(),
            1,
            "the user's click asks again"
        );
    }

    /// An agent pane open and blank on screen takes an agent made elsewhere from an answer no
    /// window here asked for (a window change in Rex), and spawns it.
    #[test]
    fn a_blank_pane_on_screen_follows_an_unasked_answer() {
        let (mut r, _) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_ready_agents("t", &["r1"], Some("r1"));
        r.sync_agents("t", AgentsOpened::default(), true).unwrap();
        r.active = Some("t".into());
        let found = AgentsOpened {
            agents: vec![("r2".into(), target("block:r2"))],
            selected: Some("r2".into()),
        };
        // Headless, the spawn it tries has no window to host it.
        assert!(matches!(
            r.sync_agents("t", found, false),
            Err(SurfaceError::SurfaceCreateFailed)
        ));
        assert_eq!(r.agent_keys("t"), ["t::agent:r2"]);
    }

    #[test]
    fn agent_request_names_the_main_pane() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let mut s = rex_spec("t", "local");
        s.resume = Some("wrapper".into());
        r.add(&s, false).unwrap();
        r.add(&spec("p", "/tmp"), false).unwrap();
        r.add(&unclaimed_spec("session:x"), false).unwrap();
        let req = r.agent_request("t").expect("an agent pane");
        assert_eq!(
            (
                req.pane_key.as_str(),
                req.server.as_str(),
                req.label.as_str()
            ),
            ("t", "local", "t · main")
        );
        assert_eq!(req.startup.as_deref(), Some("amux"));
        assert_eq!(req.resume.as_deref(), Some("wrapper"));
        assert!(req.agents);
        assert_eq!(r.agent_request("p"), None);
        assert_eq!(r.agent_request("rex:session:x"), None);
    }

    #[test]
    fn the_agent_list_and_its_keys_follow_the_main_pane() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("p", "/tmp"), false).unwrap();
        r.add(&unclaimed_spec("session:x"), false).unwrap();
        r.add(&rex_spec("t", "local"), false).unwrap();
        let agents: Vec<_> = r.tab_dtos().into_iter().map(|d| (d.id, d.agents)).collect();
        assert_eq!(
            agents,
            vec![
                ("p".to_string(), false),
                ("rex:session:x".to_string(), false),
                ("t".to_string(), true)
            ]
        );
        r.active = Some("p".into());
        assert_eq!(r.active_agent_tab(), None);
        r.active = Some("t".into());
        assert_eq!(r.active_agent_tab(), Some("t"));
    }

    #[test]
    fn an_unloaded_agent_pane_drops_its_agents() {
        let (mut r, _) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_agents("t", &["r1", "r2"], Some("r2"));
        r.unload("t");
        assert!(
            r.agent_keys("t").is_empty(),
            "the next open reconciles afresh"
        );
    }

    #[test]
    fn plain_tab_unchanged() {
        let (mut r, asked) = rex_registry();
        r.add(&spec("p", "/tmp"), false).unwrap();
        r.split("p");
        r.add(&unclaimed_spec("session:x"), false).unwrap();
        assert!(r.agent_keys("p").is_empty());
        assert!(!r.select_agent("p", "r1").unwrap());
        assert_eq!(r.visible_agent("p"), None);
        assert_eq!(
            r.locate_key("p"),
            Some(("p".to_string(), PaneIdx::Primary, None))
        );
        assert_eq!(
            r.locate_key("p::2"),
            Some(("p".to_string(), PaneIdx::Block(0), None))
        );
        // An unclaimed session's row shows the one session it lists, not agent tabs.
        let _ = r.activate_user("rex:session:x");
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(!asked[0].agents);
        // A Rex tab's split pane keeps its one-session key.
        drop(asked);
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.split("t");
        r.force_agents("t", &["r1"], Some("r1"));
        assert_eq!(
            r.rex_pane_key("t", PaneIdx::Block(0)).as_deref(),
            Some("t::2")
        );
        assert_eq!(r.agent_keys("t"), ["t::agent:r1"]);
    }

    fn abc() -> Registry {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        for id in ["a", "b", "c"] {
            r.add(&spec(id, "/tmp"), false).unwrap();
        }
        r
    }

    fn rows(r: &Registry) -> Vec<(String, bool)> {
        r.tab_dtos()
            .into_iter()
            .map(|d| (d.id, d.detached))
            .collect()
    }

    #[test]
    fn take_tab_leaves_a_detached_placeholder_at_its_index() {
        let mut r = abc();
        let moved = r.take_tab("b").expect("b moves");
        assert_eq!(moved.id(), "b");
        assert_eq!(moved.spec().id, "b");
        assert!(!moved.is_up(), "a cold tab is not up");
        assert_eq!(
            rows(&r),
            [("a".into(), false), ("b".into(), true), ("c".into(), false)]
        );
    }

    #[test]
    fn take_tab_refuses_a_placeholder_and_unknown_ids() {
        let mut r = abc();
        let _moved = r.take_tab("b").unwrap();
        assert!(
            r.take_tab("b").is_none(),
            "a placeholder holds nothing to move"
        );
        assert!(r.take_tab("zz").is_none());
    }

    #[test]
    fn adopt_tab_replaces_the_placeholder() {
        let mut r = abc();
        let moved = r.take_tab("b").unwrap();
        assert!(r.adopt_tab(moved).is_ok());
        assert_eq!(
            rows(&r),
            [
                ("a".into(), false),
                ("b".into(), false),
                ("c".into(), false)
            ]
        );
    }

    #[test]
    fn adopt_tab_into_an_empty_registry_makes_it_active() {
        let mut origin = abc();
        let moved = origin.take_tab("b").unwrap();
        let mut out = Registry::new(std::ptr::null_mut(), crate::manager::INITIAL_RECT);
        assert!(out.adopt_tab(moved).is_ok());
        assert_eq!(out.active_tab(), Some("b"));
        assert_eq!(rows(&out), [("b".into(), false)]);
        assert!(!out.sole_tab_up(), "its one tab is cold");
    }

    /// An agent pane whose agents all sleep is up: open on its list, so a pop-out holding it stays
    /// to wake one from there, and such a tab may pop out.
    #[test]
    fn an_agent_pane_asleep_is_up() {
        let (mut r, _) = rex_registry();
        r.add(&rex_spec("t", "local"), false).unwrap();
        r.force_ready_agents("t", &["r1"], Some("r1"));
        r.sync_agents("t", AgentsOpened::default(), true).unwrap();
        let moved = r.take_tab("t").unwrap();
        assert!(moved.is_up());
        let mut out = Registry::new(std::ptr::null_mut(), rect());
        assert!(out.adopt_tab(moved).is_ok());
        assert!(out.sole_tab_up());
    }

    /// A Rex open answers the window that asked, by label and that registry's token, so a tab
    /// moved while one is in flight must ask again where it lands — or it sits "connecting"
    /// there for good, refusing pop-out and column changes.
    #[test]
    fn adopt_tab_forgets_the_rex_answers_it_was_waiting_on() {
        let (mut r, asked) = rex_registry();
        r.add(&split_rex_spec("t", 1), false).unwrap();
        let _ = r.activate_user("t");
        assert!(r.is_connecting("t"));
        let moved = r.take_tab("t").unwrap();
        let (mut out, asked_out) = rex_registry();
        assert!(out.adopt_tab(moved).is_ok());
        assert!(!out.is_connecting("t"), "the main pane's open is forgotten");
        assert_eq!(out.column_change_blocked("t"), Some(COLUMN_OPENING));
        let before = asked.lock().unwrap().len();
        let _ = out.activate_user("t");
        assert!(out.is_connecting("t"), "the next activate asks again");
        assert!(!asked_out.lock().unwrap().is_empty(), "of its own window");
        assert_eq!(asked.lock().unwrap().len(), before, "never of the old one");
    }

    /// Only an open or change actually pending holds a column back; one whose open failed has
    /// nothing in flight.
    #[test]
    fn column_in_flight_is_only_a_pending_open_or_change() {
        let (mut r, asked) = rex_registry();
        r.add(&split_rex_spec("t", 3), false).unwrap();
        r.ensure_spawned(0, PaneIdx::Block(0), false).unwrap();
        assert_eq!(r.column_in_flight("t"), Some(COLUMN_OPENING));
        let req = column_open(&asked);
        let _ = r.rex_opened(&req.pane_key, req.token, Err("refused".into()));
        assert_eq!(r.column_change_blocked("t"), Some(COLUMN_OPENING));
        assert_eq!(
            r.column_in_flight("t"),
            None,
            "a failed open is not pending"
        );

        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        assert_eq!(r.column_in_flight("t"), None);
        r.begin_column_change("t").expect("a change");
        assert_eq!(r.column_in_flight("t"), Some(COLUMN_CHANGING));
    }

    /// A column change Rex hadn't answered is forgotten by the move too.
    #[test]
    fn adopt_tab_forgets_a_column_change_in_flight() {
        let mut r = landed_column(vec![scratch("w1", &["a"])]);
        r.begin_column_change("t").expect("a change");
        let moved = r.take_tab("t").unwrap();
        let mut out = Registry::new(std::ptr::null_mut(), rect());
        assert!(out.adopt_tab(moved).is_ok());
        assert_eq!(out.column_change_blocked("t"), None);
    }

    #[test]
    fn clear_placeholder_brings_the_row_back_cold() {
        let mut r = abc();
        let _ = r.take_tab("b").unwrap();
        r.clear_placeholder("b");
        assert_eq!(
            rows(&r),
            [
                ("a".into(), false),
                ("b".into(), false),
                ("c".into(), false)
            ]
        );
        assert!(r.holds_tab("b"));
        r.clear_placeholder("a");
        r.clear_placeholder("nope");
        assert_eq!(rows(&r).len(), 3, "no-op for a held or unknown tab");
    }

    #[test]
    fn adopt_tab_without_a_placeholder_refuses() {
        let mut r = abc();
        let moved = r.take_tab("b").unwrap();
        // Reconcile removed b while it was out.
        r.remove("b");
        let back = r.adopt_tab(moved).expect_err("no slot for b");
        assert_eq!(back.id(), "b");
        assert_eq!(rows(&r), [("a".into(), false), ("c".into(), false)]);
    }

    #[test]
    fn adopt_tab_refuses_a_tab_already_here() {
        let mut r = abc();
        let mut other = abc();
        let moved = other.take_tab("b").unwrap();
        let back = r
            .adopt_tab(moved)
            .expect_err("b is already here, not a placeholder");
        assert_eq!(back.id(), "b");
        assert_eq!(r.tabs.len(), 3);
    }

    #[test]
    fn adopt_carries_agents_and_column() {
        let mut origin = landed_column(vec![scratch("w1", &["a"]), scratch("w2", &["b", "c"])]);
        origin.force_agents("t", &["r1", "r2"], Some("r2"));
        let column = |r: &Registry| serde_json::to_value(&r.tab_dtos()[0].column).unwrap();
        let keys = |r: &Registry| -> Vec<(String, PaneIdx)> {
            r.tabs[0]
                .keyed()
                .map(|(k, w, _)| (k.owned("t"), w))
                .collect()
        };
        let (col, ks) = (column(&origin), keys(&origin));
        assert!(col.is_object(), "the tab has a column");

        let moved = origin.take_tab("t").unwrap();
        let d = &origin.tab_dtos()[0];
        assert!(d.detached && d.column.is_none());
        assert_eq!(
            origin.selected_agent("t"),
            None,
            "the placeholder holds no agents"
        );

        let mut out = Registry::new(std::ptr::null_mut(), rect());
        assert!(out.adopt_tab(moved).is_ok());
        assert_eq!(out.selected_agent("t"), Some("r2"));
        assert_eq!(column(&out), col);
        assert_eq!(keys(&out), ks);

        let back = out.take_tab("t").unwrap();
        assert!(origin.adopt_tab(back).is_ok());
        assert_eq!(origin.selected_agent("t"), Some("r2"));
        assert_eq!(column(&origin), col);
        assert_eq!(keys(&origin), ks);
    }

    #[test]
    fn adopt_tab_frames_at_the_new_windows_holes() {
        let at = |w: f64| PixelRect {
            x: 0.0,
            y: 0.0,
            width: w,
            height: 50.0,
        };
        let mut origin = landed_column(vec![scratch("w1", &["a"]), scratch("w2", &["b", "c"])]);
        let _ = origin.activate("t");
        origin.set_pane_frame(PaneIdx::Primary, at(900.0));
        origin.set_pane_frame(PaneIdx::Block(0), at(300.0));
        // A scratch tab not on screen keeps the hole it last had too.
        origin.tabs[0].column.as_mut().unwrap().tabs[1].blocks[1].rect = Some(at(250.0));
        let moved = origin.take_tab("t").unwrap();

        let mut out = Registry::new(std::ptr::null_mut(), at(500.0));
        out.last_rect_blocks = vec![at(120.0)];
        assert!(out.adopt_tab(moved).is_ok());
        let t = &out.tabs[0];
        assert_eq!(t.primary.rect, None);
        let column = t.column.as_ref().unwrap();
        assert!(column.slots().all(|b| b.rect.is_none()));
        assert_eq!(out.tab_rect(t, PaneIdx::Primary), at(500.0));
        assert_eq!(out.tab_rect(t, PaneIdx::Block(0)), at(120.0));
    }

    #[test]
    fn slots_mut_walks_every_slot_keyed_names() {
        let mut r = landed_column(vec![scratch("w1", &["a"]), scratch("w2", &["b", "c"])]);
        r.force_agents("t", &["r1", "r2"], Some("r1"));
        let named: Vec<PaneIdx> = r.tabs[0].keyed().map(|(_, w, _)| w).collect();
        let walked: Vec<PaneIdx> = r.tabs[0].slots_mut().map(|(w, _)| w).collect();
        assert_eq!(walked, named);
    }

    /// The All Agents tab's slot keys, in slot order.
    fn all_agent_slots(r: &Registry) -> Vec<String> {
        r.agent_keys(ALL_AGENTS_ID)
    }

    #[test]
    fn all_agents_entry_is_pinned_first_and_not_persisted() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp"), false).unwrap();
        r.add(&rex_spec("b", "local"), false).unwrap();
        r.add_all_agents();
        r.add_all_agents();
        let dtos = r.tab_dtos();
        let ids: Vec<&str> = dtos.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, [ALL_AGENTS_ID, "a", "b"]);
        assert!(dtos[0].all_agents);
        assert!(!dtos[1].all_agents && !dtos[2].all_agents);
        assert_eq!(dtos[0].title, "All Agents");
        assert_eq!(dtos[0].warn, None);
        assert!(!dtos[0].has_probe && !dtos[0].has_kill && !dtos[0].has_suspend);
        r.reorder(&["b".to_string(), "a".to_string()]);
        let ids: Vec<String> = r.tab_dtos().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, [ALL_AGENTS_ID, "b", "a"], "a reorder keeps it pinned");
        r.select_all_agent("b::agent:r1", target("block:r1"))
            .unwrap();
        assert!(!r.loaded_ids().contains(&ALL_AGENTS_ID.to_string()));
        assert!(r.probe_targets().is_empty());
        assert_eq!(r.rex_tabs(), [("b".to_string(), "local".to_string())]);
        assert_eq!(r.agent_requests().len(), 1);
        r.remove_all_agents();
        r.remove_all_agents();
        let ids: Vec<String> = r.tab_dtos().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, ["b", "a"]);
    }

    #[test]
    fn selecting_spawns_one_surface_per_key_and_reuses_it() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        r.select_all_agent("q::agent:k2", target("block:k2"))
            .unwrap();
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        assert_eq!(all_agent_slots(&r), ["p::agent:k1", "q::agent:k2"]);
        let dto = r.tab_dtos().remove(0);
        assert_eq!(dto.agents_selected.as_deref(), Some("p::agent:k1"));
        assert_eq!(r.selected_agent(ALL_AGENTS_ID), Some("p::agent:k1"));
        // Its surface's key is its own; the Rex pane it sizes is the agent's.
        assert_eq!(
            agent_pane_key(ALL_AGENTS_ID, "p::agent:k1"),
            "p::agent:k1".to_string()
        );
        assert_eq!(agent_pane_key("p", "k1"), agent_key("p", "k1"));
        // Off screen nothing spawns; the choice waits for `activate`.
        assert!(!r.is_spawned(ALL_AGENTS_ID));
    }

    #[test]
    fn selecting_without_the_entry_is_an_error() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        assert!(r
            .select_all_agent("p::agent:k1", target("block:k1"))
            .is_err());
        assert_eq!(r.retain_all_agents(&[]), None);
    }

    #[test]
    fn retain_drops_gone_agents_and_leans_to_a_neighbour() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        for k in ["k1", "k2", "k3", "k2"] {
            r.select_all_agent(k, target(k)).unwrap();
        }
        let awake = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert_eq!(
            r.retain_all_agents(&awake(&["k1", "k3"])),
            Some("k3".into())
        );
        assert_eq!(all_agent_slots(&r), ["k1", "k3"]);
        assert_eq!(r.selected_agent(ALL_AGENTS_ID), None);
        // A hidden one going changes nothing on screen.
        r.select_all_agent("k3", target("k3")).unwrap();
        assert_eq!(r.retain_all_agents(&awake(&["k3"])), None);
        assert_eq!(all_agent_slots(&r), ["k3"]);
        assert_eq!(r.selected_agent(ALL_AGENTS_ID), Some("k3"));
    }

    #[test]
    fn retain_leans_in_list_order_to_an_agent_never_shown_here() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        let awake = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert_eq!(r.retain_all_agents(&awake(&["k1", "k2", "k3"])), None);
        r.select_all_agent("k3", target("k3")).unwrap();
        assert_eq!(
            r.retain_all_agents(&awake(&["k1", "k2"])),
            Some("k2".into())
        );
        assert!(all_agent_slots(&r).is_empty());
    }

    #[test]
    fn retain_without_the_entry_remembers_no_order() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let awake = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        assert_eq!(r.retain_all_agents(&awake(&["k1", "k2", "k3"])), None);
        r.add_all_agents();
        r.select_all_agent("k3", target("k3")).unwrap();
        // No list was seen with the entry present, so the slots' order stands in, and with no
        // neighbour there the list's first is the one to select.
        assert_eq!(
            r.retain_all_agents(&awake(&["k1", "k2"])),
            Some("k1".into())
        );
    }

    #[test]
    fn an_all_agents_relay_exit_keeps_its_slot_for_retain() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        r.select_all_agent("k1", target("k1")).unwrap();
        assert_eq!(
            r.close_agent(ALL_AGENTS_ID, "k1"),
            Some(AgentClosed::PaneLive)
        );
        assert_eq!(all_agent_slots(&r), ["k1"]);
        assert_eq!(r.selected_agent(ALL_AGENTS_ID), Some("k1"));
        assert_eq!(r.close_agent(ALL_AGENTS_ID, "gone"), None);
        assert_eq!(r.tab_dtos()[0].id, ALL_AGENTS_ID, "the tab stays");
    }

    #[test]
    fn retain_with_nothing_awake_blanks_the_pane() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp"), false).unwrap();
        r.add_all_agents();
        r.activate(ALL_AGENTS_ID).unwrap();
        r.select_all_agent("k1", target("k1")).unwrap_err();
        assert_eq!(r.retain_all_agents(&[]), None);
        assert!(all_agent_slots(&r).is_empty());
        assert_eq!(r.selected_agent(ALL_AGENTS_ID), None);
        assert_eq!(r.active_tab(), Some(ALL_AGENTS_ID), "the tab stays, blank");
        assert_eq!(r.tab_dtos()[0].agents_selected, None);
    }

    #[test]
    fn the_combined_tab_refuses_split_pop_out_and_end() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        r.activate(ALL_AGENTS_ID).unwrap();
        assert!(
            !r.is_spawned(ALL_AGENTS_ID),
            "a blank entry spawns no shell"
        );
        assert!(!r.split(ALL_AGENTS_ID));
        assert!(!r.is_split(ALL_AGENTS_ID));
        assert!(r.take_tab(ALL_AGENTS_ID).is_none());
        assert_eq!(r.end_target(ALL_AGENTS_ID, EndSession::Destroy), None);
        assert_eq!(r.end_target(ALL_AGENTS_ID, EndSession::Suspend), None);
        assert_eq!(r.agent_request(ALL_AGENTS_ID), None);
        assert_eq!(r.active_agent_tab(), None);
        assert!(!hosts_agents(
            r.spec_of(ALL_AGENTS_ID).unwrap(),
            PaneIdx::Primary
        ));
        assert!(!r.start_session(ALL_AGENTS_ID));
        assert!(!r.tab_has_probe(ALL_AGENTS_ID));
        assert_eq!(r.rex_pane_key(ALL_AGENTS_ID, PaneIdx::Primary), None);
    }

    #[test]
    fn only_the_shown_surface_resizes() {
        let shown = ["p::agent:k1".to_string()];
        // The All Agents tab off screen: none of its slots sends a size.
        assert!(!sends_size(ALL_AGENTS_ID, "p::agent:k1", false, &[]));
        assert!(!sends_size(ALL_AGENTS_ID, "p::agent:k2", false, &shown));
        // On screen, only the slot it shows.
        assert!(sends_size(ALL_AGENTS_ID, "p::agent:k1", true, &shown));
        assert!(!sends_size(ALL_AGENTS_ID, "p::agent:k2", true, &shown));
        // A project's hidden surface keeps sizing its own block, except one the screen shows
        // through another surface.
        assert!(sends_size("p", "p::agent:k2", false, &shown));
        assert!(!sends_size("p", "p::agent:k1", false, &shown));
        assert!(sends_size("p", "p::agent:k1", true, &shown));
        assert!(sends_size("p", "p::agent:k2", true, &shown));
    }

    #[test]
    fn all_agents_column_keys_surfaces_apart_and_rex_on_the_project() {
        let c = Column::for_project(&split_rex_spec("p", 1));
        assert_eq!(c.pane_key, secondary_id("p"));
        assert_eq!(c.spec.id, all_agents_column_id("p"));
        let b = c.rex_block("b1", TabSlot::Cold);
        assert_eq!(b.spec.id, block_key(&all_agents_column_id("p"), "b1"));
        assert_eq!(
            c.rex_key(&b).as_deref(),
            Some(block_key(&secondary_id("p"), "b1").as_str())
        );
    }

    #[test]
    fn a_project_column_rex_key_is_its_spec_key() {
        let c = Column::new(secondary_spec(&rex_spec("p", "local"), "p"));
        let b = c.rex_block("b1", TabSlot::Cold);
        assert_eq!(c.rex_key(&b), Some(b.spec.id.clone()));
        let plain = Column::new(secondary_spec(&spec("q", "/tmp"), "q"));
        assert_eq!(plain.rex_key(plain.block(0).unwrap()), None);
    }

    /// A registry holding the All Agents tab with project `p`'s column, and `p` itself with its
    /// own, both on `p`'s column session holding block `b1`.
    fn all_agents_with_p_column() -> Registry {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        let p = split_rex_spec("p", 1);
        r.add(&p, false).unwrap();
        r.add_all_agents();
        for (id, mut column) in [
            ("p", Column::new(secondary_spec(&p, "p"))),
            (ALL_AGENTS_ID, Column::for_project(&p)),
        ] {
            column.sync(opened(vec![scratch("w1", &["b1"])]));
            r.tabs.iter_mut().find(|t| t.id == id).unwrap().column = Some(column);
        }
        r
    }

    #[test]
    fn a_column_block_is_found_by_its_rex_key_in_every_tab() {
        let mut r = all_agents_with_p_column();
        let key = block_key(&secondary_id("p"), "b1");
        let mut holding = r.tabs_holding_block(&key);
        holding.sort();
        assert_eq!(holding, ["p", ALL_AGENTS_ID]);
        assert!(r
            .tabs_holding_block(&block_key(&all_agents_column_id("p"), "b1"))
            .is_empty());
        // Both slots are cold here (no AppKit), so nothing is released.
        assert!(!r.release_block(&key));
        let surface = block_key(&all_agents_column_id("p"), "b1");
        assert_eq!(
            r.locate_key(&surface).map(|(t, _, _)| t).as_deref(),
            Some(ALL_AGENTS_ID)
        );
        assert_eq!(r.locate_key(&key).map(|(t, _, _)| t).as_deref(), Some("p"));
        assert_eq!(
            r.rex_column(ALL_AGENTS_ID),
            Some((
                secondary_id("p"),
                PathBuf::from("/tmp"),
                "local".to_string()
            )),
            "All Agents acts on p's column session, on p's server"
        );
        assert_eq!(
            all_agents_dto(&r).column.unwrap().pane_key,
            secondary_id("p"),
            "the snapshot names whose column it shows"
        );
        let mut on = r.columns_on("local", "session:col");
        on.sort();
        assert_eq!(on, ["p", ALL_AGENTS_ID]);
    }

    /// The All Agents row of `r`'s snapshot.
    fn all_agents_dto(r: &Registry) -> TabDto {
        r.tab_dtos()
            .into_iter()
            .find(|d| d.id == ALL_AGENTS_ID)
            .unwrap()
    }

    #[test]
    fn all_agents_column_follows_the_shown_project() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        let mut p = split_rex_spec("p", 2);
        p.split.as_mut().unwrap().side = warden_config::SplitSide::Left;
        let q = rex_spec("q", "local");
        r.set_all_agents_column(Some(&p), "P");
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        let dto = all_agents_dto(&r);
        assert!(dto.split);
        assert!(dto.column.is_some());
        let layout = dto.split_layout.unwrap();
        assert_eq!((layout.side, layout.size), ("left", 0.4));
        assert_eq!(
            r.split_side(ALL_AGENTS_ID),
            Some(warden_config::SplitSide::Left)
        );
        // The same project keeps its column, session and blocks.
        r.tabs[0]
            .column
            .as_mut()
            .unwrap()
            .sync(opened(vec![scratch("w1", &["b1"])]));
        r.set_all_agents_column(Some(&p), "P");
        assert_eq!(r.tabs[0].column.as_ref().unwrap().slots().count(), 1);

        r.set_all_agents_column(Some(&q), "Q");
        r.select_all_agent("q::agent:k2", target("block:k2"))
            .unwrap();
        let dto = all_agents_dto(&r);
        assert!(!dto.split);
        assert!(dto.column.is_none());
        assert!(dto.split_layout.is_none());

        r.set_all_agents_column(Some(&p), "P");
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        let column = all_agents_dto(&r).column;
        assert!(column.is_some());
        assert_eq!(
            r.tabs[0].column.as_ref().unwrap().pane_key,
            secondary_id("p")
        );
        r.set_all_agents_column(None, "");
        assert!(all_agents_dto(&r).column.is_none());
        assert!(all_agents_dto(&r).split_layout.is_none());
    }

    #[test]
    fn a_project_switch_replaces_the_column() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        r.set_all_agents_column(Some(&split_rex_spec("p", 1)), "P");
        r.set_all_agents_column(Some(&split_rex_spec("q", 1)), "Q");
        let c = r.tabs[0].column.as_ref().unwrap();
        assert_eq!(c.pane_key, secondary_id("q"));
        assert_eq!(c.spec.id, all_agents_column_id("q"));
    }

    #[test]
    fn a_project_dir_change_rebuilds_all_agents_column() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        let p = split_rex_spec("p", 1);
        r.set_all_agents_column(Some(&p), "P");
        r.tabs[0]
            .column
            .as_mut()
            .unwrap()
            .sync(opened(vec![scratch("w1", &["b1"])]));
        // A retitle alone keeps the column and its blocks.
        r.set_all_agents_column(Some(&p), "Project P");
        let c = r.tabs[0].column.as_ref().unwrap();
        assert_eq!(c.spec.title, "Project P");
        assert_eq!(c.slots().count(), 1);
        // A moved dir is a different column: rebuilt from the new spec.
        let mut moved = p.clone();
        moved.dir = "/elsewhere".into();
        r.set_all_agents_column(Some(&moved), "Project P");
        let c = r.tabs[0].column.as_ref().unwrap();
        assert_eq!(c.spec.dir, std::path::PathBuf::from("/elsewhere"));
        assert_eq!(c.slots().count(), 0);
        assert_eq!(c.spec.title, "Project P");
    }

    #[test]
    fn all_agents_column_opens_p_session_under_p_title() {
        let (mut r, asked) = rex_registry();
        r.add_all_agents();
        r.set_all_agents_column(Some(&split_rex_spec("p", 2)), "Project P");
        r.ensure_column(0).unwrap();
        let req = column_open(&asked);
        assert_eq!(req.pane_key, secondary_id("p"));
        assert_eq!(req.label, session_label("Project P", PaneIdx::Block(0)));
        assert_eq!(req.stack.len(), 2);
    }

    #[test]
    fn all_agents_column_goes_with_a_blanked_pane() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        r.set_all_agents_column(Some(&split_rex_spec("p", 1)), "P");
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        let awake = ["p::agent:k1".to_string()];
        assert_eq!(r.retain_all_agents(&awake), None);
        assert!(all_agents_dto(&r).column.is_some(), "still shown, it stays");
        assert_eq!(r.retain_all_agents(&[]), None);
        let dto = all_agents_dto(&r);
        assert!(dto.column.is_none());
        assert!(dto.split_layout.is_none());
        // An unload blanks it too.
        r.set_all_agents_column(Some(&split_rex_spec("p", 1)), "P");
        r.select_all_agent("p::agent:k1", target("block:k1"))
            .unwrap();
        r.unload(ALL_AGENTS_ID);
        assert!(all_agents_dto(&r).column.is_none());
    }

    #[test]
    fn split_of_all_agents_answers_whether_it_has_a_column() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add_all_agents();
        assert!(!r.split(ALL_AGENTS_ID));
        assert!(r.tabs[0].column.is_none(), "split never makes one");
        r.set_all_agents_column(Some(&split_rex_spec("p", 1)), "P");
        assert!(r.split(ALL_AGENTS_ID));
    }

    #[test]
    fn rex_projects_are_the_held_agent_tabs_with_their_row_colour() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("plain", "/tmp"), false).unwrap();
        r.add(&rex_spec("b", "local"), false).unwrap();
        r.add(&rex_spec("out", "local"), false).unwrap();
        r.add(&rex_spec("a", "local"), false).unwrap();
        r.stand_placeholder("out");
        r.add_all_agents();
        let projects = r.rex_projects();
        let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["b", "a"], "sidebar order, held tabs only");
        let dto = r.tab_dtos().into_iter().find(|d| d.id == "b").unwrap();
        assert_eq!(projects[0].title, dto.title);
        assert_eq!(projects[0].colour, dto.colour.bar_bg);
    }

    #[test]
    fn split_agent_key_inverts_agent_key() {
        let key = agent_key("/work/my::proj", "a1");
        assert_eq!(split_agent_key(&key), Some(("/work/my::proj", "a1")));
        assert_eq!(split_agent_key("/work/proj"), None);
    }

    #[test]
    fn tab_order_leaves_out_the_pinned_entry() {
        let mut r = Registry::new(std::ptr::null_mut(), rect());
        r.add(&spec("a", "/tmp"), false).unwrap();
        r.add(&spec("b", "/tmp"), false).unwrap();
        r.add_all_agents();
        assert_eq!(r.tab_order(), ["a", "b"]);
    }

    /// A generated interleaving of the pop-out lifecycle over two registries — the origin window
    /// and the one-tab pop-out its Rex tab moves to — checked against the invariants the pop-out
    /// docblocks state, after every step rather than in one hand-picked order.
    mod registry_model {
        use super::*;
        use proptest::prelude::*;

        type Asked = std::sync::Arc<std::sync::Mutex<Vec<RexOpen>>>;

        const RECORDS: [&str; 3] = ["r0", "r1", "r2"];

        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Reg {
            Origin,
            Out,
        }

        #[derive(Debug, Clone)]
        enum Op {
            Take,
            Adopt,
            Activate(Reg, bool),
            EnsureColumn(Reg),
            ForceAgents(Reg, u8, Option<u8>),
            CloseAgent(Reg, u8),
            Sync(Reg, u8, Option<u8>),
            Unload(Reg),
            /// Answer `t`'s main-pane open in `Reg` with the latest token log `usize` handed out
            /// (every registry ever made, in order), `Some(mask)` of live agents or a refusal.
            AnswerMain(Reg, usize, Option<u8>),
            AnswerColumn(Reg, usize, bool),
            BeginChange(Reg),
            EndChange(Reg),
        }

        fn reg() -> impl Strategy<Value = Reg> {
            prop_oneof![Just(Reg::Origin), Just(Reg::Out)]
        }

        fn op() -> impl Strategy<Value = Op> {
            let mask = 0u8..8;
            let pick = proptest::option::of(0u8..3);
            let moves = prop_oneof![Just(Op::Take), Just(Op::Adopt)];
            let opens = prop_oneof![
                (reg(), any::<bool>()).prop_map(|(r, u)| Op::Activate(r, u)),
                reg().prop_map(Op::EnsureColumn),
                (reg(), 0usize..4, proptest::option::of(mask.clone()))
                    .prop_map(|(r, l, a)| Op::AnswerMain(r, l, a)),
                (reg(), 0usize..4, any::<bool>()).prop_map(|(r, l, ok)| Op::AnswerColumn(r, l, ok)),
                reg().prop_map(Op::BeginChange),
                reg().prop_map(Op::EndChange),
            ];
            let agents = prop_oneof![
                (reg(), mask.clone(), pick.clone()).prop_map(|(r, m, s)| Op::ForceAgents(r, m, s)),
                (reg(), 0u8..3).prop_map(|(r, i)| Op::CloseAgent(r, i)),
                (reg(), mask, pick).prop_map(|(r, m, s)| Op::Sync(r, m, s)),
                reg().prop_map(Op::Unload),
            ];
            prop_oneof![2 => moves, 3 => opens, 3 => agents]
        }

        fn records(mask: u8) -> Vec<&'static str> {
            (0..3)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| RECORDS[i])
                .collect()
        }

        /// Where tab `t`'s entry is: home, between windows, or in the pop-out.
        enum Where {
            Origin,
            Transit(Reg, MovedTab),
            Out,
        }

        struct World {
            origin: Registry,
            /// The pop-out's registry while `t` is in it; it closes as the tab leaves.
            out: Option<Registry>,
            at: Where,
            /// Each registry's Rex open log, every one ever made, in order; `[0]` is the origin's.
            logs: Vec<Asked>,
            /// Which log the live pop-out's opener writes to.
            out_log: usize,
        }

        impl World {
            fn new() -> World {
                let (mut origin, asked) = rex_registry();
                origin.add(&spec("a", "/tmp/a"), false).unwrap();
                origin.add(&split_rex_spec("t", 2), false).unwrap();
                World {
                    origin,
                    out: None,
                    at: Where::Origin,
                    logs: vec![asked],
                    out_log: 0,
                }
            }

            fn reg(&mut self, which: Reg) -> Option<&mut Registry> {
                match which {
                    Reg::Origin => Some(&mut self.origin),
                    Reg::Out => self.out.as_mut(),
                }
            }

            fn latest_token(&self, log: usize, column: bool) -> Option<u64> {
                let log = self.logs.get(log % self.logs.len())?.lock().unwrap();
                log.iter()
                    .rev()
                    .find(|q| tab_of_secondary(&q.pane_key).is_some() == column)
                    .map(|q| q.token)
            }

            /// Every pending open token in `r`, by pane.
            fn opening_tokens(r: &Registry) -> Vec<u64> {
                r.tabs.iter().flat_map(entry_tokens).collect()
            }

            fn apply(&mut self, op: &Op) {
                match op.clone() {
                    Op::Take => {
                        let (from, moved) = match self.at {
                            Where::Origin => (Reg::Origin, self.origin.take_tab("t")),
                            Where::Out => (Reg::Out, self.out.as_mut().unwrap().take_tab("t")),
                            Where::Transit(..) => return,
                        };
                        let moved = moved.expect("a tab that is here moves");
                        if from == Reg::Out {
                            // The pop-out window closes behind its one tab.
                            self.out = None;
                        }
                        self.at = Where::Transit(from, moved);
                    }
                    Op::Adopt => {
                        if !matches!(self.at, Where::Transit(..)) {
                            return;
                        }
                        let Where::Transit(from, moved) =
                            std::mem::replace(&mut self.at, Where::Origin)
                        else {
                            unreachable!()
                        };
                        match from {
                            Reg::Origin => {
                                let (mut out, asked) = rex_registry();
                                assert!(out.adopt_tab(moved).is_ok(), "a fresh pop-out adopts");
                                self.logs.push(asked);
                                self.out_log = self.logs.len() - 1;
                                self.out = Some(out);
                                self.at = Where::Out;
                            }
                            Reg::Out => {
                                assert!(
                                    self.origin.adopt_tab(moved).is_ok(),
                                    "the origin's placeholder takes the tab home"
                                );
                                self.at = Where::Origin;
                            }
                        }
                    }
                    Op::Activate(w, user) => {
                        if let Some(r) = self.reg(w) {
                            let _ = if user {
                                r.activate_user("t")
                            } else {
                                r.activate("t")
                            };
                        }
                    }
                    Op::EnsureColumn(w) => {
                        if let Some(r) = self.reg(w) {
                            if let Some(i) = r.tabs.iter().position(|t| t.id == "t") {
                                let _ = r.ensure_spawned(i, PaneIdx::Block(0), false);
                            }
                        }
                    }
                    Op::ForceAgents(w, mask, sel) => {
                        if let Some(r) = self.reg(w) {
                            // The test hook writes straight into an entry; a placeholder's agents
                            // are the pop-out's, so it is never given any.
                            if !r.is_placeholder("t") {
                                r.force_ready_agents(
                                    "t",
                                    &records(mask),
                                    sel.map(|i| RECORDS[i as usize]),
                                );
                            }
                        }
                    }
                    Op::CloseAgent(w, i) => {
                        if let Some(r) = self.reg(w) {
                            let _ = r.close_agent("t", RECORDS[i as usize]);
                        }
                    }
                    Op::Sync(w, mask, sel) => {
                        if let Some(r) = self.reg(w) {
                            let found = AgentsOpened {
                                agents: records(mask)
                                    .into_iter()
                                    .map(|rec| (rec.to_string(), target(&format!("block:{rec}"))))
                                    .collect(),
                                selected: sel.map(|i| RECORDS[i as usize].to_string()),
                            };
                            let _ = r.sync_agents("t", found, true);
                        }
                    }
                    Op::Unload(w) => {
                        if let Some(r) = self.reg(w) {
                            r.unload("t");
                        }
                    }
                    Op::AnswerMain(w, log, agents) => {
                        let log = log % self.logs.len();
                        let Some(token) = self.latest_token(log, false) else {
                            return;
                        };
                        let own = match w {
                            Reg::Origin => 0,
                            Reg::Out => self.out_log,
                        };
                        let answer = match agents {
                            Some(mask) => Ok(RexAnswer::Agents(AgentsOpened {
                                agents: records(mask)
                                    .into_iter()
                                    .map(|rec| (rec.to_string(), target(&format!("block:{rec}"))))
                                    .collect(),
                                selected: records(mask).first().map(|s| s.to_string()),
                            })),
                            None => Err("refused".into()),
                        };
                        let Some(r) = self.reg(w) else { return };
                        let landed = r.rex_opened("t", token, answer);
                        if log != own || (w == Reg::Out && self.out.is_none()) {
                            assert!(
                                matches!(landed, RexLanded::Stale),
                                "an answer to another registry's open never lands"
                            );
                        }
                    }
                    Op::AnswerColumn(w, log, ok) => {
                        let log = log % self.logs.len();
                        let Some(token) = self.latest_token(log, true) else {
                            return;
                        };
                        let own = match w {
                            Reg::Origin => 0,
                            Reg::Out => self.out_log,
                        };
                        let answer = match ok {
                            true => Ok(RexAnswer::Column(opened(vec![scratch("w1", &["a"])]))),
                            false => Err("refused".into()),
                        };
                        let Some(r) = self.reg(w) else { return };
                        let landed = r.rex_opened(&secondary_id("t"), token, answer);
                        if log != own {
                            assert!(
                                matches!(landed, RexLanded::Stale),
                                "an answer to another registry's column open never lands"
                            );
                        }
                    }
                    Op::BeginChange(w) => {
                        if let Some(r) = self.reg(w) {
                            let _ = r.begin_column_change("t");
                        }
                    }
                    Op::EndChange(w) => {
                        if let Some(r) = self.reg(w) {
                            r.end_column_change("t");
                        }
                    }
                }
            }

            fn check(&self) {
                let t = |r: &Registry| {
                    r.tabs
                        .iter()
                        .find(|e| e.id == "t")
                        .map(|e| e.is_placeholder())
                };
                // (a) `t` is live in exactly one place, and the origin holds its placeholder
                // while it is anywhere else.
                match &self.at {
                    Where::Origin => {
                        assert_eq!(t(&self.origin), Some(false), "home: the origin holds t");
                        assert!(self.out.is_none());
                    }
                    Where::Transit(..) => {
                        assert_eq!(t(&self.origin), Some(true), "in transit: a placeholder");
                        assert!(self.out.is_none());
                    }
                    Where::Out => {
                        assert_eq!(t(&self.origin), Some(true), "out: a placeholder");
                        let out = self.out.as_ref().unwrap();
                        assert_eq!(out.tabs.len(), 1, "a pop-out holds one tab");
                        assert_eq!(t(out), Some(false), "the pop-out holds t itself");
                    }
                }
                // (b) A placeholder stays a bare placeholder whatever is done to it, and only a
                // main pane is ever Detached.
                for r in std::iter::once(&self.origin).chain(self.out.as_ref()) {
                    for e in &r.tabs {
                        if e.is_placeholder() {
                            assert!(e.primary.agents.is_empty(), "a placeholder holds no agents");
                            assert!(e.column.is_none(), "a placeholder holds no column");
                            assert_eq!(e.primary.rex, RexState::Idle, "nothing opens for it");
                            assert_eq!(e.primary.selected, None);
                        }
                        let detached_below_main = e
                            .slots_mut_free()
                            .skip(1)
                            .any(|s| matches!(s, TabSlot::Detached));
                        assert!(!detached_below_main, "only a main pane is ever Detached");
                    }
                }
                // (c) No two pending opens anywhere share a token.
                let mut all: Vec<u64> = Self::opening_tokens(&self.origin);
                if let Some(out) = &self.out {
                    all.extend(Self::opening_tokens(out));
                }
                if let Where::Transit(_, moved) = &self.at {
                    all.extend(entry_tokens(&moved.entry));
                }
                let mut dedup = all.clone();
                dedup.sort_unstable();
                dedup.dedup();
                assert_eq!(dedup.len(), all.len(), "two pending opens share a token");
                // (d) A registry waits only on tokens its own opener handed out, so an answer
                // meant for it can land; and a column is in flight only while one is pending.
                let own = |r: &Registry, log: &Asked| {
                    let log = log.lock().unwrap();
                    for tok in Self::opening_tokens(r) {
                        assert!(
                            log.iter().any(|q| q.token == tok),
                            "a pending open carries a token this registry never handed out"
                        );
                    }
                };
                own(&self.origin, &self.logs[0]);
                if let Some(out) = &self.out {
                    own(out, &self.logs[self.out_log]);
                }
                for r in std::iter::once(&self.origin).chain(self.out.as_ref()) {
                    for e in &r.tabs {
                        let pending = e
                            .column
                            .as_ref()
                            .is_some_and(|c| c.rex.opening().is_some() || c.changing);
                        assert_eq!(r.column_in_flight(&e.id).is_some(), pending);
                    }
                }
            }
        }

        /// Every pending open token of one tab entry: its main pane's, its agents', its column's.
        fn entry_tokens(e: &TabEntry) -> Vec<u64> {
            std::iter::once(&e.primary.rex)
                .chain(e.primary.agents.iter().map(|a| &a.rex))
                .chain(e.column.iter().map(|c| &c.rex))
                .filter_map(RexState::opening)
                .collect()
        }

        impl TabEntry {
            /// [`slots_mut`](TabEntry::slots_mut)'s slots, read-only: the main pane's first.
            fn slots_mut_free(&self) -> impl Iterator<Item = &TabSlot> {
                self.keyed().map(|(_, _, s)| s)
            }
        }

        fn cases() -> u32 {
            std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(64)
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: cases(),
                failure_persistence: None,
                ..ProptestConfig::default()
            })]

            #[test]
            fn pop_out_lifecycle_model(ops in proptest::collection::vec(op(), 1..40)) {
                let mut w = World::new();
                w.check();
                for op in &ops {
                    w.apply(op);
                    w.check();
                }
            }
        }
    }
}
