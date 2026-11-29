---
type: reference
links:
  - rel: part-of
    to: CLAUDE.md
    note: CLAUDE.md points here as the full config schema reference
---

# Config schema & resolution

The full reference for warden's config file — every key, the cascade rules, and the
validation semantics. Read this before working on config parsing/resolution
(`warden-config`) or anything that consumes the resolved model. CLAUDE.md carries only a
summary and points here; the probe **scheduler** internals live in `docs/probing.md`, and
the config-adjacent traps (tab identity, format-on-save, the probe/kill exec environment)
are in CLAUDE.md's *Conventions & footguns*.

Config file: `~/.config/warden/config.toml` (override with `WARDEN_CONFIG`).

```toml
shell = "fish -l"                      # optional; global default shell every tab spawns (default: your login shell, run as login)
cmd   = "claude"                       # optional; global default startup command run inside the shell
format_on_save = true                  # optional; default false — rewrite this file tidy on each clean hot-reload
tab_digit_keys = "jump"                # optional; whole-app ⌘1/⌘2 mode: "jump" (default, ⌘1–9 jump)
                                       #   or "cycle" (⌘1 next / ⌘2 prev; jumps shift to ⌘3–9)
density = "comfortable"                # optional; whole-app chrome sizing: "comfortable" (default)
                                       #   or "compact" (proportionally condensed type + spacing)
sidebar_drag = true                    # optional; default true — the sidebar chrome is a window-move
                                       #   drag handle (drag banner/empty list area to move; false = off)
open_tabs_section = false              # optional; default false — pin an "Open" section above the main
                                       #   list mirroring every tab that is open (a live terminal, or one
                                       #   popped out); each mirrored tab keeps its own row as well.
agents_tab = false                     # optional; default false — pin an "All Agents" row listing every
                                       #   awake agent tab across every open window's Rex projects
background_tabs_section = true        # optional; default true — pin a collapsed "Background" section
                                       #   below "Open" mirroring every unloaded tab whose probe reports
                                       #   a restorable session (ghost).
                                       #   Cascades global → window (set it per `[[window]]` to override)
remember_tabs = false                  # optional; default false — a window respawns the tabs it last
                                       #   had loaded and reselects its active tab. Cascades global → window
auto_update = true                     # optional; default true — check for a new release on launch and every 6h;
                                       #   false suppresses the auto-check (Check for Updates… menu still works)
probe = "…"                            # optional; session-presence probe, cascades global→window→tab
                                       # (cyan dot on exit 0; ghost on exit 3 = crashed but restorable)
probe_interval = 5                     # optional; slow-poll floor in seconds once a burst settles (default 5;
                                       #   0 = event-driven only — burst on triggers, then Idle, no steady poll)
kill  = "…"                            # optional; session-kill (☠ destroy) command, cascades global→window→tab; run fire-and-forget on confirm via the cyan dot
suspend = "…"                          # optional; session-suspend (⏻, restorable) command, cascades exactly like kill
resume = "…"                           # optional; program that replaces the first word of an agent's reported resume command, cascades like cmd
server = "…"                           # optional; Rex server hosting the tabs' panes: "local" or a host label; cascades global→window→tab
trusted_link_schemes = ["vscode"]      # optional; global only; custom URL schemes whose links open without
                                       #   confirming; http/https/mailto/file can't be listed (BadLinkScheme)
notify_debug = false                   # optional; default false — trace the notification path to $TMPDIR/warden-notify-dbg.log (per-user temp dir, e.g. /var/folders/…/T/; debug aid, read at launch; see docs/notifications.md)

[split]                                # optional; declare every tab's SECOND pane — cascades global→window→tab
side = "right"                         #   "left" | "right" (default right); where the second pane sits
size = 0.5                             #   the second pane's share of the hole, 0.1–0.9 (default 0.5)
cmd  = ""                              #   typed into the second pane's shell; absent/"" = bare scratch shell
# [[split.pane]]                       #   instead of `cmd`: a column of stacked panes (Rex tabs), top to bottom; ≤ 8
# cmd  = ""                            #     typed into this pane; absent/"" = bare shell
# size = 0.25                          #     its share of the column, 0.05–0.9; unsized panes share the remainder

[[window]]                             # = a native macOS window
title  = "work"                        # required, unique, non-empty; banner + window title
colour = "#0f8a8a"                     # optional; #rgb or #rrggbb; omit → neutral default
width  = 1500                          # optional; initial window width (px; default 1500)
height = 1000                          # optional; initial window height (px; default 1000)
open_on_start = true                   # optional; default true — materialize this window at launch.
                                       #   false = start closed-but-configured (open via the home surface / Window menu)
open_tabs_section = true               # optional; per-window override of the global "Open" section flag
agents_tab = true                      # optional; per-window override of the global "All Agents" row flag
background_tabs_section = false       # optional; per-window override of the global "Background" flag
remember_tabs = true                   # optional; per-window override of the global remember_tabs flag
shell  = "zsh"                         # optional; per-window shell override
cmd    = "claude"                      # optional; per-window startup override
probe  = "…"                           # optional; session-presence probe override for this window
kill   = "…"                           # optional; session-kill command override for this window
suspend = "…"                          # optional; session-suspend command override for this window
resume = "…"                           # optional; resume program override for this window
server = "…"                           # optional; Rex server override for this window's tabs
split  = false                         # optional; a whole `[window.split]` table, or false to opt this window out

  [[window.tab]]                       # = a project terminal (loose/ungrouped → headerless section, first)
  id         = "…"                     # optional; stable identity, needed only to disambiguate two tabs
                                       #   sharing a dir; empty = unset → identity falls back to dir
  title      = "alpha"                 # optional; default = basename(dir); a pure display label — non-empty
                                       #   if set, may repeat window-wide, renamable live
  dir        = "~/Developer/…/alpha"   # required
  shell      = "bash"                  # optional; per-tab shell override
  cmd        = "claude"                # optional; per-tab startup override ("" = opt out → bare shell)
  load_on_open = true                  # optional; default false (spawn at launch + keep running for background work)
  colour     = "#0f8a8a"               # optional; tab-level only, no cascade; the summary block's project colour
                                       #   (default derived from title — warden-app `project_colour.rs`); live on edit
  probe      = "…"                     # optional; session-presence probe override for this tab ("" = opt out)
  kill       = "…"                     # optional; session-kill command override for this tab ("" = opt out)
  suspend    = "…"                     # optional; session-suspend command override for this tab ("" = opt out)
  resume     = "…"                     # optional; resume program override for this tab ("" = opt out)
  server     = "…"                     # optional; Rex server for this tab ("" = opt out → plain tab)
  split      = true                    # optional; a whole `[window.tab.split]` table, `true` = the default split, `false` = opt out

  [[window.group]]                     # = a sidebar section (optional; loose tabs need no group)
  name = "backend"                     # required, non-empty, unique within the window

    [[window.group.tab]]               # same fields as [[window.tab]]; rendered under the group header
    dir = "~/Developer/…/api"

  [[window.root]]                      # = a scanned projects dir; each git repo found becomes a tab
  name  = "Developer"                  # optional; default = basename(dir); shares one uniqueness
                                       #   namespace with group names within the window
  dir   = "~/Developer"                # required
  depth = 6                            # optional; default DEFAULT_ROOT_DEPTH = 6; must be >= 1
  shell = "bash"                       # optional; per-root shell override for discovered projects
  cmd   = "claude"                     # optional; per-root startup override ("" = opt out)
  probe = "…"                          # optional; per-root probe override ("" = opt out)
  kill  = "…"                          # optional; per-root kill override ("" = opt out)
  suspend = "…"                        # optional; per-root suspend override ("" = opt out)
  resume = "…"                         # optional; per-root resume program override ("" = opt out)
  server = "local"                     # optional; must resolve to "local" or unset — a remote root is warned and skipped
  split = false                        # optional; a whole `[window.root.split]` table for discovered projects, or false

  [[window.root.tab]]                  # optional, repeatable; overrides for one discovered project
  dir   = "~/Developer/foo"            # required; matched to a project by normalised dir (`~` expanded)
  cmd   = "…"                          # optional; shell/cmd/probe/kill/suspend/resume/split, like the root's
```

**`shell` and `cmd` cascade global → window → tab; the nearest set level wins.** A missing value at a level inherits from above; `shell` falls back to **your login shell** (`$SHELL`, run as a login shell — detected in `warden-app`/the CLI and injected via `resolve_with`, since the crate stays env-free; `DEFAULT_SHELL` is only the test/last-resort fallback) if unset everywhere; `cmd` is `None` (bare shell) if unset everywhere. An explicitly-empty `cmd = ""` counts as *set* and resets to `None`, so it opts a level out of an inherited command instead of inheriting it (see `cascade()` in `resolve.rs`). `shell = ""` likewise opts a level out, falling back to the login shell rather than inheriting. Resolution collapses the cascade into the flat `Tab.shell: String` + `Tab.startup: Option<String>` — the app never sees the levels.

**`[[window.root]]` introduces a third cascade shape: root → window → global, with no tab level — unless a `[[window.root.tab]]` names the project.** A discovered project has no per-tab config of its own — the root it was found under is the nearest level, so every key that cascades for a tab cascades root→window→global (`""` still opts a level out), just one level shorter. A `[[window.root.tab]]` (`dir` only for identity, no `title`/`id`) adds a nearer level for the project whose normalised dir matches: tab → root → window → global, resolved into `Root.overrides` and applied by `scanner.rs::synthesize_tabs`; the project keeps the root's group, tree placement and `server`. `resolve_tab`, `resolve_root` and `resolve_root_tab` (`resolve.rs`) share one `resolve_cascade`, each passing its nearest levels first. This is unlike `[[window.group]]`, which adds **no** cascade level at all (a grouped tab still cascades tab→window→global) — a root and a group are structurally different: a group merely labels existing tabs, a root *is* the config level for tabs it hasn't seen yet.

**`probe` is a generic session-presence check.** It cascades global → window → tab exactly like `shell`/`cmd` (`""` opts a level out); resolution collapses to `Tab.probe: Option<String>`. warden runs it per tab via `sh -c` with cwd = the tab's dir, on a cadence the per-window scheduler sets (fast bursts on triggers, settling to the `probe_interval`-second floor or Idle — see `docs/probing.md`), expanding `{dir}`/`{title}` to the tab's dir/title as one quoted word (passed out of band in `$WARDEN_DIR`/`$WARDEN_TITLE`, never spliced into the script), and mapping the **exit code** to one of three states: **`0` ⇒ a
session exists** → a cyan dot; **`3` ⇒ no session, but a restorable one** → a **ghost**; **anything
else ⇒ nothing** → a hollow ring. The exit-3 leg is what stops a crashed-but-recoverable dir looking
identical to an empty one. Every non-3 failure collapses to *absent*, deliberately: a probe that
can't spawn, or that wedges past the timeout, must not ghost every tab. A probe that never exits 3
(a hand-rolled `tmux has-session`) simply never ghosts — the vocabulary degrades gracefully. The crate/app stay tmux/amux-agnostic — the command is opaque; the robust shape is a session tool's own probe, e.g. agentmux's `"$HOME/.agentmux/bin/amux" --probe` (exit 0 when the dir's session exists — the agent on tmux's default socket **OR** a lingering frame on the `agentmux-frame` socket). amux owns the session naming + socket layout, so the probe can't drift from it — the inverse of hand-inlining `tmux has-session` legs in warden config, which break silently when amux changes a socket name or its name sanitisation. The frame leg lights the dot when an agent has exited but its frame wrapper is still up — the state `amux --kill` reaps (no separate term check: a frame's scratch terminal never outlives the frame); a plain bare-amux (no frame) only ever has the agent session. Name amux by **absolute path** (a Finder launch's minimal PATH won't find a bare `amux`; see CLAUDE.md's probe-env footgun). Independent of the live/cold dot (a cold tab can have a running session).

agentmux's probe reports the ghost too: `amux --probe` exits **3** when the dir has no live
session but `session_log.sh dropped --pending "$PWD"` is non-empty — i.e. when a plain `amux` launch
here *would* offer you its restore picker. `--pending` is the read-only twin of the `--new` gate the
picker itself uses; amux owns it precisely so warden's config doesn't have to know the ledger exists
(the same reason the probe delegates rather than inlining `tmux has-session` legs). The ghost
therefore means exactly one thing: **a plain launch here would offer a restore**.

**`server` puts a tab's panes in sessions on a Rex server** (`"local"` or a host label). It cascades tab → window → global like `probe`; `""` opts a level out (→ `Tab.server: None`, a plain tab). The value is trimmed, and `local` in any case resolves to `"local"` (`resolve.rs::cascade_server`). A tab's `server` is part of its `TerminalSpec`, so changing it respawns the tab — except a keyless tab whose `dir` starts with `~` or is relative: switching it between local and remote changes its dir key, so it is a remove + add. On a remote tab (`server` set and not `"local"`) `dir` is a path on that server: it is kept verbatim (no `~` expansion) and not checked for existence. A Rex tab's presence dot, ☠ and ⏻ come from Rex, so its `probe`, `kill` and `suspend` are not run (`registry.rs::end_target`). Session behaviour: [`docs/rex.md`](rex.md). `[[window.root]]` discovery scans the local disk, so a root whose resolved `server` is not `"local"` is skipped with the warning `root "<name>": server must be "local" (remote roots aren't discovered yet)`; the unlock is a Rex-side directory listing, which the client does not yet call.

**`resume` names the program an agent tab types when it wakes.** The agent's hook reports a complete resume command (e.g. `claude --resume X`); `resume` replaces only that command's first word and keeps the rest byte-for-byte, so a wrapper launcher (`resume = "my-claude"`) is typed as `my-claude --resume X`. It cascades exactly like `cmd` (root → window → global for roots, tab → window → global for tabs; groups add no level; `""` opts a level out → `Tab.resume: Option<String>`), and unset types the report as-is. `warden_config::apply_resume(program, reported)` does the swap; a blank report comes back unchanged.

**`kill` and `suspend` are the two ways to end a tab's session** — ☠ destroy and ⏻ suspend on the presence dot's confirm row. Each cascades and resolves identically to `probe` (`""` opts a level out → `Tab.kill`/`Tab.suspend: Option<String>`), independently of the other. Clicking the cyan dot arms the row (so does **⌘⇧K**, Tab ▸ Terminate Session…, whose second press confirms ☠; **⌘⇧S** suspends without arming); confirming either action runs that command **fire-and-forget** via `sh -c` (cwd = tab dir; `{dir}`/`{title}` expand exactly as in `probe`, as one quoted word) **and unloads the tab** (same cold state as ⌘W). A tab with only one of the two shows the other disabled on the armed row. `end_session` runs the command then bumps the window so the scheduler fast-bursts; the chrome does **not** optimistically clear the dot — it tracks `warden:session-state` alone, dropping once, with no flicker (see `docs/probing.md` and CLAUDE.md's kill-flicker footgun). A genuinely-failed command leaves the session present, so the dot correctly stays lit. The arm-state lives in the chrome only — no IPC until confirm. The mouse route lives **on** the presence dot, so on a tab without `probe` (no cyan dot) only ⌘⇧S / ⌘⇧K reach them. Both inherit the same probe PATH/env footgun (half-closed by `restore_login_path` — see CLAUDE.md's probe-env footgun): absolute paths stay the robust choice, since warden imports PATH only, not your shell exports. agentmux's pair is `kill = '"$HOME/.agentmux/bin/amux" --kill'` and `suspend = '"$HOME/.agentmux/bin/amux" --suspend'`, mirrors of `amux --probe`: with cwd = the tab dir each tears down the **whole project** — the agent session plus its `-frame`/`-term` sessions — so it reaps exactly what the probe detects. `--kill` ends the agent tabs for good; `--suspend` leaves them recorded as open, so the probe exits 3, the dot ghosts, and activating the tab types `cmd`, whose restore picker brings them back (only a tab that has had a conversation is restorable — an agent never prompted has nothing to resume). (amux itself shells bare `tmux`; same login-PATH resolution.)

A **ghost** arms the same row when the tab has a `kill`: ☠ runs it to discard the restorable
session (`amux --kill` retires the dir's restore offer, so the probe drops to exit 1), and ⏻ is
disabled — nothing is running to suspend. On a cold ghost the dot click arms it; a live ghost's
click is the start below, so ⌘⇧K is its route to ☠.

**`split` declares a tab's second pane, and cascades per key.** Global `[split]`, `[window.split]`, `[window.root.split]`, `[window.tab.split]` — each of `side`, `size` and the column content (`cmd` or `pane`, inherited as one unit) takes the nearest level that sets it, so a tab table that sets only `size` keeps the window's `side` and `cmd`; keys no level sets fall to the defaults (right, `0.5`, bare shell). `split = true` sets nothing and inherits every key; `split = false` opts out, and a nearer `true` re-enables past a farther `false`. Resolution collapses it to `Tab.split: Option<Split>` (`resolve_split_level` + `cascade_split` in `resolve.rs`; `DEFAULT_SPLIT_SIZE`, `SPLIT_SIZE_MIN`/`MAX` are the defaults and the validated band, shared with the chrome's drag clamp). The second pane runs in the tab's own `shell` and `dir`; `split.cmd` is typed into it exactly like `cmd` (absent or `""` = bare shell). `probe`/`kill`/attention/presence stay on the primary. `size` is the **second** pane's share. **`pane` stacks the column** (`[[…split.pane]]`, `RawStackPane { cmd, size }`): a table sets `cmd` **or** `pane`, never both (`SplitCmdAndPanes`); `cmd` is a one-pane stack, so `Split.panes` is never empty. At most `MAX_PANES` (8, `TooManyPanes`); each `size` within `PANE_SIZE_MIN..=PANE_SIZE_MAX` (`BadPaneSize`). Sized panes keep their share and unsized ones split the remainder equally, each at least `PANE_SIZE_MIN` (`PaneSizesOverflow`); an all-sized stack is normalised to sum 1. Only a Rex tab (one with a `server`) keeps the stack — a plain tab resolves to its last pane with a warning (`Split::scratch_startup` is that pane's `cmd`). Panes are created with the Rex session, so a pane edit applies to sessions created afterwards. On hot-reload a `side`/`size` change is a live re-layout (`set_meta`), and so is any pane change on a Rex tab; adding/removing the split opens/closes the second pane beside the running primary (`split_tabs`/`unsplit_tabs`); changing a plain tab's `cmd` respawns the tab (`respawn_tabs`). ⌘D on an unsplit tab writes `split = true` onto its entry, and the reload does the rest. Runtime behaviour — the divider drag saving `size`, an exited pane staying closed until relaunch, ⌘D recreating it — is in `docs/native-splits-direction.md`.

**Restarting a dead session reuses `cmd` — no new config field.** When a probe reports the session **absent** on a **live** tab, the same cyan dot becomes a single-click **start** control (the non-destructive mirror of `kill`'s two-step confirm). It types the tab's resolved `cmd` (`Tab.startup`) into the **existing live shell** and submits it — `TerminalSurface::run_command` (ghostty impl behind the seam) injects the command text via `ghostty_surface_text`, then a **real Enter key event** (`ghostty_surface_key`, `kVK_Return`), the same path `forward_key` uses for a physical Return (why never a trailing `"\n"`: `TerminalSurface::run_command`'s docblock). This is the runtime twin of how the tab launched: it preserves the terminal/scrollback (no respawn) and, being typed into an interactive shell, resolves a shell *function* like `amux`. **Also do NOT "fix" this to run `cmd` via `sh -c` like `probe`/`kill`** — the probe/kill symmetry tempts it, but a detached `sh -c` wouldn't attach to the tab's terminal (and couldn't run a shell function); start is fundamentally an *into-the-live-surface* action, not an external command. Gated on all of: a `probe` (so "absent" is meaningful), a `cmd` (something to send), a **live** surface (a shell to type into), and an absent session — the chrome computes this in `presenceClass`/the `startable` DTO flag (`registry.rs` `has_cmd`). A cold tab shows no start affordance: activating the row lazy-spawns + runs `cmd` already. The started session appears asynchronously; how `start_session` (`main.rs`) catches it is the directional await in `docs/probing.md`. Same login-PATH/env inheritance as probes.

**The ghost is pure decoration on this same start affordance** — no separate "recover" command, no
new config field. A ghosted tab is a non-present session, so `startable` already holds; clicking it
types the same resolved `cmd`, and amux's auto-picker (which fires on a plain launch) offers the
restore. Declining is the dismissal: the picker's `--new` read burns the once-per-(dead-server, cwd)
marker either way, so `--pending` goes empty and the ghost clears within a probe interval whether you
restored or not. A **cold** ghosted tab is informational only (no live shell to type into) —
activating the row lazy-spawns and runs `cmd`, firing the same picker.

**`cmd` runs inside the shell, it doesn't replace it.** Every tab spawns its resolved `shell` (an interactive shell under the PTY); the resolved `cmd`, if any, is delivered as libghostty `initial_input` — i.e. *typed into* that shell (newline-terminated) rather than exec'd directly. This is deliberate and load-bearing: `amux` is a shell **function**, not an executable, so execing it directly fails — only an interactive shell resolves it. As a bonus the shell stays live after the command exits (detaching from `amux`/tmux drops you to a prompt, not a dead pane). Do **not** "fix" this back to passing `cmd` as libghostty's `command`/exec target.

**Groups are presentation only — a sidebar sectioning concern, not a new container of sessions.** `[[window.group]]` blocks hold `[[window.group.tab]]`s; resolution **flattens** loose tabs + every group's tabs into the one ordered `Tab` list (loose first, then groups in file order), tagging each with `Tab.group: Option<String>` (`None` = loose). Crucially, **the flat `Tab` list is the only downstream shape** — `reconcile`, the registry, tab navigation (⌘1–9 / cycle), the live/cold dot, unload, and notifications all stay flat and key-based; only the chrome re-sections by `group` at render time. Groups add **no cascade level** (a grouped tab cascades tab → window → global exactly like a loose one). A kept tab's `group` change re-sections the sidebar live, through `reconcile`'s `set_meta`, without respawning its PTY. Which kept-tab edits apply live (`set_meta`) and which respawn that one tab in place (`respawn_tabs`) is listed once, on `warden-config/src/reconcile.rs::reconcile`. This nested-authoring → flat-label shape matches how curator itself models groups (it flattens `[[group]]` to a per-tab label too).

**Project-tree roots reuse group-sectioning rather than adding a new downstream shape.** The `warden-config` crate stays pure — a `[[window.root]]` is only a declaration (`Root`); no scanning happens in the crate. The scan itself (stopping at every `.git` dir/file — never descending into a repo — skipping hidden dirs and symlinks, depth-limited by `Root.depth`, deterministic/sorted order) lives in **config-core**'s leaf-free `scan_root`/`tree_path`/`discover_projects`, shared with lector; `warden-app/src/scanner.rs`'s `synthesize_tabs` builds a `RootDir` from a `Root` and maps each `config_core::discover_projects` result onto warden's own `Tab`, with `group = root.name` (so the existing group-sectioning renders it under a labelled section) and the root's cascaded values. `manager::effective_config` appends every window's synthesized tabs to `window.tabs`, producing the **effective config**; `WindowManager` keeps `raw_config` (unexpanded, for re-scanning) alongside `last_good` (effective) — everything downstream (`window_to_spec`, `reconcile`, the registry) consumes only the effective config, so a discovered project needs no special-cased path. `plan.rs`'s `derive_tree_meta` — used by both `window_to_spec` and `tab_ops` so hot-reload/rescan-added tabs land correctly too — looks up a tab's `group` against the window's root dirs to derive `TabSpec.tree` (is this a tree row) and `tree_path` (folder segments between the root dir and the project, via config-core's re-exported `tree_path`), carried to the chrome as `TabDto.tree`/`treePath`. Rescanning happens on window open, on every config hot-reload, and via a manual refresh control in the root's sidebar section header (chrome `onRescan` → the `rescan_root` command) — **there is no live filesystem watcher for roots** (deferred; see `docs/FOLLOWUPS.md`).

**Curated and discovered tabs share one dir-keyed identity scheme, so a curated tab shadows a same-dir discovered project.** A curated tab's `Tab.key` is its explicit `id` if set, else its normalized `dir` (`normalize_dir_key` in `resolve.rs`, lexically normalised — see its docblock); a discovered `[[window.root]]` project keys its absolute path through the same `normalize_dir_key` (`scanner::synthesize_tabs`). Two projects sharing only a basename (e.g. `~/Developer/a/api` and `~/Developer/b/api`) stay distinct rows since the full path is the key. A curated tab placed at the same `dir` as a project a `[[window.root]]` would otherwise discover **shadows** it, with or without an `id`: `manager::effective_config` drops a synthesized tab whose key matches any curated tab's key or normalized `dir`, so the curated tab wins and the discovered one never renders — a deliberate way to hand-curate one project inside an otherwise-scanned tree. `reconcile` diffs every tab by `Tab::key` uniformly regardless of origin, so a discovered project needs no special-casing in `add_tabs`/`remove_tabs`/`set_meta`/`respawn_tabs`. Title carries **no** uniqueness constraint for either kind — see CLAUDE.md's tab-identity footgun.

**`density` is a whole-app chrome-sizing mode** — `"comfortable"` (default) or `"compact"`. It resolves to `Config.density: Density` (global, no cascade; unknown value → `ResolveError`, like `tab_digit_keys`) and is carried per-window in the chrome DTO (`InitDto.density`, on init and hot-reload refresh, read from the advanced `last_good`, so a live flip restyles without a relaunch). warden resolves `density` and passes it in the DTO; **chrome-core** applies `data-density` on `<html>`, swapping its `--cc-*` sizing tokens (`--cc-row-font`, `--cc-tile-size`, `--cc-dot-size`, `--cc-sidebar-w`, paddings/gaps); `compact` is a proportional ~0.85× scale of the comfortable set. Tweak the scale in one place — chrome-core's `assets/sidebar.css` (`:root` / `[data-density="compact"]`); the sidebar's default + double-press-reset width reads `--cc-sidebar-w` so it follows density too. **All three apps consume chrome-core**, so the tokens live once and stay aligned by construction.

**`open_tabs_section` pins an "Open" section above the main list** — a mirror row for every tab that currently has a terminal standing: a live surface, or one popped out into its own window. It **cascades global → window** (there is no tab level: the section is a whole-sidebar affordance and a sidebar belongs to a window), resolving to `Window.open_tabs_section: bool` — the nearest set level wins and both default false. A bool needs no `""` opt-out: `false` at either level *is* the opt-out. Because resolve collapses the cascade into the window, even a **global-only** edit surfaces as an ordinary per-window diff (`WindowUpdate.open_tabs_section`), so it hot-reloads through the normal reconcile path with no global-compare special case — unlike `density`/`sidebar_drag`, which need one. The flag rides the chrome DTO per window (`InitDto.open_tabs_section`) on init and refresh, and the `Update` op carries it chrome-only: no surface is touched. **chrome-core** renders the section (`openSection` on its DTO): the mirrored tab keeps its own row in its group or tree as well, so the main list never shuffles as terminals come and go, and mirrors are excluded from ⌘1–9 and tab cycling so neither the indices nor a cycle lap change. The two lists **scroll independently**: the section is content-sized up to 2/5 of the window and then scrolls within itself, so paging through a long project list never pushes the open tabs off the top (the ceiling can't strand space — every tab in the section is also a row in the main list). While the section is expanded, the main list below it is de-emphasised (desaturated + dimmed) until the pointer enters it — with the open tabs pinned above, that list is the index you reach into rather than where you are working. A session probe is deliberately *not* openness — a cold tab with a live `amux` session behind it stays out of the section.

**`agents_tab` pins an "All Agents" row** at the top of the sidebar, above "Open" (chrome-core's `pinned`), listing every awake agent tab across every open window's Rex projects. It resolves, diffs (`WindowUpdate.agents_tab`) and cascades global → window exactly as `open_tabs_section` does, with the same default false.

**`background_tabs_section` pins a "Background" section below "Open"** — a mirror row for every unloaded tab (neither live nor popped out) whose `probe` reports a session — running (exit 0, the cyan dot) or restorable (exit 3, the ghost dot) — so the two sections never share a tab and opening one moves it across. It resolves, diffs (`WindowUpdate.background_tabs_section`), and rides the DTO (`InitDto.background_tabs_section` → chrome-core's `backgroundSection`) exactly as `open_tabs_section` does, except that it **defaults true**: it shows only when a probe reports a session behind an unloaded tab, so it costs a window without one nothing. Each section's header collapses it, remembered per window in the webview's storage; Open starts expanded, Background collapsed, and the main list dims only while an expanded section shows rows.

**`remember_tabs` brings a window back the way it was left** — whenever the window is built (launch, or a reopen), every tab that last had a terminal standing (live, or popped out) spawns eagerly as if `load_on_open`, and the tab that was active is reselected (else the first tab, as usual). It **cascades global → window** like `open_tabs_section`, resolving to `Window.remember_tabs: bool`, default false. `reconcile` does not diff it: the app reads it from the current config when it builds a window and when it records one, so a flip takes effect at the next record — turning it off forgets the window's record. Records are keyed by the window's launch label and tab identity (`Tab::key`); Edit Window… moves a renamed window's record (`SessionStore::rekey`), while a title edited in the file starts fresh, and a tab that has left the config is skipped; a popped-out tab comes back docked. The app's `session.rs` owns the store and `WindowManager::record_session` its write rule (never while quitting).

Validation: unique window title, unique tab **identity** (`id`-else-normalized-`dir`) within a window (window-wide — across loose tabs and all groups, curated tabs only; two curated tabs sharing a `dir` with no disambiguating `id` → `DuplicateTabIdentity` — see CLAUDE.md's tab-identity footgun; `title` carries no uniqueness constraint), non-empty title/dir/explicit-title, non-empty root dir/name, root `depth >= 1`, malformed colour → **errors**; width/height ≤ 0 → **error**; section-name uniqueness (group names + root names) is one shared namespace **window-wide**: a group-vs-group clash is config-core's `DuplicateGroupName`, any other clash (root-vs-root or a root sharing a group's name) is `DuplicateSection`; two `[[window.root.tab]]`s naming one project → `DuplicateRootTab`; a `trusted_link_schemes` entry naming a built-in scheme → `BadLinkScheme`; a local `dir` (tab or root) is `~`-expanded, then made absolute against the config file's directory if relative (`resolve.rs::anchor`, fed by `load_with`); a `dir` that doesn't exist (tab or root) → **warning** (tab/root still created, so a root can point at a not-yet-cloned dir without erroring); an unknown `split.side`, a `split.size` outside `SPLIT_SIZE_MIN..=SPLIT_SIZE_MAX`, or a bad pane stack (above) → `ResolveError` (validated per level, so a bad global table errors even with no tabs). Invalid config must be reported, never panic.

A tab whose `dir` is missing also renders a **⚠ marker** on its sidebar row. That marker is **derived per render** from the directory's existence right now (`Registry::tab_dtos`), never cached at materialize time — so declaring a tab for a repo you're about to clone is fine: the ⚠ clears on the next sidebar refresh once the directory appears, with no relaunch. (It is a marker, not a block — the tab still opens, and the shell reports the missing dir itself.)
