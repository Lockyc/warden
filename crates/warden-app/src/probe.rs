//! Session-presence probes. warden runs a user-configured shell command per
//! tab and reports its [`Presence`] (live / recoverable / absent, by exit code)
//! to the chrome. Generic by design — warden knows nothing about tmux/amux;
//! the command lives in config.

use crate::manager::{tab_rows, PopOrigin};
use crate::ManagerState;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// A tab's session state, as reported by its `probe` command's exit code.
///
/// Three states, not two: `Recoverable` is the seam between "there's a session" and "there's
/// nothing" — no live session, but the probe reports a *restorable* one (the canonical amux case:
/// a crashed session a plain `amux` launch would offer to restore). warden renders it as a ghost
/// and keeps the same start affordance, so clicking it is what triggers the restore.
///
/// The exit vocabulary is deliberately sparse so a hand-rolled probe degrades gracefully: a
/// `tmux has-session` one-liner never exits 3, so it simply never ghosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub enum Presence {
    /// Exit 0 — a live session. Cyan dot; kill affordance when `kill` is configured.
    #[serde(rename = "on")]
    Present,
    /// Exit 3 — no live session, but a restorable one. Ghost; start affordance only.
    #[serde(rename = "ghost")]
    Recoverable,
    /// Every other outcome — clean non-zero, spawn failure, or timeout. Hollow ring.
    #[serde(rename = "off")]
    Absent,
}

/// One tab's probe work-item: `(id, dir, title, probe_cmd)` — the snapshot shape `probe_targets`
/// yields and the unit a sweep worker runs.
type ProbeWork = (String, PathBuf, String, String);

/// Upper bound on how many tab probes run at once in a single window's sweep. It caps the burst of
/// concurrent `sh -c` children so a wide `[[window.root]]` (dozens of discovered tabs) can't fork a
/// hundred processes at once. With this cap a ~40-tab window sweeps in ~3 waves of one probe
/// (~0.1s each) instead of ~40 sequential probes (~4s). The just-bumped tab is probed first (see `order_work`) so it lands in the first
/// wave regardless of its list position.
///
/// **A probe is CPU-bound, not I/O-bound — the cap above the core count is deliberate anyway.**
/// Measured 2026-08-24: 5 sequential `amux --probe` runs took 0.509s wall for 0.466s of CPU (~92%),
/// and the CPU is mostly `sys` — it is `fork`/`exec` work, not blocking on a socket. A concurrent
/// 5-tab burst spends ~0.42s of CPU inside a ~94ms window (~4.5 cores; `sys` 0.26s vs `user` 0.16s).
/// Exceeding the core count still makes sense — the waves are short and latency-sensitive — but do
/// not reason about this constant as if probes were idle waiters; raising it raises peak CPU
/// roughly linearly.
///
/// **Per-probe cost.** Measured back-to-back on this machine (2026-08-24), canonical
/// `amux --probe` (agentmux ≥ 0.37.2): ~47ms for a dir with a live session, ~70ms for a
/// session-less dir, 21 forks per probe.
///
/// **Where the time goes, in order:** `session_log.sh dropped --pending` on the session-less path only
/// (~20-35ms, the largest single item there), then irreducible per-process cost — `bash`
/// interpreter startup plus a Gatekeeper assessment per exec, since this is a Homebrew bash. The
/// `tmux` call that actually answers the question is ~7ms. Parsing amux is NOT a factor (a few ms).
/// Treat the absolute figures as load-dependent — they move with what else the machine is doing —
/// and compare before/after in one sitting rather than against a number recorded months earlier.
///
/// **So `probe_interval` cannot bound this** — the burst rate is fixed, so raising the floor only
/// widens the gaps between bursts. The levers are the probe command's own cost and the tab count.
/// Batching N tabs into one `amux` invocation is the next lever and is deferred in agentmux's
/// `docs/FOLLOWUPS.md`; the fix belongs there, not here, because amux owns the socket layout.
///
/// **Two mitigations bound this cost, so the sweep never stalls rendering:** agentmux's
/// `session_log.sh dropped` short-circuits (grep-cost) when the cwd never appears in the ledger —
/// the dominant `[[window.root]]` case — and every sweep worker runs at utility QoS (see
/// `set_utility_qos`), so the `amux --probe` children inherit it and yield to libghostty's render
/// thread even when a probe is expensive. `just bench` (`probe_qos_bench`) is the manual A/B that
/// surfaces the QoS half.
///
/// The ledger's cwd filter is exact string equality against the *interactive shell's* logical
/// `$PWD`, which is why [`tab_command`] hands the child the configured `dir` as its `PWD` rather than
/// letting `sh` recompute the physical one — see the comment there.
const MAX_PROBE_CONCURRENCY: usize = 16;

/// Per-probe deadline. A window's probes run concurrently on a bounded pool, but a wedged command (a
/// hung `tmux`, a probe that blocks on I/O) would still tie up one pool slot — and enough wedged
/// probes could starve the pool and stall the sweep. Bounded here: long enough for a healthy
/// `amux --probe` (sub-second), short enough that a stuck probe frees its slot within a few seconds.
/// On timeout the child is killed and the tab treated as absent.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for a `kill`/`suspend` command (see [`run_end`]): generous, since a graceful teardown
/// may take a while, but finite, so a wedged one doesn't leak its process group for good.
const END_TIMEOUT: Duration = Duration::from_secs(120);

/// Fast-burst probe interval — the cadence a window polls at while it is "hot" (a key moment
/// just fired) and its session state hasn't settled yet.
pub(crate) const FAST: Duration = Duration::from_millis(400);
/// Scheduler wake granularity — it wakes on a bump OR at least this often to service due windows.
pub(crate) const TICK: Duration = Duration::from_millis(200);
/// Ceiling on a single burst: a flapping/nondeterministic probe never "settles", so without this it
/// would pin the scheduler Fast forever. After CAP the window drops to the slow floor regardless.
pub(crate) const CAP: Duration = Duration::from_secs(20);
/// Consecutive unchanged passes that count as "settled" (~AGREE_TARGET * FAST of agreement).
pub(crate) const AGREE_TARGET: u32 = 3;

/// The cadence a window should adopt after a probe pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Cadence {
    /// Keep bursting at [`FAST`] — state hasn't settled and the burst hasn't hit [`CAP`].
    Fast,
    /// Settled (or capped): poll at the slow floor after this delay.
    Slow(Duration),
    /// Settled (or capped) with `probe_interval == 0`: event-driven only, no steady poll.
    Idle,
}

/// The transition a directional tab-bump expects its tab's presence to make.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Await {
    /// The session should come **up** (start / cold-activate): reach `Present`.
    Up,
    /// The session should stop running (⏻ suspend): leave `Present` — a suspend lands on the ghost.
    Down,
    /// The session should be gone outright (☠ destroy): reach `Absent`. A ☠ on a ghost discards the
    /// restorable session, so it starts off `Present` and must still wait for the ghost to clear.
    Gone,
}

/// Whether an *armed* tab-bump's expected transition still hasn't landed, given this pass's probed
/// presence for the awaited tab. Pending (`true`) means "the transition we're waiting for hasn't
/// happened — keep bursting".
///
/// **Directional, not leave-baseline, so it self-satisfies when there's nothing to wait for.**
/// Activating a tab whose session is already live arms [`Await::Up`], and this returns `false`
/// immediately (already `Present`) — so a plain tab-switch never bursts to [`CAP`]. A kill that
/// finds the session already gone likewise disarms at once. The dot is still driven by the
/// per-tab changed-only emit regardless; this only governs how long the *burst* stays hot.
fn await_pending(now: Presence, want: Await) -> bool {
    match want {
        Await::Up => now != Presence::Present,
        Await::Down => now == Presence::Present,
        Await::Gone => now != Presence::Absent,
    }
}

/// Pure fast-until-stable transition. Given whether this pass's states changed vs the previous pass,
/// the running agreement count, how long the current burst has run, the slow-floor seconds, and
/// whether an armed tab-bump's expected transition is still pending, return the new agreement count
/// and the cadence to adopt next.
///
/// Ordinarily settling requires [`AGREE_TARGET`] consecutive unchanged passes, and a burst is
/// force-ended at [`CAP`] so a flapping signal can't burst forever (`slow_secs == 0` maps a
/// settled/capped window to [`Cadence::Idle`]).
///
/// **`awaiting_pending` overrides settling until the expected transition lands.** A tab-specific
/// trigger (kill/start/cold-activate) expects a *change*, so its "still the old state" passes are the
/// burst *waiting*, not the burst *settled* — counting them as agreement would settle the window
/// onto the pre-transition state and drop it to the slow floor before the async transition (session
/// teardown / startup) completed, so the dot would only catch up on the next slow poll. While `awaiting_pending`, the burst stays [`Cadence::Fast`] with agreement
/// reset, so it can't settle early — still bounded by [`CAP`], which wins over a stuck await.
pub(crate) fn advance(
    changed: bool,
    agree: u32,
    elapsed: Duration,
    slow_secs: u64,
    awaiting_pending: bool,
) -> (u32, Cadence) {
    let capped = elapsed >= CAP;
    // The expected transition hasn't landed yet: keep the burst hot (never settle on the old
    // state), unless CAP has fired — CAP is the backstop for a transition that never arrives.
    if awaiting_pending && !capped {
        return (0, Cadence::Fast);
    }
    let agree = if changed { 0 } else { agree + 1 };
    let settled = agree >= AGREE_TARGET;
    if settled || capped {
        if slow_secs == 0 {
            (agree, Cadence::Idle)
        } else {
            (agree, Cadence::Slow(Duration::from_secs(slow_secs)))
        }
    } else {
        (agree, Cadence::Fast)
    }
}

/// Per-window schedule state owned by the scheduler thread (never shared/locked).
struct WindowSchedule {
    next_due: Instant,
    prev: BTreeMap<String, Presence>,
    agree: u32,
    burst_start: Instant,
    /// The tab a tab-specific bump (kill/start/activate) named, to probe first on the next pass.
    /// Set by such a bump, `take`n when the window is probed (applies to that one pass only). A
    /// whole-window bump (hot-reload/rescan/focus) leaves it unset — natural list order.
    priority: Option<String>,
    /// An *armed* await: `(tab id, expected transition)`. Set by a directional tab-bump (kill /
    /// suspend / start / cold-activate) so the burst can't settle onto the pre-transition state —
    /// it stays Fast until that tab reaches the expected side (or [`CAP`] fires), then is cleared.
    /// See `advance`/`await_pending`. `None` = ordinary fast-until-stable settling.
    awaiting: Option<(String, Await)>,
}

/// A `next_due` far enough in the future to mean "Idle — only a bump wakes this window".
fn idle_due(now: Instant) -> Instant {
    now + Duration::from_secs(365 * 24 * 3600)
}

/// Demote the calling thread to utility QoS (macOS). Spawned child processes inherit the
/// spawning thread's QoS via `posix_spawn`, so a probe sweep worker that calls this makes its
/// `sh -c "<probe>"` children utility-QoS too — below libghostty's user-interactive render thread,
/// so the fork storm yields to rendering. No-op off macOS so the pure probe unit tests stay
/// portable. Orthogonal to cadence / concurrency / priority ordering.
///
/// **Utility, never background.** Background QoS is starved without bound under contention (CPU
/// and tier-3 I/O throttling): on a saturated machine a background-QoS `posix_spawn` of `/bin/sh`
/// does not return for minutes. The spawn blocks *before* [`PROBE_TIMEOUT`] arms, so every pool
/// worker wedges in the syscall, the sweep's `thread::scope` never joins, and the single scheduler
/// stops probing every window — no dot updates at all until the load clears. Utility spawns the
/// same `sh` in ~0.1s under that load.
#[cfg(target_os = "macos")]
fn set_utility_qos() {
    // SAFETY: a thread-local libpthread call with no preconditions; the return is advisory.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}
#[cfg(not(target_os = "macos"))]
fn set_utility_qos() {}

/// Background presence-probe scheduler. Owns per-window `WindowSchedule`s; wakes on a `bump` or every
/// [`TICK`]. On a bump a window goes Fast (probe asap, reset agreement + burst clock); each due window
/// is probed, its result diffed against the previous pass, and `advance` decides the next cadence
/// (Fast until the state settles for [`AGREE_TARGET`] passes or the burst hits [`CAP`], then the slow
/// floor `interval`, or Idle when `interval == 0`). This is the ONLY probe driver — no other code
/// spawns probe passes; triggers `bump` instead. Run inside a dedicated thread.
pub fn run_scheduler(app: AppHandle, interval: Arc<AtomicU64>) {
    let (tx, rx) = mpsc::channel::<Bump>();
    install_bump_tx(tx);
    let mut sched: HashMap<String, WindowSchedule> = HashMap::new();

    loop {
        // Block until a bump arrives or TICK elapses, then drain any other queued bumps.
        let first = rx.recv_timeout(TICK);
        let now = Instant::now();
        let mut bumps: Vec<Bump> = Vec::new();
        if let Ok(b) = first {
            bumps.push(b);
        }
        while let Ok(b) = rx.try_recv() {
            bumps.push(b);
        }
        let slow = interval.load(Ordering::Relaxed);

        // Apply bumps: window goes hot (probe immediately, fresh burst).
        for Bump { label, tab, want } in bumps {
            let s = sched.entry(label).or_insert_with(|| WindowSchedule {
                next_due: now,
                prev: BTreeMap::new(),
                agree: 0,
                burst_start: now,
                priority: None,
                awaiting: None,
            });
            s.next_due = now;
            s.agree = 0;
            s.burst_start = now;
            // A tab-specific bump names the tab to probe first; a whole-window bump (tab == None)
            // must not clear a priority a coalesced tab-bump set in the same drain.
            if let Some(id) = &tab {
                // A directional bump (kill/start/cold-activate) also arms an await so the burst
                // holds until that tab's expected transition lands; a plain tab-bump (warm
                // activate) leaves any existing await alone (CAP still bounds it).
                if let Some(want) = want {
                    s.awaiting = Some((id.clone(), want));
                }
                s.priority = tab;
            }
        }

        // Reconcile the schedule map against currently-live windows: drop closed ones, and add
        // newly-opened ones in a slow/idle state (their first Fast burst comes from the chrome's
        // probe_now bump once its listener is ready — avoids the emit-before-listener race).
        let live: Vec<String> = app
            .try_state::<ManagerState>()
            .map(|st| {
                let m = st.lock();
                m.probe_targets(None).into_iter().map(|(l, _)| l).collect()
            })
            .unwrap_or_default();
        sched.retain(|l, _| live.contains(l));
        for l in &live {
            sched.entry(l.clone()).or_insert_with(|| WindowSchedule {
                next_due: if slow > 0 {
                    now + Duration::from_secs(slow)
                } else {
                    idle_due(now)
                },
                prev: BTreeMap::new(),
                agree: 0,
                burst_start: now,
                priority: None,
                awaiting: None,
            });
        }

        // Probe every due window and advance its cadence.
        for (label, s) in sched.iter_mut() {
            if now < s.next_due {
                continue;
            }
            // Priority applies to this one pass; take it so the next pass reverts to list order.
            let priority = s.priority.take();
            let new = probe_window(&app, label, &s.prev, priority.as_deref());
            // A probe pass BLOCKS this loop for its wall-clock (a slow probe → seconds), so
            // schedule the next due time from when the pass FINISHED, not the iteration start
            // (`now`). Off `now`, a pass slower than the cadence makes `now + FAST` already in the
            // past → the window is instantly due again → the scheduler back-to-back re-probes with
            // zero breathing room (one slow tab pegs the loop). `pass_end + FAST` guarantees at
            // least a FAST gap after each pass. `elapsed` (the burst-vs-CAP clock) is also taken at
            // `pass_end`, so a slow pass counts its full wall-clock toward CAP.
            let pass_end = Instant::now();
            let changed = new != s.prev;
            // Is an armed tab-bump still waiting for its expected transition? (A tab that dropped
            // out of the work-list reads as Absent, which resolves the await one way or the other.)
            let awaiting_pending = s.awaiting.as_ref().is_some_and(|(id, want)| {
                let now_p = new.get(id).copied().unwrap_or(Presence::Absent);
                await_pending(now_p, *want)
            });
            let elapsed = pass_end.duration_since(s.burst_start);
            let (agree, cadence) = advance(changed, s.agree, elapsed, slow, awaiting_pending);
            // Disarm once the transition landed (no longer pending) or the burst hit CAP — so a
            // stale baseline can't keep re-arming Fast on later passes.
            if !awaiting_pending || elapsed >= CAP {
                s.awaiting = None;
            }
            s.prev = new;
            s.agree = agree;
            s.next_due = match cadence {
                Cadence::Fast => pass_end + FAST,
                Cadence::Slow(d) => pass_end + d,
                Cadence::Idle => idle_due(pass_end),
            };
        }
    }
}

/// Whether tab `id`'s freshly-probed `on` differs from the previous pass's value — i.e. whether
/// this pass must re-emit its dot. A tab absent from `prev` (never probed, or a fresh window)
/// counts as changed, so the first pass populates every dot. Emitting only changed tabs (paired
/// with the concurrent, priority-first sweep) lets a killed/started tab's dot update within ~one
/// probe, and keeps a settled window's pass silent instead of re-emitting all N states every tick.
fn presence_changed(prev: &BTreeMap<String, Presence>, id: &str, on: Presence) -> bool {
    prev.get(id).copied() != Some(on)
}

/// The env var carrying a tab's `dir` into its `probe`/`kill`/`suspend` command; `{dir}` expands to it.
const DIR_VAR: &str = "WARDEN_DIR";
/// The env var carrying a tab's `title` into its `probe`/`kill`/`suspend` command; `{title}` expands to it.
const TITLE_VAR: &str = "WARDEN_TITLE";

/// Rewrite the per-tab tokens of a `probe`/`kill`/`suspend` command into references to the env vars
/// [`tab_command`] sets: `{dir}` → [`DIR_VAR`], `{title}` → [`TITLE_VAR`]. The values themselves
/// never enter the script text, so a `[[window.root]]`-discovered folder named `x$(cmd)` stays data:
/// it reaches the command as exact text and is never parsed as shell.
///
/// Each reference is double-quoted for the quoting context it lands in — `"${VAR}"` unquoted, bare
/// `${VAR}` inside an existing `"…"`, and `'"${VAR}"'` (close, quote, reopen) inside `'…'` — so a
/// bare `{dir}`, a `"{dir}"` and a `'{dir}'` all expand to the exact value with no word splitting.
/// A `$(…)` or backtick substitution opens a fresh unquoted context, even inside `"…"`, so its
/// tokens are quoted as bare ones. Other text is left verbatim.
pub fn substitute(cmd: &str) -> String {
    /// One open quoting context; the command's top level is unquoted, so it has none.
    enum Ctx {
        Single,
        Double,
        /// `$(…)`, with the depth of plain `(` open inside it.
        Subst(u32),
        Tick,
    }
    let mut out = String::with_capacity(cmd.len());
    let mut stack: Vec<Ctx> = Vec::new();
    let mut rest = cmd;
    while let Some(c) = rest.chars().next() {
        let var = [("{dir}", DIR_VAR), ("{title}", TITLE_VAR)]
            .into_iter()
            .find(|(token, _)| rest.starts_with(token));
        if let Some((token, var)) = var {
            match stack.last() {
                Some(Ctx::Double) => out.push_str(&format!("${{{var}}}")),
                Some(Ctx::Single) => out.push_str(&format!("'\"${{{var}}}\"'")),
                _ => out.push_str(&format!("\"${{{var}}}\"")),
            }
            rest = &rest[token.len()..];
            continue;
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
        match (stack.last_mut(), c) {
            (Some(Ctx::Single), '\'') => {
                stack.pop();
            }
            (Some(Ctx::Single), _) => {}
            // A backslash outside single quotes escapes the next character, quote marks included.
            (_, '\\') => {
                if let Some(next) = rest.chars().next() {
                    out.push(next);
                    rest = &rest[next.len_utf8()..];
                }
            }
            (_, '$') if rest.starts_with('(') => {
                out.push('(');
                rest = &rest[1..];
                stack.push(Ctx::Subst(0));
            }
            (Some(Ctx::Tick), '`') => {
                stack.pop();
            }
            (_, '`') => stack.push(Ctx::Tick),
            (Some(Ctx::Double), '"') => {
                stack.pop();
            }
            (Some(Ctx::Double), _) => {}
            (_, '\'') => stack.push(Ctx::Single),
            (_, '"') => stack.push(Ctx::Double),
            (Some(Ctx::Subst(depth)), '(') => *depth += 1,
            (Some(Ctx::Subst(0)), ')') => {
                stack.pop();
            }
            (Some(Ctx::Subst(depth)), ')') => *depth -= 1,
            _ => {}
        }
    }
    out
}

/// `sh -c cmd` for tab `dir`/`title`, as every probe, kill and suspend runs: tokens rewritten by
/// [`substitute`] and their values passed out of band in [`DIR_VAR`]/[`TITLE_VAR`], cwd = `dir`,
/// stdout/stderr discarded (an end command keeps its stderr, [`run_end`]).
fn tab_command(cmd: &str, dir: &Path, title: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(substitute(cmd))
        .current_dir(dir)
        // `current_dir` sets the child's cwd but NOT its `PWD`, so `sh` recomputes `PWD` from the
        // physical `getcwd()` — which differs from `dir` whenever the configured path reaches the
        // directory logically: through a symlink, or with different case on a case-insensitive
        // volume. The tab's own shell gets the configured string (libghostty exports it), so
        // without this the probe and the terminal disagree about the same tab's directory, and any
        // probe keyed on `$PWD` misses. Canonical case: `amux` shards its tmux sockets on
        // `cksum "$PWD"` and dir-guards on `@amux_dir = "$PWD"`, so a `dir` whose case differs from
        // disk probed a socket the session was never on — a permanently hollow presence dot (and,
        // via the same code path, a `kill` that silently reaped nothing).
        .env("PWD", dir)
        .env(DIR_VAR, dir)
        .env(TITLE_VAR, title)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group, so a timeout can kill everything the command started.
        .process_group(0);
    command
}

/// How a [`run_bounded`] command ended.
enum Outcome {
    /// It exited; the code, or `None` if a signal ended it.
    Exited(Option<i32>),
    /// `sh` itself couldn't be spawned (already logged).
    SpawnFailed,
    /// It outlived its deadline, and its process group was killed.
    TimedOut,
}

/// Run `cmd` for tab `dir`/`title` (see [`tab_command`]) and wait at most `timeout` for it. On
/// timeout the whole process group is killed (`tab_command` makes `sh` its leader): a wedged command
/// is usually wedged in a grandchild (the tmux client under `amux --probe`), which killing `sh` alone
/// would orphan, one more per probe pass until the wedge clears.
///
/// A command that couldn't run is logged — distinct from a clean non-zero exit, a misconfiguration
/// that must be diagnosable rather than a permanently-hollow dot with no signal. `sh` itself
/// failing to spawn (missing dir, interior NUL) is [`Outcome::SpawnFailed`]; a missing binary or
/// bad path inside the command is `sh`'s exit 127 (126: not executable), logged once per
/// command and dir ([`warn_unrunnable`]) since it recurs every pass.
fn run_bounded(cmd: &str, dir: &Path, title: &str, timeout: Duration) -> Outcome {
    run_bounded_with(cmd, dir, title, timeout, Stdio::null())
}

/// [`run_bounded`], with the command's stderr sent to `stderr`.
fn run_bounded_with(
    cmd: &str,
    dir: &Path,
    title: &str,
    timeout: Duration,
    stderr: Stdio,
) -> Outcome {
    let outcome = run_bounded_inner(cmd, dir, title, timeout, stderr);
    if let Outcome::Exited(Some(code @ (126 | 127))) = outcome {
        warn_unrunnable(cmd, dir, code);
    }
    outcome
}

/// Log that `cmd` in `dir` exited `code` (126/127: the shell couldn't run it), the first time only.
fn warn_unrunnable(cmd: &str, dir: &Path, code: i32) {
    static SEEN: OnceLock<Mutex<std::collections::HashSet<(String, PathBuf)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let first = seen
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((cmd.to_owned(), dir.to_owned()));
    if first {
        log::warn!(
            "{cmd:?} in {dir:?} couldn't run (exit {code}: command not found or not executable)"
        );
    }
}

fn run_bounded_inner(
    cmd: &str,
    dir: &Path,
    title: &str,
    timeout: Duration,
    stderr: Stdio,
) -> Outcome {
    let mut child = match tab_command(cmd, dir, title).stderr(stderr).spawn() {
        Ok(child) => child,
        Err(e) => {
            log::warn!("{cmd:?} failed to spawn in {dir:?}: {e}");
            return Outcome::SpawnFailed;
        }
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Outcome::Exited(status.code()),
            Ok(None) if Instant::now() >= deadline => {
                // SAFETY: plain syscall on a pgid this child leads; it is not yet reaped.
                unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
                let _ = child.wait();
                return Outcome::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => return Outcome::Exited(None),
        }
    }
}

/// Run `cmd` for tab `dir`/`title` (see [`tab_command`]), mapping its exit code to a [`Presence`]:
/// `0` ⇒ [`Presence::Present`] (a live session), `3` ⇒ [`Presence::Recoverable`] (no live session,
/// but a restorable one — warden ghosts the dot), everything else ⇒ [`Presence::Absent`].
///
/// **The collapse direction is load-bearing.** Only a clean exit 3 means recoverable; a spawn/exec
/// failure (broken probe command) and a timeout (wedged probe, killed) both collapse to `Absent`,
/// never `Recoverable` — a misconfigured probe must not ghost every tab in the sidebar.
///
/// stdout/stderr are discarded — this runs every `probe_interval` seconds in the background, so a
/// chatty probe (or one whose stderr isn't redirected) must not spam warden. Bounded by
/// [`PROBE_TIMEOUT`] so a wedged probe frees its pool slot instead of starving the sweep.
pub fn run_probe(cmd: &str, dir: &Path, title: &str) -> Presence {
    match run_bounded(cmd, dir, title, PROBE_TIMEOUT) {
        Outcome::Exited(Some(0)) => Presence::Present,
        // Only a CLEAN exit 3 ghosts. A signal-killed probe has no code and lands in the
        // catch-all below, as it must.
        Outcome::Exited(Some(3)) => Presence::Recoverable,
        Outcome::Exited(_) | Outcome::SpawnFailed | Outcome::TimedOut => Presence::Absent,
    }
}

/// Run a tab's `kill`/`suspend` command `cmd` (see [`tab_command`]) to completion, bounded by
/// [`END_TIMEOUT`] rather than [`PROBE_TIMEOUT`]: it runs once, on its own thread, holding no pool
/// slot, and a graceful teardown (an agent saving state) may legitimately take longer than a probe.
/// warden has no response to a failed end, so a failure is logged, with the last line the command
/// wrote to stderr: a non-zero exit, a signal, or a timeout (the session is left half torn down).
pub fn run_end(cmd: &str, dir: &Path, title: &str) {
    // A file, never a pipe: a pipe nobody reads until the exit fills and stalls the command.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let err_path = std::env::temp_dir().join(format!(
        "warden-end-{}-{}.err",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let stderr = std::fs::File::create(&err_path).map_or_else(|_| Stdio::null(), Stdio::from);
    let outcome = run_bounded_with(cmd, dir, title, END_TIMEOUT, stderr);
    let said = std::fs::read_to_string(&err_path)
        .ok()
        .and_then(|s| {
            s.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .map(str::to_owned)
        })
        .map(|l| format!(": {l}"))
        .unwrap_or_default();
    let _ = std::fs::remove_file(&err_path);
    match outcome {
        Outcome::TimedOut => {
            log::warn!("{cmd:?} in {dir:?} still running after {END_TIMEOUT:?}; killed{said}")
        }
        Outcome::Exited(Some(0)) | Outcome::SpawnFailed => {}
        Outcome::Exited(Some(code)) => log::warn!("{cmd:?} in {dir:?} exited {code}{said}"),
        Outcome::Exited(None) => log::warn!("{cmd:?} in {dir:?} was ended by a signal{said}"),
    }
}

/// Emit a `warden:session-state` carrying `states` (tab id → `"on"`/`"ghost"`/`"off"`) for one
/// window. The chrome iterates whatever's in `states`, so a partial map (even one entry) updates
/// exactly those dots. Stamped with `label` and filtered by the chrome's `forMe()` (the
/// `emit_to`-leaks footgun, same as `warden:refresh`). No-op on an empty map (nothing to say).
fn emit_states(app: &AppHandle, label: &str, states: serde_json::Map<String, serde_json::Value>) {
    if states.is_empty() {
        return;
    }
    let _ = app.emit_to(
        label,
        "warden:session-state",
        serde_json::json!({ "label": label, "states": states }),
    );
}

/// Emit tab `id` of window `label`'s presence as a single-entry `warden:session-state` (see
/// `emit_states`) to each of its rows ([`tab_rows`]): a pop-out's (`origin`) tab dots its
/// origin's placeholder row too, which no probe of the origin's own covers. Every presence change
/// comes through here, so it also re-syncs Sleep All Projects ([`queue_menu_sync`]).
fn emit_one(app: &AppHandle, label: &str, id: &str, origin: Option<&PopOrigin>, on: Presence) {
    for (label, id) in tab_rows(label, id, origin) {
        let mut states = serde_json::Map::new();
        states.insert(id.to_string(), serde_json::json!(on));
        emit_states(app, label, states);
    }
    queue_menu_sync(app);
}

/// Re-sync the menu item that counts running tabs (`main.rs::sync_sleep_window`) on the main
/// thread, once for however many dots change before it runs.
fn queue_menu_sync(app: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static QUEUED: AtomicBool = AtomicBool::new(false);
    if QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    let main = app.clone();
    let queued = app.run_on_main_thread(move || {
        QUEUED.store(false, Ordering::Release);
        crate::sync_sleep_window(&main);
    });
    if queued.is_err() {
        QUEUED.store(false, Ordering::Release);
    }
}

/// Record tab `id` of window `label`'s presence under each of its rows (see [`emit_one`]).
fn record_one(
    state: &ManagerState,
    label: &str,
    id: &str,
    origin: Option<&PopOrigin>,
    on: Presence,
) {
    let mut m = state.lock();
    for (label, id) in tab_rows(label, id, origin) {
        m.presence_cache.record_one(label, id, on);
    }
}

/// Window `label`'s pop-out origin, if it is a pop-out.
fn origin_of(state: &ManagerState, label: &str) -> Option<PopOrigin> {
    state.lock().windows.get(label)?.origin.clone()
}

/// Set one tab's presence from a source other than its probe (a Rex tab's sessions): recorded in
/// the `PresenceCache` and emitted only when it changed, exactly as [`observe`] does for a probe
/// result.
pub fn set_presence(app: &AppHandle, label: &str, tab_id: &str, p: Presence) {
    let Some(state) = app.try_state::<ManagerState>() else {
        return;
    };
    let prev = state.lock().presence_cache.snapshot(label);
    let origin = origin_of(&state, label);
    let origin = origin.as_ref();
    observe(
        &prev,
        tab_id,
        p,
        |id, on| record_one(&state, label, id, origin, on),
        |id, on| emit_one(app, label, id, origin, on),
    );
}

/// Replay a window's last-known presence (`id → state`) to its chrome as one batched
/// `warden:session-state`. Called by `probe_now` the moment the chrome's listener is ready, so
/// state a pre-listener probe pass emitted-and-lost (with `prev` now populated, no live pass
/// re-emits it) is still delivered — otherwise those dots stay stuck at their hollow build-time
/// state. See `PresenceCache::snapshot`.
pub fn emit_presence_snapshot(app: &AppHandle, label: &str, states: &BTreeMap<String, Presence>) {
    let map = states
        .iter()
        .map(|(id, on)| (id.clone(), serde_json::json!(on)))
        .collect();
    emit_states(app, label, map);
}

/// Reorder `work` so the bumped tab `priority` is probed **first**. A trigger that acts on one tab
/// (kill/start/activate) carries that tab's id through the bump; probing it first means its dot lands
/// in the sweep's first concurrency wave regardless of where it sits in the list — so a killed tab
/// deep in a wide `[[window.root]]` clears in ~one probe, not after its whole batch. No-op when
/// `priority` is `None` or names a tab not in the work-list. Relative order of the other tabs is
/// preserved (a rotate of the `[0..=i]` prefix), so a whole-window bump (no priority) leaves the
/// natural list order untouched.
fn order_work(work: &mut [ProbeWork], priority: Option<&str>) {
    if let Some(pid) = priority {
        if let Some(i) = work.iter().position(|(id, ..)| id == pid) {
            work[..=i].rotate_right(1);
        }
    }
}

/// Run every work-item's probe **concurrently** (bounded by `concurrency`), calling `emit(id, on)`
/// the moment each probe returns and collecting the full `id → Presence` map. Workers pull from a
/// shared cursor, so the sweep's wall-clock is ~`ceil(n/concurrency)` probe times, not the sum.
/// `order_work` runs first, so the just-bumped tab is at the head of the cursor and is claimed in
/// the first wave. Pure w.r.t. Tauri (takes `probe_fn`/`emit` closures) so it's unit-testable.
fn sweep<P, Emit>(
    mut work: Vec<ProbeWork>,
    priority: Option<&str>,
    concurrency: usize,
    probe_fn: P,
    emit: Emit,
) -> BTreeMap<String, Presence>
where
    P: Fn(&str, &Path, &str) -> Presence + Sync,
    Emit: Fn(&str, Presence) + Sync,
{
    order_work(&mut work, priority);
    if work.is_empty() {
        return BTreeMap::new();
    }
    let n = concurrency.max(1).min(work.len());
    let cursor = Mutex::new(work.into_iter());
    let result = Mutex::new(BTreeMap::new());
    thread::scope(|scope| {
        for _ in 0..n {
            scope.spawn(|| {
                // Worker (and the probe children it spawns, via QoS inheritance) run at utility
                // QoS so the fork storm yields to libghostty's render thread. See
                // set_utility_qos. Must stay first — a child spawned before this would not inherit.
                set_utility_qos();
                loop {
                    // Claim the next item and release the cursor lock BEFORE probing — never hold it
                    // across the (slow) probe, or the pool serializes on it.
                    let next = cursor.lock().unwrap().next();
                    let Some((id, dir, title, probe)) = next else {
                        break;
                    };
                    let on = probe_fn(&probe, &dir, &title);
                    // Hand this result to the caller's observer the instant its own probe finishes
                    // (it records it, then emits only if it changed), then keep it for the settle-diff.
                    emit(&id, on);
                    result.lock().unwrap().insert(id, on);
                }
            });
        }
    });
    result.into_inner().unwrap()
}

/// Probe one window's tabs **concurrently** (bounded by [`MAX_PROBE_CONCURRENCY`]) and emit
/// `warden:session-state` **per tab, the moment each probe returns** (and only when it changed vs
/// `prev` — the previous pass's result), returning the full per-tab result map for the scheduler's
/// settle-diff. Snapshots the work-list under the manager lock, then releases it BEFORE running the
/// (slow) probes — never hold the mutex across `sh -c`. Returns an empty map for an unknown/closed
/// label or a window with no probe-enabled tabs (the caller settles that to Idle/Slow trivially).
///
/// `priority` is the just-bumped tab (kill/start/activate), probed first so its dot lands in the
/// first wave. Concurrency + per-tab emit together make a killed/started tab's dot update within
/// ~one probe (~0.1s) even in a `[[window.root]]` over a large tree — the pass costs
/// ~`ceil(tabs / concurrency)` probe times, not O(tabs).
/// The `changed`-only guard keeps a settled window's pass silent instead of re-emitting all N states.
pub(crate) fn probe_window(
    app: &AppHandle,
    label: &str,
    prev: &BTreeMap<String, Presence>,
    priority: Option<&str>,
) -> BTreeMap<String, Presence> {
    let Some(state) = app.try_state::<ManagerState>() else {
        return BTreeMap::new();
    };
    // (label, Vec<(id, dir, title, probe)>) — lock held only for the snapshot.
    let work: Vec<ProbeWork> = {
        let m = state.lock();
        m.probe_targets(Some(label))
            .into_iter()
            .flat_map(|(_lbl, tabs)| tabs)
            .collect()
    };
    let origin = origin_of(&state, label);
    let origin = origin.as_ref();
    sweep(
        work,
        priority,
        MAX_PROBE_CONCURRENCY,
        run_probe,
        |id, on| {
            observe(
                prev,
                id,
                on,
                |id, on: Presence| record_one(&state, label, id, origin, on),
                |id, on| emit_one(app, label, id, origin, on),
            )
        },
    )
}

/// One tab's post-probe bookkeeping: **record first, emit second** — and emit only when the state
/// actually changed, so a settled window's pass stays silent.
///
/// The order is load-bearing, not incidental. A freshly-built webview isn't listening for
/// `warden:session-state` yet, so an emit issued before the chrome's listener registers is simply
/// dropped; the only thing that heals it is `probe_now`'s handshake replay of the PresenceCache
/// (which the chrome triggers the moment its listener IS ready). Recording each result *before* its
/// emit means any dropped emit is already in the cache the replay reads — whereas persisting the
/// whole pass at the END of the sweep leaves a window in which the early tabs' emits are dropped
/// AND the cache the replay reads is still empty. Those dots then stay dark for the life of the
/// process: `prev` already holds the value, so the changed-only guard means no later pass ever
/// re-emits it. A wide `[[window.root]]` makes the first sweep long enough to straddle the
/// handshake, and only tabs that probed *present* look wrong (a dropped `false` leaves a hollow dot, which is what an
/// absent session should look like anyway).
fn observe(
    prev: &BTreeMap<String, Presence>,
    id: &str,
    on: Presence,
    record: impl Fn(&str, Presence),
    emit: impl Fn(&str, Presence),
) {
    record(id, on);
    if presence_changed(prev, id, on) {
        emit(id, on);
    }
}

/// A fast-burst request for one window. `tab` names the tab that triggered it (kill/start/activate)
/// so the scheduler probes that tab first; `None` is a whole-window bump (hot-reload/rescan/focus).
/// `want`, when set on a tab-bump, arms a directional await so the burst holds until that tab's
/// expected transition ([`Await`]) lands.
struct Bump {
    label: String,
    tab: Option<String>,
    want: Option<Await>,
}

/// Scheduler bump channel sender, set once by `run_scheduler` at startup. Commands/events call
/// `bump`/`bump_tab`/`bump_all` to push a window into a fast burst. A `OnceLock` (never re-set) so
/// the sender lives for the whole process — the receiver end never disconnects.
static BUMP_TX: OnceLock<Sender<Bump>> = OnceLock::new();

/// Install the bump sender (idempotent-ish: only the first call wins). Called by `run_scheduler`.
fn install_bump_tx(tx: Sender<Bump>) {
    let _ = BUMP_TX.set(tx);
}

/// Enqueue a fast-burst request for one window by label. No-op if the scheduler isn't installed
/// (unit tests, teardown) or the receiver is gone. Use `bump_tab` when a single tab triggered it.
pub fn bump(label: &str) {
    send_bump(label, None, None);
}

/// Like `bump`, but names the tab that triggered the burst so the scheduler probes it first — its
/// dot then updates within the first concurrency wave regardless of its list position. Used for a
/// tab-specific trigger with **no** definite expected transition (a warm tab-switch / focus).
pub fn bump_tab(label: &str, tab: &str) {
    send_bump(label, Some(tab.to_string()), None);
}

/// Like `bump_tab`, but also arms a **directional await** so the burst holds Fast until the tab's
/// expected transition lands (bounded by [`CAP`]), instead of settling on the pre-transition state.
/// Without it, an async transition slower than the ~[`AGREE_TARGET`]×[`FAST`] settle window drops
/// the window to the slow poll first.
pub fn bump_tab_await(label: &str, tab: &str, want: Await) {
    send_bump(label, Some(tab.to_string()), Some(want));
}

fn send_bump(label: &str, tab: Option<String>, want: Option<Await>) {
    if let Some(tx) = BUMP_TX.get() {
        let _ = tx.send(Bump {
            label: label.to_string(),
            tab,
            want,
        });
    }
}

/// Bump every currently-live window — used by hot-reload/rescan, which can change multiple windows.
pub fn bump_all(app: &AppHandle) {
    let Some(state) = app.try_state::<ManagerState>() else {
        return;
    };
    let labels: Vec<String> = {
        let m = state.lock();
        m.probe_targets(None).into_iter().map(|(l, _)| l).collect()
    };
    for l in labels {
        bump(&l);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(target_os = "macos")]
    #[test]
    fn set_utility_qos_demotes_calling_thread() {
        set_utility_qos();
        let mut class = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
        let mut prio: std::os::raw::c_int = 0;
        // SAFETY: reads the calling thread's QoS via libpthread; both out-params are stack-owned.
        unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut prio) };
        assert_eq!(class as u32, libc::qos_class_t::QOS_CLASS_UTILITY as u32);
    }

    #[test]
    fn substitute_rewrites_tokens_to_quoted_env_refs_per_quoting_context() {
        assert_eq!(
            substitute("x {title} {dir} y"),
            r#"x "${WARDEN_TITLE}" "${WARDEN_DIR}" y"#
        );
        assert_eq!(substitute(r#"x "a {dir}" y"#), r#"x "a ${WARDEN_DIR}" y"#);
        assert_eq!(substitute("x '{dir}' y"), r#"x ''"${WARDEN_DIR}"'' y"#);
        // An escaped quote mark doesn't open a quoting context.
        assert_eq!(substitute(r#"x \" {dir}"#), r#"x \" "${WARDEN_DIR}""#);
    }

    #[test]
    fn substitute_quotes_tokens_inside_a_command_substitution_as_unquoted() {
        assert_eq!(substitute(r#""$(f {dir})""#), r#""$(f "${WARDEN_DIR}")""#);
        assert_eq!(substitute(r#""`f {dir}`""#), r#""`f "${WARDEN_DIR}"`""#);
        // A paren inside the substitution doesn't close it; its `)` returns to the `"…"`.
        assert_eq!(
            substitute(r#""$(f (g) {dir}) {title}""#),
            r#""$(f (g) "${WARDEN_DIR}") ${WARDEN_TITLE}""#
        );
        assert_eq!(substitute(r#"'$(x) {dir}'"#), r#"'$(x) '"${WARDEN_DIR}"''"#);
    }

    #[test]
    fn substituted_values_survive_a_command_substitution_whole() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("My Project");
        std::fs::create_dir(&spaced).unwrap();
        let out = tab_command(r#"test "$(printf %s {dir})" = "$PWD""#, &spaced, "t")
            .status()
            .unwrap();
        assert!(out.success());
    }

    #[test]
    fn substitute_leaves_unknown_text_verbatim() {
        assert_eq!(
            substitute("check-session --name proj"),
            "check-session --name proj"
        );
    }

    /// A folder name a `[[window.root]]` could discover: every `sh` metacharacter that matters.
    const HOSTILE: &str = "a b;c'd\"e$(touch pwned)`touch pwned2`$HOME*";

    /// Run `printf %s <form>` as a probe for tab `dir`/`title`, returning what the command saw.
    fn printed(form: &str, dir: &Path, title: &str) -> String {
        let out = dir.parent().unwrap().join("out");
        let cmd = format!("printf %s {form} > '{}'", out.display());
        assert_eq!(run_probe(&cmd, dir, title), Presence::Present, "{form}");
        std::fs::read_to_string(out).unwrap()
    }

    #[test]
    fn hostile_dir_and_title_reach_the_command_as_exact_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(HOSTILE);
        std::fs::create_dir(&dir).unwrap();
        let sentinel = tmp.path().join("sentinel");
        let title = format!("{HOSTILE}$(touch '{}')", sentinel.display());
        let dir_s = dir.to_string_lossy();

        assert_eq!(printed("{dir}", &dir, &title), dir_s);
        assert_eq!(printed("\"{dir}\"", &dir, &title), dir_s);
        assert_eq!(printed("'{dir}'", &dir, &title), dir_s);
        assert_eq!(printed("\"<{title}>\"", &dir, &title), format!("<{title}>"));
        assert_eq!(printed("{title}", &dir, &title), title);

        for created in [
            sentinel,
            dir.join("pwned"),
            dir.join("pwned2"),
            tmp.path().join("pwned"),
        ] {
            assert!(!created.exists(), "{} was created", created.display());
        }
    }

    #[test]
    fn run_probe_true_for_exit_zero() {
        assert_eq!(
            run_probe("true", &PathBuf::from("/tmp"), "t"),
            Presence::Present
        );
        assert_eq!(
            run_probe("exit 0", &PathBuf::from("/tmp"), "t"),
            Presence::Present
        );
    }

    #[test]
    fn run_probe_false_for_nonzero_exit() {
        // exit 3 is the dedicated recoverable code (see `presence_maps_exit_codes_to_three_states`)
        // — this test covers the plain "nothing at all" case, any other nonzero exit.
        assert_eq!(
            run_probe("false", &PathBuf::from("/tmp"), "t"),
            Presence::Absent
        );
        assert_eq!(
            run_probe("exit 1", &PathBuf::from("/tmp"), "t"),
            Presence::Absent
        );
    }

    #[test]
    fn run_probe_runs_in_dir() {
        // `test "$(basename "$PWD")" = tmp` exits 0 only if cwd is /tmp.
        assert_eq!(
            run_probe(
                "test \"$(basename \"$PWD\")\" = tmp",
                &PathBuf::from("/tmp"),
                "t"
            ),
            Presence::Present
        );
    }

    #[test]
    fn run_probe_gives_the_child_the_configured_dir_as_pwd() {
        // The probe's `$PWD` must be the dir string warden was configured with — the same one the
        // tab's shell gets — not the physical `getcwd()`. A probe keyed on `$PWD` (amux shards its
        // tmux sockets on `cksum "$PWD"`) misses its own session otherwise. Reproduced with a
        // symlink; a case-insensitive volume produces the identical divergence.
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let cmd = format!("test \"$PWD\" = {}", link.display());
        assert_eq!(run_probe(&cmd, &link, "t"), Presence::Present);
    }

    #[test]
    fn run_probe_false_for_spawn_failure() {
        // A cwd that can't exist means `sh` itself can't be spawned there → exec failure, not a
        // clean non-zero exit. Treated as absent (and logged), never a hang.
        assert_eq!(
            run_probe("true", &PathBuf::from("/no/such/dir/xyzzy"), "t"),
            Presence::Absent
        );
    }

    #[test]
    fn run_end_outlives_the_probe_deadline() {
        // A kill/suspend slower than PROBE_TIMEOUT (a graceful agent shutdown) runs to completion.
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("done");
        let secs = PROBE_TIMEOUT.as_secs() + 1;
        run_end(
            &format!("sleep {secs}; touch '{}'", marker.display()),
            tmp.path(),
            "t",
        );
        assert!(
            marker.exists(),
            "the end command was cut off at PROBE_TIMEOUT"
        );
    }

    #[test]
    fn run_probe_times_out_wedged_command_and_its_children() {
        // A probe that would block far past the deadline is killed and reported absent, bounded by
        // PROBE_TIMEOUT rather than the sleep duration — and the grandchild it is wedged in dies
        // with it rather than being orphaned.
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("pid");
        let cmd = format!("sleep 60 & echo $! > '{}'; wait", pidfile.display());
        let start = Instant::now();
        assert_eq!(run_probe(&cmd, tmp.path(), "t"), Presence::Absent);
        assert!(
            start.elapsed() < PROBE_TIMEOUT + Duration::from_secs(2),
            "probe should return around the timeout, not wait out the sleep"
        );
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The orphan is reaped by launchd asynchronously; give it a moment to disappear.
        let gone = (0..40).any(|_| {
            // SAFETY: signal 0 only checks for existence.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if alive {
                std::thread::sleep(Duration::from_millis(25));
            }
            !alive
        });
        assert!(gone, "the probe's grandchild {pid} outlived its timeout");
    }

    #[test]
    fn advance_settles_after_agree_target_unchanged_passes() {
        // Two agreeing passes are not enough; the third (agree reaches AGREE_TARGET) settles.
        let (a1, c1) = advance(false, 0, Duration::from_millis(400), 5, false);
        assert_eq!(a1, 1);
        assert!(matches!(c1, Cadence::Fast));
        let (a2, c2) = advance(false, a1, Duration::from_millis(800), 5, false);
        assert_eq!(a2, 2);
        assert!(matches!(c2, Cadence::Fast));
        let (a3, c3) = advance(false, a2, Duration::from_millis(1200), 5, false);
        assert_eq!(a3, 3);
        assert!(matches!(c3, Cadence::Slow(d) if d == Duration::from_secs(5)));
    }

    #[test]
    fn advance_change_resets_agreement_and_stays_fast() {
        let (a, c) = advance(true, 2, Duration::from_millis(1200), 5, false);
        assert_eq!(a, 0);
        assert!(matches!(c, Cadence::Fast));
    }

    #[test]
    fn advance_settled_with_zero_slow_goes_idle() {
        // probe_interval == 0 → event-driven only: after settling, Idle (no steady poll).
        let (_, c) = advance(
            false,
            AGREE_TARGET - 1,
            Duration::from_millis(1200),
            0,
            false,
        );
        assert!(matches!(c, Cadence::Idle));
    }

    #[test]
    fn advance_caps_a_flapping_signal_to_slow() {
        // Never agrees (changed every pass) but the burst exceeded CAP → drop out of Fast anyway.
        let (a, c) = advance(true, 0, CAP + Duration::from_secs(1), 5, false);
        assert_eq!(a, 0);
        assert!(matches!(c, Cadence::Slow(d) if d == Duration::from_secs(5)));
    }

    #[test]
    fn advance_cap_with_zero_slow_goes_idle() {
        let (_, c) = advance(true, 0, CAP + Duration::from_secs(1), 0, false);
        assert!(matches!(c, Cadence::Idle));
    }

    #[test]
    fn advance_awaiting_pending_refuses_to_settle_on_the_old_state() {
        // The core fix: while an armed tab-bump's transition is pending, three "still the old
        // state" (unchanged) passes must NOT settle the burst — it stays Fast, agreement reset,
        // so the async kill/start transition can't be missed and stranded on the slow poll.
        for agree in [0, 1, 2, AGREE_TARGET, 99] {
            let (a, c) = advance(false, agree, Duration::from_millis(1200), 5, true);
            assert_eq!(a, 0, "agreement is reset while awaiting");
            assert!(
                matches!(c, Cadence::Fast),
                "an awaiting window stays Fast even after AGREE_TARGET unchanged passes"
            );
        }
    }

    #[test]
    fn advance_cap_wins_over_a_stuck_await() {
        // A transition that never arrives (failed kill / a session that never comes up) must still
        // drop to the slow floor at CAP rather than burst Fast forever.
        let (_, c) = advance(false, 0, CAP + Duration::from_secs(1), 5, true);
        assert!(matches!(c, Cadence::Slow(d) if d == Duration::from_secs(5)));
        let (_, c0) = advance(false, 0, CAP, 0, true);
        assert!(
            matches!(c0, Cadence::Idle),
            "capped await with slow==0 → Idle"
        );
    }

    #[test]
    fn await_pending_is_directional_and_self_satisfying() {
        // Up (start / cold-activate): pending until the session is actually Present.
        assert!(
            await_pending(Presence::Absent, Await::Up),
            "no session yet → keep waiting"
        );
        assert!(
            await_pending(Presence::Recoverable, Await::Up),
            "a ghost is not the live session a start awaits → keep waiting"
        );
        assert!(
            !await_pending(Presence::Present, Await::Up),
            "session up → satisfied (so a warm tab-switch never bursts to CAP)"
        );
        // Down (suspend): pending only while the session is still Present.
        assert!(
            await_pending(Presence::Present, Await::Down),
            "still live → keep waiting for teardown"
        );
        assert!(
            !await_pending(Presence::Recoverable, Await::Down),
            "suspended to a ghost → satisfied"
        );
        assert!(
            !await_pending(Presence::Absent, Await::Down),
            "gone → satisfied"
        );
        // Gone (destroy): pending until nothing is left — a ghost included.
        assert!(
            await_pending(Presence::Present, Await::Gone),
            "still live → keep waiting for teardown"
        );
        assert!(
            await_pending(Presence::Recoverable, Await::Gone),
            "☠ on a ghost discards it → keep waiting until the ghost clears"
        );
        assert!(
            !await_pending(Presence::Absent, Await::Gone),
            "gone → satisfied (a kill of an already-dead session disarms at once)"
        );
    }

    #[test]
    fn presence_maps_exit_codes_to_three_states() {
        let dir = std::path::Path::new("/tmp");
        assert_eq!(
            run_probe("exit 0", dir, "t"),
            Presence::Present,
            "exit 0 ⇒ live session"
        );
        assert_eq!(
            run_probe("exit 3", dir, "t"),
            Presence::Recoverable,
            "exit 3 ⇒ recoverable"
        );
        assert_eq!(
            run_probe("exit 1", dir, "t"),
            Presence::Absent,
            "exit 1 ⇒ nothing"
        );
        assert_eq!(
            run_probe("exit 2", dir, "t"),
            Presence::Absent,
            "unknown non-zero ⇒ absent"
        );
        assert_eq!(
            run_probe("exit 7", dir, "t"),
            Presence::Absent,
            "unknown non-zero ⇒ absent"
        );
    }

    #[test]
    fn a_broken_probe_is_absent_not_recoverable() {
        // Load-bearing safety direction: a misconfigured probe must never ghost every tab.
        let dir = std::path::Path::new("/tmp");
        assert_eq!(
            run_probe("/nonexistent/binary/xyzzy", dir, "t"),
            Presence::Absent,
            "a command that cannot run is absent, never recoverable"
        );
    }

    #[test]
    fn presence_wire_values_match_chrome_core() {
        assert_eq!(serde_json::json!(Presence::Present), "on");
        assert_eq!(serde_json::json!(Presence::Recoverable), "ghost");
        assert_eq!(serde_json::json!(Presence::Absent), "off");
    }

    #[test]
    fn presence_changed_detects_every_transition_including_ghost() {
        let mut prev = BTreeMap::new();
        prev.insert("a".to_string(), Presence::Present);
        prev.insert("b".to_string(), Presence::Absent);
        prev.insert("g".to_string(), Presence::Recoverable);

        // Unchanged ⇒ silent (a settled window's pass emits nothing).
        assert!(!presence_changed(&prev, "a", Presence::Present));
        assert!(!presence_changed(&prev, "g", Presence::Recoverable));

        // The ghost transitions must emit, or the dot latches.
        assert!(
            presence_changed(&prev, "b", Presence::Recoverable),
            "absent→recoverable (a crash just became restorable) must emit"
        );
        assert!(
            presence_changed(&prev, "g", Presence::Absent),
            "recoverable→absent (the offer burned) must emit"
        );
        assert!(
            presence_changed(&prev, "g", Presence::Present),
            "recoverable→present (the restore landed) must emit"
        );
        assert!(
            presence_changed(&prev, "a", Presence::Recoverable),
            "present→recoverable (the session crashed) must emit"
        );

        // First sight ⇒ changed, so the first pass populates every dot.
        assert!(presence_changed(&prev, "c", Presence::Absent));
    }

    #[test]
    fn bump_before_install_is_a_noop() {
        // bump()/bump_tab() must never panic when no scheduler is installed (e.g. a command fires
        // during teardown).
        bump("nonexistent-window"); // no scheduler in a unit-test process → silent no-op
        bump_tab("nonexistent-window", "some-tab");
    }

    // Each tab's probe command is set to its own id, so a `probe_fn` can key on it.
    fn work(ids: &[&str]) -> Vec<ProbeWork> {
        ids.iter()
            .map(|s| {
                (
                    s.to_string(),
                    PathBuf::from("/tmp"),
                    s.to_string(),
                    s.to_string(),
                )
            })
            .collect()
    }

    fn ids_of(w: &[ProbeWork]) -> Vec<String> {
        w.iter().map(|(id, ..)| id.clone()).collect()
    }

    #[test]
    fn order_work_moves_priority_to_front_preserving_rest() {
        let mut w = work(&["a", "b", "c", "d"]);
        order_work(&mut w, Some("c"));
        assert_eq!(ids_of(&w), ["c", "a", "b", "d"]); // c to front, rest keep relative order
    }

    #[test]
    fn order_work_noop_for_absent_or_none_priority() {
        let mut w = work(&["a", "b", "c"]);
        order_work(&mut w, Some("zz")); // not in the list → unchanged
        assert_eq!(ids_of(&w), ["a", "b", "c"]);
        order_work(&mut w, None); // whole-window bump → natural order
        assert_eq!(ids_of(&w), ["a", "b", "c"]);
        order_work(&mut w, Some("a")); // already first → unchanged
        assert_eq!(ids_of(&w), ["a", "b", "c"]);
    }

    #[test]
    fn sweep_returns_full_map_and_emits_every_tab_with_its_result() {
        let emitted = Mutex::new(Vec::new());
        // probe cmd == id (see `work`), so present iff the id contains 'y'.
        let map = sweep(
            work(&["y1", "n1", "y2"]),
            None,
            4,
            |cmd: &str, _dir: &Path, _title: &str| {
                if cmd.contains('y') {
                    Presence::Present
                } else {
                    Presence::Absent
                }
            },
            |id, on| emitted.lock().unwrap().push((id.to_string(), on)),
        );
        assert_eq!(map.get("y1"), Some(&Presence::Present));
        assert_eq!(map.get("n1"), Some(&Presence::Absent));
        assert_eq!(map.get("y2"), Some(&Presence::Present));
        let mut e = emitted.lock().unwrap().clone();
        e.sort();
        assert_eq!(
            e,
            vec![
                ("n1".to_string(), Presence::Absent),
                ("y1".to_string(), Presence::Present),
                ("y2".to_string(), Presence::Present),
            ]
        );
    }

    #[test]
    fn sweep_bounds_concurrency_and_probes_all() {
        use std::sync::atomic::AtomicUsize;
        let live = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let emitted = Mutex::new(Vec::<String>::new());
        let ids: Vec<String> = (0..20).map(|i| format!("t{i}")).collect();
        let items = work(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        let map = sweep(
            items,
            None,
            4, // cap
            |_cmd, _dir, _title| {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(15)); // force overlap
                live.fetch_sub(1, Ordering::SeqCst);
                Presence::Present
            },
            |id, _on| emitted.lock().unwrap().push(id.to_string()),
        );
        assert_eq!(map.len(), 20, "every tab probed");
        assert!(map.values().all(|&v| v == Presence::Present));
        assert_eq!(emitted.lock().unwrap().len(), 20, "every tab emitted");
        let peak = peak.load(Ordering::SeqCst);
        assert!(
            peak > 1,
            "probes should actually run concurrently (peak {peak})"
        );
        assert!(
            peak <= 4,
            "concurrency must not exceed the cap (peak {peak})"
        );
    }

    #[test]
    fn observe_records_before_it_emits() {
        // A probe result must be in the cache before
        // the emit that a not-yet-registered listener may drop, because probe_now's replay reads
        // that cache at exactly the moment the listener comes up.
        let log = Mutex::new(Vec::new());
        observe(
            &BTreeMap::new(),
            "t0",
            Presence::Present,
            |id, on| log.lock().unwrap().push(format!("record {id}={on:?}")),
            |id, on| log.lock().unwrap().push(format!("emit {id}={on:?}")),
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "record t0=Present".to_string(),
                "emit t0=Present".to_string()
            ],
            "record must precede emit"
        );
    }

    #[test]
    fn observe_records_an_unchanged_result_but_stays_silent() {
        // A settled pass emits nothing — but must still keep the cache current, since the cache is
        // what a (re)opened window and the handshake replay paint from.
        let mut prev = BTreeMap::new();
        prev.insert("t0".to_string(), Presence::Present);
        let recorded = Mutex::new(Vec::new());
        let emitted = Mutex::new(Vec::new());
        observe(
            &prev,
            "t0",
            Presence::Present,
            |id, on| recorded.lock().unwrap().push((id.to_string(), on)),
            |id, on| emitted.lock().unwrap().push((id.to_string(), on)),
        );
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![("t0".to_string(), Presence::Present)]
        );
        assert!(
            emitted.lock().unwrap().is_empty(),
            "unchanged → no re-emit (a settled window's pass is silent)"
        );
    }

    #[test]
    fn sweep_probes_priority_tab_first() {
        // concurrency 1 makes claim-order == probe-order, so recording the first-probed cmd (== id)
        // proves the priority tab led despite sitting 4th in the list.
        use std::sync::atomic::AtomicUsize;
        let seq = AtomicUsize::new(0);
        let first = Mutex::new(None);
        let _ = sweep(
            work(&["a", "b", "c", "d", "e"]),
            Some("d"),
            1,
            |cmd, _dir, _title| {
                if seq.fetch_add(1, Ordering::SeqCst) == 0 {
                    *first.lock().unwrap() = Some(cmd.to_string());
                }
                Presence::Present
            },
            |_id, _on| {},
        );
        assert_eq!(first.lock().unwrap().as_deref(), Some("d"));
    }

    // Perf bench (not a correctness test) — run via `just bench`. Measures whether demoting the
    // probe sweep's child processes to utility QoS keeps a high-priority "render" thread from
    // being starved by the fork storm. A/B: baseline forks the burst from a default-QoS thread;
    // treatment routes the identical burst through the real `sweep` (workers demoted in Task 4).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "perf bench; run via `just bench`"]
    fn probe_qos_bench() {
        // A child that burns a fixed slice of CPU (~an absent-path amux --probe), returning Absent.
        fn burn_child(_cmd: &str, _dir: &Path, _title: &str) -> Presence {
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg("i=0; while [ $i -lt 4000000 ]; do i=$((i+1)); done")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            Presence::Absent
        }
        // Time a fixed, UN-FOLDABLE CPU workload on `n_render` USER_INTERACTIVE "render" threads
        // (one per core, so cores are genuinely contended and QoS routing actually matters) while
        // `burst` runs; return the SLOWEST render thread's elapsed — the worst-case frame stall.
        // The per-thread loop MUST be a real dependency chain black_box'd EACH step: a plain
        // `acc += i` loop folds to closed-form O(1) under -O and then the A/B measures nothing.
        fn render_time_under(n_render: usize, burst: impl FnOnce() + Send) -> Duration {
            thread::scope(|s| {
                let handles: Vec<_> = (0..n_render)
                    .map(|_| {
                        s.spawn(|| {
                            // SAFETY: set this thread to the render path's interactive QoS.
                            unsafe {
                                libc::pthread_set_qos_class_self_np(
                                    libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                                    0,
                                )
                            };
                            let start = Instant::now();
                            let mut acc = 1u64;
                            for _ in 0..120_000_000u64 {
                                // black_box the running value each step so LLVM cannot fold the
                                // serial dependency chain to a closed form — keeps it a real,
                                // sustained CPU workload sensitive to being descheduled.
                                acc = std::hint::black_box(
                                    acc.wrapping_mul(6364136223846793005)
                                        .wrapping_add(1442695040888963407),
                                );
                            }
                            std::hint::black_box(acc);
                            start.elapsed()
                        })
                    })
                    .collect();
                burst();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .max()
                    .unwrap()
            })
        }
        let n_render = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(8);
        let n = MAX_PROBE_CONCURRENCY;
        let work: Vec<ProbeWork> = (0..3 * n)
            .map(|i| {
                (
                    format!("t{i}"),
                    PathBuf::from("/tmp"),
                    format!("t{i}"),
                    "x".to_string(),
                )
            })
            .collect();
        // Baseline: fork the burst from normal (default-QoS) threads — no demotion.
        let base = render_time_under(n_render, || {
            thread::scope(|s| {
                for _ in 0..n {
                    s.spawn(|| {
                        for _ in 0..3 {
                            burn_child("x", Path::new("/tmp"), "t");
                        }
                    });
                }
            });
        });
        // Treatment: identical burst through the real sweep (workers demoted to utility QoS).
        let treat = render_time_under(n_render, || {
            let _ = sweep(work.clone(), None, n, burn_child, |_, _| {});
        });
        eprintln!("render under DEFAULT-qos burst: {base:?}");
        eprintln!("render under UTILITY-qos burst: {treat:?}");
        eprintln!(
            "(treatment should be <= baseline — the demoted burst yields P-cores to rendering)"
        );
    }
}
