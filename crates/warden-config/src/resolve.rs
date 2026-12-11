use crate::model::{Config, Root, RootTab, Split, SplitSide, StackPane, Tab, Window};
use crate::raw::{RawConfig, RawSplit, RawWindow};
use crate::Colour;
use config_core::{Density, TabDigitKeys, Warning, WindowError};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Last-resort shell when no `shell` is set at any level *and* the caller injected none.
/// warden is a terminal, so the app/CLI detect the user's **login shell** at runtime and
/// pass it as the default via [`resolve_with`]/[`load_with`] — a terminal runs your login
/// shell. This neutral macOS fallback only applies to the bare [`resolve`]/[`load`] API
/// (tests, mainly) or if that detection fails. Spawned as a **login shell** (`-l`) so it
/// sources config and builds PATH, exactly as a terminal would. Each tab runs the cascaded
/// `shell`; a tab's cascaded `cmd`, if any, is auto-run *inside* it.
pub const DEFAULT_SHELL: &str = "/bin/zsh -l";

/// Window accent used when `colour` is omitted — a neutral grey so the banner
/// still renders identity without an accent. (curator parity: omit → neutral.)
pub const DEFAULT_COLOUR: Colour = Colour {
    r: 0x6b,
    g: 0x72,
    b: 0x80,
};

/// A declared split's default share for the second pane, and the band `size` must fall in —
/// the one band every divider clamps to (warden-app's pop-out `split_ratio`, and the chrome's
/// drag and saved-ratio checks via `InitDto.split_band`), so a config can never declare a
/// width the divider would refuse to be dragged to.
pub const DEFAULT_SPLIT_SIZE: f64 = 0.5;
pub const SPLIT_SIZE_MIN: f64 = 0.1;
pub const SPLIT_SIZE_MAX: f64 = 0.9;
/// A stacked pane's declared share of the column, and the most panes a column holds.
pub const PANE_SIZE_MIN: f64 = 0.05;
pub const PANE_SIZE_MAX: f64 = 0.9;
pub const MAX_PANES: usize = 8;
/// The largest `probe_interval` (one year, in seconds) — a floor that long already means "never
/// steady-poll", and the scheduler adds it to an `Instant`, which panics on overflow.
pub const PROBE_INTERVAL_MAX: u64 = 365 * 24 * 3600;

/// The `server` value naming this machine's own Rex server; any other value is a remote host label.
pub const LOCAL_SERVER: &str = "local";

/// The cascaded `server`, in its one canonical form: trimmed, and the local keyword in any case
/// as [`LOCAL_SERVER`], so everything downstream compares against that exact value. A host label
/// keeps its case (Rex matches labels ignoring case).
fn cascade_server(tab: Option<&str>, window: Option<&str>, global: Option<&str>) -> Option<String> {
    let s = cascade(tab, window, global)?.trim();
    Some(if s.eq_ignore_ascii_case(LOCAL_SERVER) {
        LOCAL_SERVER.to_owned()
    } else {
        s.to_owned()
    })
}

/// Resolve a cascading setting — the nearest *explicitly set* level wins (tab > window >
/// global). An explicitly-empty value (`""`) still counts as "set", so it resets to unset
/// rather than inheriting: that's how `cmd = ""` on a tab opts out of an inherited command.
fn cascade<'a>(
    tab: Option<&'a str>,
    window: Option<&'a str>,
    global: Option<&'a str>,
) -> Option<&'a str> {
    tab.or(window).or(global).filter(|s| !s.trim().is_empty())
}

/// One level's resolved `split` keys. A key a level doesn't set is `None` so the cascade can
/// take it from a farther level; `off` is `split = false`.
#[derive(Debug, Clone, PartialEq)]
struct SplitLevel {
    off: bool,
    side: Option<SplitSide>,
    size: Option<f64>,
    /// The column's content — `cmd` or `pane` — set and inherited as one unit.
    panes: Option<Vec<StackPane>>,
}

/// Resolve ONE level's `split`: `None` = unset (inherit from above), otherwise the level's own
/// keys (`off` for `split = false`; `split = true` sets none, so it inherits all). Validated
/// here, per level, so a bad global table is an error even when no tab inherits it.
fn resolve_split_level(raw: Option<&RawSplit>) -> Result<Option<SplitLevel>, ResolveError> {
    let unset = SplitLevel {
        off: false,
        side: None,
        size: None,
        panes: None,
    };
    match raw {
        None => Ok(None),
        Some(RawSplit::Off(false)) => Ok(Some(SplitLevel { off: true, ..unset })),
        Some(RawSplit::Off(true)) => Ok(Some(unset)),
        Some(RawSplit::On(t)) => {
            let side = match t.side.as_deref().map(str::trim) {
                None => None,
                Some("") | Some("right") => Some(SplitSide::Right),
                Some("left") => Some(SplitSide::Left),
                Some(other) => return Err(ResolveError::BadSplitSide(other.to_string())),
            };
            if let Some(size) = t.size {
                if !(size.is_finite() && (SPLIT_SIZE_MIN..=SPLIT_SIZE_MAX).contains(&size)) {
                    return Err(ResolveError::BadSplitSize(size));
                }
            }
            let nonblank = |c: &Option<String>| {
                c.as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from)
            };
            let panes = match &t.panes {
                Some(_) if t.cmd.is_some() => return Err(ResolveError::SplitCmdAndPanes),
                Some(raw) => Some(resolve_stack(raw, &nonblank)?),
                None => t.cmd.as_ref().map(|_| {
                    vec![StackPane {
                        size: 1.0,
                        startup: nonblank(&t.cmd),
                    }]
                }),
            };
            Ok(Some(SplitLevel {
                off: false,
                side,
                size: t.size,
                panes,
            }))
        }
    }
}

/// Resolve a `[[…split.pane]]` list: sized panes keep their share, unsized panes split the
/// remainder equally, and an all-sized stack is normalised to sum 1.
fn resolve_stack(
    raw: &[crate::raw::RawStackPane],
    nonblank: &dyn Fn(&Option<String>) -> Option<String>,
) -> Result<Vec<StackPane>, ResolveError> {
    if raw.len() > MAX_PANES {
        return Err(ResolveError::TooManyPanes(raw.len()));
    }
    for s in raw.iter().filter_map(|p| p.size) {
        if !(s.is_finite() && (PANE_SIZE_MIN..=PANE_SIZE_MAX).contains(&s)) {
            return Err(ResolveError::BadPaneSize(s));
        }
    }
    let sized: f64 = raw.iter().filter_map(|p| p.size).sum();
    let unsized_n = raw.iter().filter(|p| p.size.is_none()).count();
    let share = |p: &crate::raw::RawStackPane| -> Result<f64, ResolveError> {
        match p.size {
            Some(s) if unsized_n == 0 => Ok(s / sized),
            Some(s) => Ok(s),
            None => {
                let each = (1.0 - sized) / unsized_n as f64;
                if each < PANE_SIZE_MIN - 1e-9 {
                    return Err(ResolveError::PaneSizesOverflow);
                }
                Ok(each)
            }
        }
    };
    // An all-sized stack is scaled to sum 1, which can push a declared-in-band share below the
    // floor (`0.05, 0.9, 0.9` → 0.027): check the scaled shares, not just the declared ones.
    if unsized_n == 0
        && raw
            .iter()
            .any(|p| p.size.unwrap_or(0.0) / sized < PANE_SIZE_MIN - 1e-9)
    {
        return Err(ResolveError::PaneSizesOverflow);
    }
    let mut panes = raw
        .iter()
        .map(|p| {
            Ok(StackPane {
                size: share(p)?,
                startup: nonblank(&p.cmd),
            })
        })
        .collect::<Result<Vec<_>, ResolveError>>()?;
    if panes.is_empty() {
        panes.push(StackPane {
            size: 1.0,
            startup: None,
        });
    }
    Ok(panes)
}

/// A plain (no `server`) tab has one scratch pane: a stack collapses to its last pane, with a
/// warning. Rex tabs keep the whole stack.
fn collapse_for_plain(
    split: Option<Split>,
    server: Option<&str>,
    what: &str,
    window: &str,
    warnings: &mut Vec<Warning>,
) -> Option<Split> {
    let mut split = split?;
    if server.is_none() && split.panes.len() > 1 {
        warnings.push(Warning {
            window: window.to_string(),
            message: format!(
                "{what}: stacked scratch panes need a Rex tab (server); using its last pane"
            ),
        });
        let mut last = split.panes.pop().expect("len > 1");
        last.size = 1.0;
        split.panes = vec![last];
    }
    Some(split)
}

/// The split cascade, nearest level first. Walks outward until a level is `off`
/// (`split = false`, → `None`); `side`, `size` and the column content (`cmd`/`pane`, one
/// unit) each take the nearest level that sets them, else the defaults. Enabled iff some
/// level before the stop is present.
fn cascade_split(levels: &[Option<&SplitLevel>]) -> Option<Split> {
    let mut present: Vec<&SplitLevel> = Vec::new();
    for level in levels.iter().flatten() {
        if level.off {
            break;
        }
        present.push(level);
    }
    if present.is_empty() {
        return None;
    }
    Some(Split {
        side: present
            .iter()
            .find_map(|l| l.side)
            .unwrap_or(SplitSide::Right),
        size: present
            .iter()
            .find_map(|l| l.size)
            .unwrap_or(DEFAULT_SPLIT_SIZE),
        panes: present
            .iter()
            .find_map(|l| l.panes.clone())
            .unwrap_or_else(|| {
                vec![StackPane {
                    size: 1.0,
                    startup: None,
                }]
            }),
    })
}

#[derive(Debug, Error, PartialEq)]
pub enum ResolveError {
    /// A shared `[[window]]` / group key failed config-core's `validate_windows`.
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error("window {window:?} has two tabs with the same identity: {identity:?} (give one an `id` to disambiguate, or change its dir)")]
    DuplicateTabIdentity { window: String, identity: String },
    #[error("window {window:?} root {root:?} has two tab overrides for the same dir: {dir:?}")]
    DuplicateRootTab {
        window: String,
        root: String,
        dir: String,
    },
    #[error("window {window:?} has a tab with an empty dir")]
    EmptyDir { window: String },
    #[error("window {window:?} has a tab with an empty explicit title")]
    EmptyTabTitle { window: String },
    #[error(
        "window {window:?} has a tab with an invalid colour {value:?} (expected #rgb or #rrggbb)"
    )]
    BadTabColour { window: String, value: String },
    #[error("invalid tab_digit_keys {0:?} (expected \"jump\" or \"cycle\")")]
    BadTabDigitKeys(String),
    #[error("invalid density {0:?} (expected \"comfortable\" or \"compact\")")]
    BadDensity(String),
    #[error("window {window:?} has a root with an empty dir")]
    EmptyRootDir { window: String },
    #[error("window {window:?} has a root with an empty name")]
    EmptyRootName { window: String },
    #[error("window {window:?} has duplicate section name: {name:?}")]
    DuplicateSection { window: String, name: String },
    #[error("window {window:?} has a root with invalid depth {depth} (must be >= 1)")]
    InvalidRootDepth { window: String, depth: u32 },
    #[error(
        "invalid trusted_link_schemes entry {0:?} (expected a custom URL scheme such as \"vscode\"; http, https, mailto and file are screened, never trusted)"
    )]
    BadLinkScheme(String),
    #[error("invalid split side {0:?} (expected \"left\" or \"right\")")]
    BadSplitSide(String),
    #[error("invalid split size {0} (expected {min}..={max})", min = SPLIT_SIZE_MIN, max = SPLIT_SIZE_MAX)]
    BadSplitSize(f64),
    #[error("a split sets `cmd` or `pane`, not both")]
    SplitCmdAndPanes,
    #[error("a split stacks {0} panes (at most {max})", max = MAX_PANES)]
    TooManyPanes(usize),
    #[error("invalid pane size {0} (expected {min}..={max})", min = PANE_SIZE_MIN, max = PANE_SIZE_MAX)]
    BadPaneSize(f64),
    #[error("stacked pane sizes leave a pane less than {min}", min = PANE_SIZE_MIN)]
    PaneSizesOverflow,
}

/// Parse the global `tab_digit_keys` setting. Missing/empty → the default
/// (`Jump`); an unrecognised value is an error rather than a silent fallback.
fn resolve_tab_digit_keys(raw: Option<&str>) -> Result<TabDigitKeys, ResolveError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(TabDigitKeys::default()),
        Some("jump") => Ok(TabDigitKeys::Jump),
        Some("cycle") => Ok(TabDigitKeys::Cycle),
        Some(other) => Err(ResolveError::BadTabDigitKeys(other.to_string())),
    }
}

/// Parse the global `density` setting. Missing/empty → the default
/// (`Comfortable`); an unrecognised value is an error rather than a silent fallback.
fn resolve_density(raw: Option<&str>) -> Result<Density, ResolveError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(Density::default()),
        Some("comfortable") => Ok(Density::Comfortable),
        Some("compact") => Ok(Density::Compact),
        Some(other) => Err(ResolveError::BadDensity(other.to_string())),
    }
}

/// Parse the global `trusted_link_schemes` list into lowercase scheme names. Each entry must be
/// an RFC 3986 scheme (letter, then letters/digits/`+`/`-`/`.`, an optional trailing `:` allowed);
/// `http`/`https`/`mailto`/`file` are refused — trusting `file` would bypass the executable-target
/// screening, and the other three already open without asking.
fn resolve_link_schemes(raw: Option<&[String]>) -> Result<Vec<String>, ResolveError> {
    let mut out: Vec<String> = Vec::new();
    for entry in raw.unwrap_or_default() {
        let scheme = entry.trim().trim_end_matches(':').to_ascii_lowercase();
        let well_formed = scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !well_formed || matches!(scheme.as_str(), "http" | "https" | "mailto" | "file") {
            return Err(ResolveError::BadLinkScheme(entry.clone()));
        }
        if !out.contains(&scheme) {
            out.push(scheme);
        }
    }
    Ok(out)
}

/// Swap the program word of an agent's reported resume command for the configured `resume`
/// program, keeping everything after it byte-for-byte (quoted arguments included). `None`
/// returns `reported` unchanged. A blank `reported` has no program to swap and comes back
/// unchanged too, so a wake never types a bare program with no resume arguments.
pub fn apply_resume(program: Option<&str>, reported: &str) -> String {
    let Some(program) = program else {
        return reported.to_string();
    };
    let body = reported.trim_start();
    if body.is_empty() {
        return reported.to_string();
    }
    let lead = reported.len() - body.len();
    let word_end = body.find(char::is_whitespace).unwrap_or(body.len());
    format!("{}{}{}", &reported[..lead], program, &body[word_end..])
}

/// Render a resolved dir to its identity string, lexically normalised: repeated and trailing
/// separators collapse and `.` components drop (so `~/a`, `~/a/`, `~/./a` and `~//a` are one
/// identity); `..` is kept, since resolving it lexically is wrong under a symlink. No
/// `canonicalize` — the dir may not exist, or may be a path on a remote server.
/// The one dir-identity scheme: curated tabs and warden-app's discovered projects both key
/// through it, so a curated tab and a same-dir discovered project share one key.
pub fn normalize_dir_key(dir: &Path) -> String {
    let clean: PathBuf = dir
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    match clean.as_os_str().is_empty() {
        true if !dir.as_os_str().is_empty() => ".".to_string(),
        _ => clean.to_string_lossy().into_owned(),
    }
}

/// Resolve with the built-in [`DEFAULT_SHELL`] as the unset-`shell` fallback and relative dirs
/// left as written. Convenience for tests; the app/CLI load through [`crate::load_with`], which
/// injects the user's login shell and the config file's directory.
pub fn resolve(raw: RawConfig) -> Result<(Config, Vec<Warning>), ResolveError> {
    resolve_with(raw, DEFAULT_SHELL, Path::new(""))
}

impl Config {
    /// The config an empty file resolves to: no windows, every global at its default. Derived by
    /// resolving an empty raw config, so it can't drift from the defaults `resolve_with` applies.
    pub fn empty() -> Self {
        match resolve(RawConfig::default()) {
            Ok((config, _)) => config,
            Err(e) => unreachable!("an empty config always resolves: {e}"),
        }
    }
}

/// The split a level stack resolves to: `near` (nearest first — a tab, or a root's project then
/// its root) then `window`'s and the global level, through the same [`cascade_split`] a load
/// uses. Lets a writer ask what a tab would inherit with some of its own keys removed.
pub fn cascade_split_over(
    raw: &RawConfig,
    window: &RawWindow,
    near: &[Option<&RawSplit>],
) -> Result<Option<Split>, ResolveError> {
    let mut levels = near
        .iter()
        .map(|r| resolve_split_level(*r))
        .collect::<Result<Vec<_>, _>>()?;
    levels.push(resolve_split_level(window.extra.split.as_ref())?);
    levels.push(resolve_split_level(raw.split.as_ref())?);
    let levels: Vec<Option<&SplitLevel>> = levels.iter().map(Option::as_ref).collect();
    Ok(cascade_split(&levels))
}

/// Resolve a raw config, defaulting an unset `shell` (at every cascade level) to
/// `default_shell` — the caller's detected **login shell**. warden is a terminal, so the app
/// passes your `$SHELL` here; this keeps the crate pure (no env access) by taking the default
/// as data. A relative local `dir` resolves against `base`, the config file's directory.
pub fn resolve_with(
    raw: RawConfig,
    default_shell: &str,
    base: &Path,
) -> Result<(Config, Vec<Warning>), ResolveError> {
    let global_split = resolve_split_level(raw.split.as_ref())?;
    let globals = Globals {
        shell: raw.shell.as_deref(),
        cmd: raw.cmd.as_deref(),
        probe: raw.probe.as_deref(),
        kill: raw.kill.as_deref(),
        suspend: raw.suspend.as_deref(),
        resume: raw.resume.as_deref(),
        server: raw.server.as_deref(),
        split: global_split.as_ref(),
        open_tabs_section: raw.open_tabs_section,
        agents_tab: raw.agents_tab,
        background_tabs_section: raw.background_tabs_section,
        remember_tabs: raw.remember_tabs,
        base,
    };
    let mut warnings = Vec::new();
    let mut windows = Vec::with_capacity(raw.windows.len());
    let tab_digit_keys = resolve_tab_digit_keys(raw.tab_digit_keys.as_deref())?;
    let density = resolve_density(raw.density.as_deref())?;
    let trusted_link_schemes = resolve_link_schemes(raw.trusted_link_schemes.as_deref())?;
    // Titles and group names are deduped trimmed, so resolve_window stores them trimmed too.
    config_core::validate_windows(&raw.windows)?;

    for rp in &raw.windows {
        windows.push(resolve_window(rp, default_shell, &globals, &mut warnings)?);
    }
    Ok((
        Config {
            windows,
            format_on_save: raw.format_on_save.unwrap_or(false),
            tab_digit_keys,
            probe_interval: raw.probe_interval.unwrap_or(5).min(PROBE_INTERVAL_MAX),
            density,
            sidebar_drag: raw.sidebar_drag.unwrap_or(true),
            auto_update: raw.auto_update.unwrap_or(true),
            notify_debug: raw.notify_debug.unwrap_or(false),
            trusted_link_schemes,
        },
        warnings,
    ))
}

/// The global level of every tab-reaching cascade, resolved once and handed down to each
/// window, tab, and root.
struct Globals<'a> {
    shell: Option<&'a str>,
    cmd: Option<&'a str>,
    probe: Option<&'a str>,
    kill: Option<&'a str>,
    suspend: Option<&'a str>,
    resume: Option<&'a str>,
    server: Option<&'a str>,
    split: Option<&'a SplitLevel>,
    open_tabs_section: Option<bool>,
    agents_tab: Option<bool>,
    background_tabs_section: Option<bool>,
    remember_tabs: Option<bool>,
    /// The directory a relative local `dir` resolves against ([`anchor`]).
    base: &'a Path,
}

/// A local `dir` after `~` expansion, made absolute against `base` (the config file's directory)
/// when it is relative, so the app and `warden validate` resolve it the same from any cwd. An
/// empty `base` leaves it as written.
fn anchor(base: &Path, dir: PathBuf) -> PathBuf {
    if dir.is_relative() {
        base.join(dir)
    } else {
        dir
    }
}

/// The dir a raw tab's `dir` resolves to, under the server cascade (tab, window, global): a
/// remote tab's is a path on the server, taken as written; a local tab's is tilde-expanded and
/// anchored on `base`. The one rule behind `Tab.dir` and an id-less `Tab.key`, which the split
/// writer uses to find a tab's own config entry.
pub fn raw_tab_dir(dir: &str, servers: [Option<&str>; 3], base: &Path) -> PathBuf {
    let dir = dir.trim();
    let server = cascade_server(servers[0], servers[1], servers[2]);
    if server.as_deref().is_some_and(|s| s != LOCAL_SERVER) {
        PathBuf::from(dir)
    } else {
        anchor(base, config_core::expand_tilde(dir))
    }
}

fn resolve_window(
    rp: &RawWindow,
    default_shell: &str,
    globals: &Globals,
    warnings: &mut Vec<Warning>,
) -> Result<Window, ResolveError> {
    let x = &rp.extra;
    let window_split = resolve_split_level(x.split.as_ref())?;
    // `validate_windows` already rejected an unparseable colour; only an absent one defaults.
    let colour = rp
        .colour
        .as_deref()
        .and_then(|s| Colour::parse(s).ok())
        .unwrap_or(DEFAULT_COLOUR);
    // Cascade global -> window, nearest set level winning. A bool has no "" opt-out
    // (the string cascades' escape hatch): `false` at either level IS the opt-out.
    let open_tabs_section = x
        .open_tabs_section
        .or(globals.open_tabs_section)
        .unwrap_or(false);
    let agents_tab = x.agents_tab.or(globals.agents_tab).unwrap_or(false);
    let background_tabs_section = x
        .background_tabs_section
        .or(globals.background_tabs_section)
        .unwrap_or(true);
    let remember_tabs = x.remember_tabs.or(globals.remember_tabs).unwrap_or(false);
    // Flatten loose tabs + each group's tabs into one ordered list: loose first
    // (ungrouped, headerless), then each `[[window.group]]` in file order, tabs
    // within a group keeping file order. Groups add no cascade level — they're
    // presentation only — so every tab resolves identically (tab → window → global)
    // and just carries its group name. Identity uniqueness (id-else-dir) is window-wide
    // (shared `seen_keys` across loose + grouped tabs); titles may repeat.
    // Loose tabs are config-core's `Window::tabs` (`[[window.tab]]`).
    let total: usize = rp.tabs.len() + rp.groups.iter().map(|g| g.tabs.len()).sum::<usize>();
    let mut tabs = Vec::with_capacity(total);
    let mut seen_keys = HashSet::new();

    for rt in &rp.tabs {
        tabs.push(resolve_tab(
            rt,
            None,
            rp,
            default_shell,
            globals,
            window_split.as_ref(),
            &mut seen_keys,
            warnings,
        )?);
    }

    // Section names (group names + root names) share one uniqueness namespace: a group
    // and a root can't share a name, matching how both render as labelled sidebar
    // sections. A group-vs-group clash is `validate_windows`' `DuplicateGroupName`; any
    // other clash (root-vs-root or cross-kind) reports `DuplicateSection`.
    let mut seen_sections = HashSet::new();
    for g in &rp.groups {
        // Tag tabs with the trimmed name so Tab.group matches the section name the
        // sidebar renders.
        let group_name = g.name.trim();
        seen_sections.insert(group_name.to_string());
        for rt in &g.tabs {
            tabs.push(resolve_tab(
                rt,
                Some(group_name.to_string()),
                rp,
                default_shell,
                globals,
                window_split.as_ref(),
                &mut seen_keys,
                warnings,
            )?);
        }
    }

    let mut roots = Vec::with_capacity(x.roots.len());
    for rr in &x.roots {
        let Some(root) = resolve_root(
            rr,
            rp,
            default_shell,
            globals,
            window_split.as_ref(),
            warnings,
        )?
        else {
            continue;
        };
        if !seen_sections.insert(root.name.clone()) {
            return Err(ResolveError::DuplicateSection {
                window: rp.title.clone(),
                name: root.name.clone(),
            });
        }
        roots.push(root);
    }

    Ok(Window {
        title: rp.title.trim().to_string(),
        colour,
        width: rp.width,
        height: rp.height,
        open_on_start: rp.open_on_start,
        open_tabs_section,
        agents_tab,
        background_tabs_section,
        remember_tabs,
        tabs,
        roots,
    })
}

/// Resolve one raw tab into a `Tab`, tagged with `group` (`None` = loose/ungrouped).
/// Shared by the loose-tab and grouped-tab passes so both validate and cascade
/// identically; `seen_keys` is threaded in to enforce window-wide identity (id-else-dir)
/// uniqueness.
#[allow(clippy::too_many_arguments)]
fn resolve_tab(
    rt: &crate::raw::RawTab,
    group: Option<String>,
    rp: &RawWindow,
    default_shell: &str,
    globals: &Globals,
    window_split: Option<&SplitLevel>,
    seen_keys: &mut HashSet<String>,
    warnings: &mut Vec<Warning>,
) -> Result<Tab, ResolveError> {
    let dir_str = rt.dir.trim();
    if dir_str.is_empty() {
        return Err(ResolveError::EmptyDir {
            window: rp.title.clone(),
        });
    }
    // A remote tab's `dir` is a path on the server: no tilde expansion, no existence check.
    let servers = [
        rt.server.as_deref(),
        rp.extra.server.as_deref(),
        globals.server,
    ];
    let server = cascade_server(servers[0], servers[1], servers[2]);
    let remote = server.as_deref().is_some_and(|s| s != LOCAL_SERVER);
    let dir = raw_tab_dir(dir_str, servers, globals.base);
    if let Some(ref t) = rt.title {
        if t.trim().is_empty() {
            return Err(ResolveError::EmptyTabTitle {
                window: rp.title.clone(),
            });
        }
    }
    // Title is a pure display label — trimmed, defaulting to the dir basename, and NOT
    // deduplicated (titles may repeat window-wide).
    let title = rt
        .title
        .as_deref()
        .map(|t| t.trim().to_string())
        .unwrap_or_else(|| config_core::basename(&dir));
    // Identity: explicit non-empty `id`, else the normalized dir. Empty `id = ""` = unset.
    let id = rt
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let colour = rt
        .colour
        .as_deref()
        .map(|v| {
            Colour::parse(v).map_err(|_| ResolveError::BadTabColour {
                window: rp.title.clone(),
                value: v.to_string(),
            })
        })
        .transpose()?;
    let key = id.clone().unwrap_or_else(|| normalize_dir_key(&dir));
    if !seen_keys.insert(key.clone()) {
        return Err(ResolveError::DuplicateTabIdentity {
            window: rp.title.clone(),
            identity: key,
        });
    }
    if !remote && !dir.exists() {
        warnings.push(Warning {
            window: rp.title.clone(),
            message: format!("dir does not exist: {}", dir.display()),
        });
    }
    let Cascaded {
        shell,
        startup,
        probe,
        kill,
        suspend,
        resume,
        split,
    } = resolve_cascade(
        &[NearestLevel {
            shell: rt.shell.as_deref(),
            cmd: rt.cmd.as_deref(),
            probe: rt.probe.as_deref(),
            kill: rt.kill.as_deref(),
            suspend: rt.suspend.as_deref(),
            resume: rt.resume.as_deref(),
            split: rt.split.as_ref(),
        }],
        rp,
        default_shell,
        globals,
        window_split,
    )?;
    let split = collapse_for_plain(
        split,
        server.as_deref(),
        &format!("tab {title:?}"),
        &rp.title,
        warnings,
    );
    Ok(Tab {
        id,
        key,
        title,
        dir,
        shell,
        startup,
        load_on_open: rt.load_on_open,
        group,
        probe,
        kill,
        suspend,
        resume,
        server,
        split,
        colour,
    })
}

/// Map config-core's leaf-free `RootError` onto warden's own `ResolveError` variants, adding the
/// enclosing window's context (config-core has no window concept).
fn map_root_error(e: config_core::RootError, window: &str) -> ResolveError {
    match e {
        config_core::RootError::EmptyDir => ResolveError::EmptyRootDir {
            window: window.to_string(),
        },
        config_core::RootError::EmptyName => ResolveError::EmptyRootName {
            window: window.to_string(),
        },
        config_core::RootError::ZeroDepth(depth) => ResolveError::InvalidRootDepth {
            window: window.to_string(),
            depth,
        },
    }
}

/// The cascaded keys as set on the nearest level — a tab, or a root (a root has no tab
/// level of its own, so it is the nearest level for the projects it discovers).
struct NearestLevel<'a> {
    shell: Option<&'a str>,
    cmd: Option<&'a str>,
    probe: Option<&'a str>,
    kill: Option<&'a str>,
    suspend: Option<&'a str>,
    resume: Option<&'a str>,
    split: Option<&'a RawSplit>,
}

/// The cascade's resolved output, shared by `Tab` and `Root`.
struct Cascaded {
    shell: String,
    startup: Option<String>,
    probe: Option<String>,
    kill: Option<String>,
    suspend: Option<String>,
    resume: Option<String>,
    split: Option<Split>,
}

/// Collapse nearest level → window → global (nearest set level wins; `""` / `split = false`
/// opts a level out). `shell` falls back to `default_shell` (the caller's detected login
/// shell) when unset everywhere; `cmd` is a startup command run *inside* the shell (None =
/// bare shell).
fn resolve_cascade(
    near: &[NearestLevel],
    rp: &RawWindow,
    default_shell: &str,
    globals: &Globals,
    window_split: Option<&SplitLevel>,
) -> Result<Cascaded, ResolveError> {
    // `near` is nearest first; the nearest level that sets a key stands in for the "tab" level.
    let level =
        |n: Option<&str>, w: Option<&str>, g: Option<&str>| cascade(n, w, g).map(String::from);
    let near_splits = near
        .iter()
        .map(|n| resolve_split_level(n.split))
        .collect::<Result<Vec<_>, _>>()?;
    let mut split_levels: Vec<Option<&SplitLevel>> =
        near_splits.iter().map(Option::as_ref).collect();
    split_levels.push(window_split);
    split_levels.push(globals.split);
    let w = &rp.extra;
    Ok(Cascaded {
        shell: level(
            near.iter().find_map(|n| n.shell),
            w.shell.as_deref(),
            globals.shell,
        )
        .unwrap_or_else(|| default_shell.to_string()),
        startup: level(
            near.iter().find_map(|n| n.cmd),
            w.cmd.as_deref(),
            globals.cmd,
        ),
        probe: level(
            near.iter().find_map(|n| n.probe),
            w.probe.as_deref(),
            globals.probe,
        ),
        kill: level(
            near.iter().find_map(|n| n.kill),
            w.kill.as_deref(),
            globals.kill,
        ),
        suspend: level(
            near.iter().find_map(|n| n.suspend),
            w.suspend.as_deref(),
            globals.suspend,
        ),
        resume: level(
            near.iter().find_map(|n| n.resume),
            w.resume.as_deref(),
            globals.resume,
        ),
        split: cascade_split(&split_levels),
    })
}

/// Resolve one raw root into a `Root`: root → window → global.
fn resolve_root(
    rr: &crate::raw::RawRoot,
    rp: &RawWindow,
    default_shell: &str,
    globals: &Globals,
    window_split: Option<&SplitLevel>,
    warnings: &mut Vec<Warning>,
) -> Result<Option<Root>, ResolveError> {
    // name/dir/depth validation + tilde expansion + basename default are shared with lector via
    // config-core's `resolve_root_dir` — leaf-free, so it hands back a bare RootDir and warden
    // maps its error onto ResolveError with this window's context.
    let mut root_dir = config_core::resolve_root_dir(rr.name.as_deref(), &rr.dir, rr.depth)
        .map_err(|e| map_root_error(e, &rp.title))?;
    root_dir.dir = anchor(globals.base, root_dir.dir);
    let server = cascade_server(
        rr.server.as_deref(),
        rp.extra.server.as_deref(),
        globals.server,
    );
    if server.as_deref().is_some_and(|s| s != LOCAL_SERVER) {
        // A skipped root still validates its own split, like every other level.
        resolve_split_level(rr.split.as_ref())?;
        for t in &rr.tabs {
            resolve_split_level(t.split.as_ref())?;
        }
        warnings.push(Warning {
            window: rp.title.clone(),
            message: format!(
                "root \"{}\": server must be \"local\" (remote roots aren't discovered yet)",
                root_dir.name
            ),
        });
        return Ok(None);
    }
    if !root_dir.dir.exists() {
        warnings.push(Warning {
            window: rp.title.clone(),
            message: format!("root dir does not exist: {}", root_dir.dir.display()),
        });
    } else if let Some((_, e)) = config_core::unreadable_roots(std::slice::from_ref(&root_dir))
        .into_iter()
        .next()
    {
        // Its projects would quietly not appear: say why.
        warnings.push(Warning {
            window: rp.title.clone(),
            message: format!("root dir can't be read: {}: {e}", root_dir.dir.display()),
        });
    }
    let Cascaded {
        shell,
        startup,
        probe,
        kill,
        suspend,
        resume,
        split,
    } = resolve_cascade(&[root_level(rr)], rp, default_shell, globals, window_split)?;
    let split = collapse_for_plain(
        split,
        server.as_deref(),
        &format!("root {:?}", root_dir.name),
        &rp.title,
        warnings,
    );
    let mut seen = HashSet::new();
    let mut overrides = Vec::with_capacity(rr.tabs.len());
    for t in &rr.tabs {
        let o = resolve_root_tab(
            t,
            rr,
            rp,
            default_shell,
            globals,
            window_split,
            server.as_deref(),
            warnings,
        )?;
        let key = normalize_dir_key(&o.dir);
        if !seen.insert(key.clone()) {
            return Err(ResolveError::DuplicateRootTab {
                window: rp.title.clone(),
                root: root_dir.name.clone(),
                dir: key,
            });
        }
        overrides.push(o);
    }
    Ok(Some(Root {
        name: root_dir.name,
        dir: root_dir.dir,
        depth: root_dir.depth,
        shell,
        startup,
        probe,
        kill,
        suspend,
        resume,
        server,
        split,
        overrides,
    }))
}

/// The root's own keys as the cascade's nearest level.
fn root_level(rr: &crate::raw::RawRoot) -> NearestLevel<'_> {
    NearestLevel {
        shell: rr.shell.as_deref(),
        cmd: rr.cmd.as_deref(),
        probe: rr.probe.as_deref(),
        kill: rr.kill.as_deref(),
        suspend: rr.suspend.as_deref(),
        resume: rr.resume.as_deref(),
        split: rr.split.as_ref(),
    }
}

/// Resolve one `[[window.root.tab]]`: tab → root → window → global. Whether the project
/// exists under the root is the scanner's to match; here only its dir is checked.
#[allow(clippy::too_many_arguments)]
fn resolve_root_tab(
    rt: &crate::raw::RawRootTab,
    rr: &crate::raw::RawRoot,
    rp: &RawWindow,
    default_shell: &str,
    globals: &Globals,
    window_split: Option<&SplitLevel>,
    server: Option<&str>,
    warnings: &mut Vec<Warning>,
) -> Result<RootTab, ResolveError> {
    let dir_str = rt.dir.trim();
    if dir_str.is_empty() {
        return Err(ResolveError::EmptyDir {
            window: rp.title.clone(),
        });
    }
    let dir = anchor(globals.base, config_core::expand_tilde(dir_str));
    if !dir.exists() {
        warnings.push(Warning {
            window: rp.title.clone(),
            message: format!("dir does not exist: {}", dir.display()),
        });
    }
    let Cascaded {
        shell,
        startup,
        probe,
        kill,
        suspend,
        resume,
        split,
    } = resolve_cascade(
        &[
            NearestLevel {
                shell: rt.shell.as_deref(),
                cmd: rt.cmd.as_deref(),
                probe: rt.probe.as_deref(),
                kill: rt.kill.as_deref(),
                suspend: rt.suspend.as_deref(),
                resume: rt.resume.as_deref(),
                split: rt.split.as_ref(),
            },
            root_level(rr),
        ],
        rp,
        default_shell,
        globals,
        window_split,
    )?;
    let split = collapse_for_plain(
        split,
        server,
        &format!("root tab {}", dir.display()),
        &rp.title,
        warnings,
    );
    Ok(RootTab {
        dir,
        shell,
        startup,
        probe,
        kill,
        suspend,
        resume,
        split,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::parse;

    fn resolve_str(s: &str) -> Result<(Config, Vec<Warning>), ResolveError> {
        resolve(parse(s).unwrap())
    }

    #[test]
    fn format_on_save_defaults_false() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.format_on_save);
    }

    #[test]
    fn format_on_save_parses_true() {
        let (cfg, _) = resolve_str(
            r##"
format_on_save = true
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.format_on_save);
    }

    #[test]
    fn tab_colour_parses_and_defaults_none() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
  [[window.tab]]
  dir = "/tmp/a"
  colour = "#0f8a8a"
  [[window.tab]]
  dir = "/tmp/b"
"##,
        )
        .unwrap();
        let tabs = &cfg.windows[0].tabs;
        assert_eq!(
            tabs[0].colour,
            Some(Colour {
                r: 0x0f,
                g: 0x8a,
                b: 0x8a
            })
        );
        assert_eq!(tabs[1].colour, None);
    }

    #[test]
    fn bad_tab_colour_is_rejected() {
        let err = resolve_str(
            r##"
[[window]]
title = "w"
  [[window.tab]]
  dir = "/tmp/a"
  colour = "teal"
"##,
        )
        .unwrap_err();
        assert!(
            matches!(err, ResolveError::BadTabColour { ref window, ref value } if window == "w" && value == "teal"),
            "{err:?}"
        );
    }

    #[test]
    fn notify_debug_defaults_false() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.notify_debug);
    }

    #[test]
    fn notify_debug_parses_true() {
        let (cfg, _) = resolve_str(
            r##"
notify_debug = true
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.notify_debug);
    }

    #[test]
    fn tab_digit_keys_defaults_to_jump() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.tab_digit_keys, TabDigitKeys::Jump);
    }

    #[test]
    fn tab_digit_keys_parses_cycle() {
        let (cfg, _) = resolve_str(
            r##"
tab_digit_keys = "cycle"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.tab_digit_keys, TabDigitKeys::Cycle);
    }

    #[test]
    fn tab_digit_keys_rejects_unknown() {
        let err = resolve_str(
            r##"
tab_digit_keys = "wiggle"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap_err();
        assert_eq!(err, ResolveError::BadTabDigitKeys("wiggle".to_string()));
    }

    #[test]
    fn density_defaults_to_comfortable() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.density, Density::Comfortable);
    }

    #[test]
    fn density_parses_compact() {
        let (cfg, _) = resolve_str(
            r##"
density = "compact"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.density, Density::Compact);
    }

    #[test]
    fn density_rejects_unknown() {
        let err = resolve_str(
            r##"
density = "roomy"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap_err();
        assert_eq!(err, ResolveError::BadDensity("roomy".to_string()));
    }

    #[test]
    fn trusted_link_schemes_default_empty() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.trusted_link_schemes.is_empty());
    }

    #[test]
    fn trusted_link_schemes_normalise_and_dedupe() {
        let (cfg, _) = resolve_str(
            r##"
trusted_link_schemes = ["x-test", " X-Test: ", "vscode"]
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.trusted_link_schemes, vec!["x-test", "vscode"]);
    }

    #[test]
    fn trusted_link_schemes_refuse_screened_and_malformed() {
        for bad in ["file", "HTTPS", "mailto:", "", "1x", "a b"] {
            let err = resolve_str(&format!(
                "trusted_link_schemes = [{bad:?}]\n[[window]]\ntitle = \"w\"\ncolour = \"#0f8a8a\"\n"
            ))
            .unwrap_err();
            assert_eq!(err, ResolveError::BadLinkScheme(bad.to_string()), "{bad:?}");
        }
    }

    #[test]
    fn sidebar_drag_defaults_to_true() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.sidebar_drag);
    }

    #[test]
    fn sidebar_drag_can_be_disabled() {
        let (cfg, _) = resolve_str(
            r##"
sidebar_drag = false
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.sidebar_drag);
    }

    #[test]
    fn agents_tab_defaults_to_off() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.windows[0].agents_tab);
    }

    #[test]
    fn agents_tab_cascades_global_to_window() {
        let (cfg, _) = resolve_str(
            r##"
agents_tab = true
[[window]]
title = "inherits"
colour = "#0f8a8a"
[[window]]
title = "opts out"
colour = "#0f8a8a"
agents_tab = false
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].agents_tab, "inherits the global");
        assert!(!cfg.windows[1].agents_tab, "window false wins");
    }

    #[test]
    fn open_tabs_section_defaults_to_off() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.windows[0].open_tabs_section);
    }

    #[test]
    fn open_tabs_section_cascades_global_to_window() {
        let (cfg, _) = resolve_str(
            r##"
open_tabs_section = true
[[window]]
title = "inherits"
colour = "#0f8a8a"
[[window]]
title = "opts out"
colour = "#0f8a8a"
open_tabs_section = false
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].open_tabs_section, "inherits the global");
        assert!(!cfg.windows[1].open_tabs_section, "window false wins");
    }

    #[test]
    fn background_tabs_section_defaults_to_on() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].background_tabs_section);
    }

    #[test]
    fn background_tabs_section_cascades_global_to_window() {
        let (cfg, _) = resolve_str(
            r##"
background_tabs_section = false
[[window]]
title = "inherits"
colour = "#0f8a8a"
[[window]]
title = "opts in"
colour = "#0f8a8a"
background_tabs_section = true
"##,
        )
        .unwrap();
        assert!(
            !cfg.windows[0].background_tabs_section,
            "inherits the global"
        );
        assert!(cfg.windows[1].background_tabs_section, "window true wins");
    }

    #[test]
    fn remember_tabs_cascades_global_to_window_and_defaults_off() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "plain"
colour = "#0f8a8a"
[[window]]
title = "opts in"
colour = "#0f8a8a"
remember_tabs = true
"##,
        )
        .unwrap();
        assert!(!cfg.windows[0].remember_tabs, "default off");
        assert!(cfg.windows[1].remember_tabs, "window opts in");

        let (cfg, _) = resolve_str(
            r##"
remember_tabs = true
[[window]]
title = "inherits"
colour = "#0f8a8a"
[[window]]
title = "opts out"
colour = "#0f8a8a"
remember_tabs = false
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].remember_tabs, "inherits the global");
        assert!(!cfg.windows[1].remember_tabs, "window false wins");
    }

    #[test]
    fn open_tabs_section_window_can_opt_in_with_no_global() {
        // The cascade runs both ways: a window turns it on against a default-off global,
        // which is the shape a one-window-of-many opt-in takes.
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "plain"
colour = "#0f8a8a"
[[window]]
title = "opts in"
colour = "#0f8a8a"
open_tabs_section = true
"##,
        )
        .unwrap();
        assert!(!cfg.windows[0].open_tabs_section);
        assert!(cfg.windows[1].open_tabs_section);
    }

    #[test]
    fn auto_update_defaults_to_true() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(cfg.auto_update);
    }

    #[test]
    fn auto_update_can_be_disabled() {
        let (cfg, _) = resolve_str(
            r##"
auto_update = false
[[window]]
title = "w"
colour = "#0f8a8a"
"##,
        )
        .unwrap();
        assert!(!cfg.auto_update);
    }

    #[test]
    fn title_defaults_to_dir_basename() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  dir = "/tmp/alpha"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].title, "alpha");
        assert_eq!(cfg.windows[0].tabs[0].key, "/tmp/alpha");
    }

    #[test]
    fn global_shell_applies_and_cmd_becomes_startup() {
        let (cfg, _) = resolve_str(
            r##"
shell = "zsh"
[[window]]
title = "a"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/x"
[[window]]
title = "b"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/y"
  cmd = "tmux"
"##,
        )
        .unwrap();
        // Every tab runs the cascaded shell (here the global `shell`); a tab's `cmd` is its
        // startup command, run *inside* that shell rather than replacing it.
        assert_eq!(cfg.windows[0].tabs[0].shell, "zsh");
        assert_eq!(cfg.windows[0].tabs[0].startup, None);
        assert_eq!(cfg.windows[1].tabs[0].shell, "zsh");
        assert_eq!(cfg.windows[1].tabs[0].startup.as_deref(), Some("tmux"));

        // shell unset everywhere → built-in shell; empty cmd → no startup command.
        let (cfg2, _) = resolve_str(
            r##"
[[window]]
title = "a"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/x"
  cmd = "   "
"##,
        )
        .unwrap();
        assert_eq!(cfg2.windows[0].tabs[0].shell, DEFAULT_SHELL);
        assert_eq!(cfg2.windows[0].tabs[0].startup, None);
    }

    #[test]
    fn shell_and_cmd_cascade_with_nearest_level_winning() {
        let (cfg, _) = resolve_str(
            r##"
shell = "fish"
cmd = "global-cmd"
[[window]]
title = "work"
colour = "#000000"
shell = "zsh"
cmd = "amux"
  [[window.tab]]
  title = "inherits"
  dir = "/tmp/a"
  [[window.tab]]
  title = "overrides"
  dir = "/tmp/b"
  shell = "bash"
  cmd = "vim"
  [[window.tab]]
  title = "opts-out"
  dir = "/tmp/c"
  cmd = ""
[[window]]
title = "plain"
colour = "#000000"
  [[window.tab]]
  title = "from-global"
  dir = "/tmp/d"
"##,
        )
        .unwrap();
        let work = &cfg.windows[0].tabs;
        // No tab-level value → inherit the window's shell + cmd.
        assert_eq!(work[0].shell, "zsh");
        assert_eq!(work[0].startup.as_deref(), Some("amux"));
        // Tab-level values win over the window's.
        assert_eq!(work[1].shell, "bash");
        assert_eq!(work[1].startup.as_deref(), Some("vim"));
        // `cmd = ""` opts out of the inherited command (bare shell), but shell still cascades.
        assert_eq!(work[2].shell, "zsh");
        assert_eq!(work[2].startup, None);
        // A window that sets neither inherits the global shell + cmd.
        let plain = &cfg.windows[1].tabs[0];
        assert_eq!(plain.shell, "fish");
        assert_eq!(plain.startup.as_deref(), Some("global-cmd"));
    }

    #[test]
    fn empty_shell_opts_out_to_default_not_inherited() {
        // `shell = ""` is *set* (empty), so — exactly like `cmd = ""` — it opts the
        // tab out of inheriting the window's shell rather than falling through to it.
        // With nothing left in the cascade it resets to DEFAULT_SHELL, NOT "zsh".
        // Locks the asymmetric-looking semantics so a future "empty inherits" change
        // can't slip through (the `cmd = ""` case already has this guard).
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
shell = "zsh"
  [[window.tab]]
  title = "opts-out"
  dir = "/tmp/a"
  shell = ""
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].shell, DEFAULT_SHELL);
    }

    #[test]
    fn window_level_empty_opts_out_of_global() {
        // The opt-out (`= ""` resets to None) must fire at the *window* level too, not
        // just the tab level: a window `shell`/`cmd = ""` opts the whole window out of
        // the global value rather than inheriting it. A tab under it that sets neither
        // then sees DEFAULT_SHELL / no startup, not the global "fish"/"global-cmd".
        let (cfg, _) = resolve_str(
            r##"
shell = "fish"
cmd = "global-cmd"
[[window]]
title = "bare"
colour = "#000000"
shell = ""
cmd = ""
  [[window.tab]]
  dir = "/tmp/a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].shell, DEFAULT_SHELL);
        assert_eq!(cfg.windows[0].tabs[0].startup, None);
    }

    #[test]
    fn nonexistent_dir_is_warning_not_error() {
        let (cfg, warns) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  dir = "/no/such/path/zzz"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs.len(), 1);
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].window, "work");
        assert!(warns[0].message.contains("does not exist"));
    }

    #[test]
    fn duplicate_window_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "dup"
colour = "#000000"
[[window]]
title = "dup"
colour = "#000000"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::DuplicateTitle("dup".into()))
        );
    }

    #[test]
    fn duplicate_tab_title_with_different_dirs_is_no_longer_an_error() {
        // Titles are a pure display label now — two tabs may share a title as long
        // as their identities (id-else-dir) differ.
        let (cfg, _w) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  title = "same"
  dir = "/tmp/a"
  [[window.tab]]
  title = "same"
  dir = "/tmp/b"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].title, "same");
        assert_eq!(cfg.windows[0].tabs[1].title, "same");
        assert_eq!(cfg.windows[0].tabs[0].key, "/tmp/a");
        assert_eq!(cfg.windows[0].tabs[1].key, "/tmp/b");
    }

    #[test]
    fn same_basename_over_different_dirs_is_no_longer_an_error() {
        // Two tabs in different dirs but the same basename and no explicit title both
        // default to that basename — that's fine now: identity is the dir, not the
        // title, so the shared default title doesn't collide.
        let (cfg, _w) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  dir = "/a/alpha"
  [[window.tab]]
  dir = "/b/alpha"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].title, "alpha");
        assert_eq!(cfg.windows[0].tabs[1].title, "alpha");
        assert_eq!(cfg.windows[0].tabs[0].key, "/a/alpha");
        assert_eq!(cfg.windows[0].tabs[1].key, "/b/alpha");
    }

    #[test]
    fn empty_dir_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  dir = "   "
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::EmptyDir {
                window: "work".into()
            }
        );
    }

    #[test]
    fn bad_colour_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
colour = "teal"
"##,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ResolveError::Window(WindowError::BadColour { .. })
        ));
    }

    #[test]
    fn root_dir_without_title_gets_nonempty_title() {
        let (cfg, _warns) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  dir = "/"
"##,
        )
        .unwrap();
        let tab = &cfg.windows[0].tabs[0];
        assert_eq!(tab.title, "/");
        assert_eq!(tab.key, "/");
        assert!(!tab.title.is_empty());
    }

    #[test]
    fn tilde_in_dir_expands_to_home() {
        let (cfg, _warns) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  dir = "~/some/deep/path"
"##,
        )
        .unwrap();
        let home = dirs::home_dir().unwrap();
        let tab = &cfg.windows[0].tabs[0];
        assert_eq!(tab.dir, home.join("some/deep/path"));
        assert_eq!(tab.title, "path"); // basename of the expanded dir
    }

    #[test]
    fn empty_window_title_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "  "
colour = "#000000"
"##,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ResolveError::Window(WindowError::EmptyTitle { index: 0 })
        ));
    }

    #[test]
    fn empty_explicit_tab_title_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  title = ""
  dir = "/tmp/a"
"##,
        )
        .unwrap_err();
        assert!(matches!(err, ResolveError::EmptyTabTitle { .. }));
    }

    #[test]
    fn loose_then_grouped_tabs_flatten_in_order_with_group_tags() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  title = "notes"
  dir = "/tmp/notes"
  [[window.group]]
  name = "frontend"
    [[window.group.tab]]
    title = "web"
    dir = "/tmp/web"
  [[window.group]]
  name = "backend"
    [[window.group.tab]]
    title = "api"
    dir = "/tmp/api"
"##,
        )
        .unwrap();
        let tabs = &cfg.windows[0].tabs;
        // Flat order: loose first, then groups in file order.
        let order: Vec<(&str, Option<&str>)> = tabs
            .iter()
            .map(|t| (t.title.as_str(), t.group.as_deref()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("notes", None),
                ("web", Some("frontend")),
                ("api", Some("backend")),
            ]
        );
    }

    #[test]
    fn empty_group_name_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.group]]
  name = "  "
    [[window.group.tab]]
    dir = "/tmp/a"
"##,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ResolveError::Window(WindowError::EmptyGroupName(_))
        ));
    }

    #[test]
    fn duplicate_group_name_is_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.group]]
  name = "dup"
    [[window.group.tab]]
    title = "a"
    dir = "/tmp/a"
  [[window.group]]
  name = "dup"
    [[window.group.tab]]
    title = "b"
    dir = "/tmp/b"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::DuplicateGroupName {
                window: "work".into(),
                group: "dup".into()
            })
        );
    }

    #[test]
    fn duplicate_title_across_loose_and_group_is_no_longer_an_error() {
        // A loose tab and a grouped tab may share a title now — identity is window-wide
        // id-else-dir, and titles aren't part of it.
        let (cfg, _w) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  title = "same"
  dir = "/tmp/a"
  [[window.group]]
  name = "g"
    [[window.group.tab]]
    title = "same"
    dir = "/tmp/b"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].title, "same");
        assert_eq!(cfg.windows[0].tabs[1].title, "same");
        assert_eq!(cfg.windows[0].tabs[0].key, "/tmp/a");
        assert_eq!(cfg.windows[0].tabs[1].key, "/tmp/b");
    }

    #[test]
    fn loose_tab_has_no_group() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "work"
colour = "#0f8a8a"
  [[window.tab]]
  dir = "/tmp/alpha"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].group, None);
    }

    #[test]
    fn probe_cascades_with_nearest_level_winning() {
        let (cfg, _) = resolve_str(
            r##"
probe = "global-probe"
[[window]]
title = "work"
colour = "#000000"
probe = "win-probe"
  [[window.tab]]
  title = "inherits"
  dir = "/tmp/a"
  [[window.tab]]
  title = "overrides"
  dir = "/tmp/b"
  probe = "tab-probe"
  [[window.tab]]
  title = "opts-out"
  dir = "/tmp/c"
  probe = ""
[[window]]
title = "plain"
colour = "#000000"
  [[window.tab]]
  title = "from-global"
  dir = "/tmp/d"
"##,
        )
        .unwrap();
        let work = &cfg.windows[0].tabs;
        assert_eq!(work[0].probe.as_deref(), Some("win-probe")); // inherit window
        assert_eq!(work[1].probe.as_deref(), Some("tab-probe")); // tab wins
        assert_eq!(work[2].probe, None); // `probe = ""` opts out
        assert_eq!(
            cfg.windows[1].tabs[0].probe.as_deref(),
            Some("global-probe")
        );
    }

    #[test]
    fn probe_unset_everywhere_is_none() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].probe, None);
    }

    #[test]
    fn empty_config_is_what_an_empty_file_resolves_to() {
        let (from_file, _) = resolve_str("").unwrap();
        assert_eq!(Config::empty(), from_file);
        assert!(Config::empty().windows.is_empty());
    }

    #[test]
    fn probe_interval_defaults_to_5_and_parses() {
        let (def, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
"##,
        )
        .unwrap();
        assert_eq!(def.probe_interval, 5);

        let (set, _) = resolve_str(
            r##"
probe_interval = 0
[[window]]
title = "w"
colour = "#000000"
"##,
        )
        .unwrap();
        assert_eq!(set.probe_interval, 0);
    }

    #[test]
    fn missing_colour_uses_neutral_default() {
        let cfg = resolve(
            parse(
                r##"
[[window]]
title = "work"
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap()
        .0;
        assert_eq!(cfg.windows[0].colour, super::DEFAULT_COLOUR);
    }

    #[test]
    fn window_size_defaults_to_1500x1000() {
        let cfg = resolve(
            parse(
                r##"
[[window]]
title = "work"
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap()
        .0;
        assert_eq!((cfg.windows[0].width, cfg.windows[0].height), (1500, 1000));
    }

    #[test]
    fn explicit_window_size_is_used() {
        let cfg = resolve(
            parse(
                r##"
[[window]]
title = "work"
width = 1200
height = 800
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap()
        .0;
        assert_eq!((cfg.windows[0].width, cfg.windows[0].height), (1200, 800));
    }

    #[test]
    fn zero_window_size_errors() {
        let err = resolve(
            parse(
                r##"
[[window]]
title = "work"
width = 0
height = 800
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::ZeroSize("work".into()))
        );
    }

    #[test]
    fn zero_window_height_errors() {
        let err = resolve(
            parse(
                r#"
[[window]]
title = "work"
width = 1200
height = 0
  [[window.tab]]
  dir = "/tmp"
"#,
            )
            .unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::ZeroSize("work".into()))
        );
    }

    #[test]
    fn kill_cascades_and_opts_out() {
        let raw = crate::raw::parse(
            r##"
kill = "global-kill {dir}"

[[window]]
title = "w"
colour = "#0f8a8a"
kill = "win-kill"

  [[window.tab]]
  dir = "/tmp/a"
  title = "inherits-window"

  [[window.tab]]
  dir = "/tmp/b"
  title = "own-kill"
  kill = "tab-kill {title}"

  [[window.tab]]
  dir = "/tmp/c"
  title = "opts-out"
  kill = ""

[[window]]
title = "w2"
colour = "#0f8a8a"

  [[window.tab]]
  dir = "/tmp"
  title = "inherits-global"
"##,
        )
        .unwrap();
        let (cfg, _) = resolve(raw).unwrap();
        let tabs = &cfg.windows[0].tabs;
        // window level wins over global when the tab is silent
        assert_eq!(tabs[0].kill.as_deref(), Some("win-kill"));
        // tab level wins over window
        assert_eq!(tabs[1].kill.as_deref(), Some("tab-kill {title}"));
        // explicit "" opts the tab out of the inherited window/global value
        assert_eq!(tabs[2].kill, None);
        // global reaches a tab when no window/tab level is set — exercises the
        // `Globals::kill` threading directly (w1 masks it with a window-level kill).
        // The cascaded value is stored raw; `{dir}` is substituted at run time, not here.
        assert_eq!(
            cfg.windows[1].tabs[0].kill.as_deref(),
            Some("global-kill {dir}")
        );
    }

    #[test]
    fn suspend_cascades_independently_of_kill() {
        let (cfg, _) = resolve_str(
            r##"
suspend = "global-suspend"
kill = "global-kill"

[[window]]
title = "w"
suspend = "win-suspend"

  [[window.tab]]
  dir = "/tmp/a"

  [[window.tab]]
  dir = "/tmp/b"
  suspend = ""

  [[window.root]]
  dir = "/tmp"
  suspend = "root-suspend"

[[window]]
title = "w2"

  [[window.tab]]
  dir = "/tmp"
"##,
        )
        .unwrap();
        let w = &cfg.windows[0];
        assert_eq!(w.tabs[0].suspend.as_deref(), Some("win-suspend"));
        assert_eq!(w.tabs[0].kill.as_deref(), Some("global-kill"));
        // opting out of suspend leaves kill untouched
        assert_eq!(w.tabs[1].suspend, None);
        assert_eq!(w.tabs[1].kill.as_deref(), Some("global-kill"));
        assert_eq!(w.roots[0].suspend.as_deref(), Some("root-suspend"));
        assert_eq!(
            cfg.windows[1].tabs[0].suspend.as_deref(),
            Some("global-suspend")
        );
    }

    #[test]
    fn kill_defaults_to_none_when_unset_everywhere() {
        let raw = crate::raw::parse(
            r##"
[[window]]
title = "w"
colour = "#0f8a8a"

  [[window.tab]]
  dir = "/tmp"
  title = "t"
"##,
        )
        .unwrap();
        let (cfg, _) = resolve(raw).unwrap();
        assert_eq!(cfg.windows[0].tabs[0].kill, None);
    }

    #[test]
    fn root_cascade_resolves_from_window_and_global() {
        let (cfg, _) = resolve_str(
            r##"
shell = "gsh -l"
probe = "global-probe"

[[window]]
title = "dev"
probe = "win-probe"

  [[window.root]]
  dir = "~/Developer"
  cmd = "run"
"##,
        )
        .unwrap();
        let r = &cfg.windows[0].roots[0];
        assert_eq!(r.name, "Developer"); // defaulted from basename
        assert_eq!(r.depth, 6); // default depth
        assert_eq!(r.shell, "gsh -l"); // from global
        assert_eq!(r.startup.as_deref(), Some("run"));
        assert_eq!(r.probe.as_deref(), Some("win-probe")); // window beats global
        assert!(r.kill.is_none());
    }

    #[test]
    fn root_empty_probe_opts_out_of_inherited() {
        let (cfg, _) = resolve_str(
            r##"
probe = "global-probe"
[[window]]
title = "dev"
  [[window.root]]
  dir = "~/x"
  probe = ""
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].roots[0].probe.is_none());
    }

    #[test]
    fn root_name_collides_with_group_name_errors() {
        let err = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.group]]
  name = "shared"
    [[window.group.tab]]
    dir = "~/a"
  [[window.root]]
  name = "shared"
  dir = "~/b"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::DuplicateSection {
                window: "dev".into(),
                name: "shared".into()
            }
        );
    }

    #[test]
    fn root_bad_depth_errors() {
        let err = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.root]]
  dir = "~/x"
  depth = 0
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::InvalidRootDepth {
                window: "dev".into(),
                depth: 0
            }
        );
    }

    #[test]
    fn root_empty_dir_errors() {
        let err = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.root]]
  dir = ""
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::EmptyRootDir {
                window: "dev".into()
            }
        );
    }

    #[test]
    fn root_empty_name_errors() {
        let err = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.root]]
  name = ""
  dir = "~/x"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::EmptyRootName {
                window: "dev".into()
            }
        );
    }

    #[test]
    fn root_missing_dir_warns_not_errors() {
        let (cfg, warnings) = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.root]]
  dir = "/no/such/warden-root-xyz"
"##,
        )
        .unwrap();
        // The root still resolves (the tree just scans nothing); a missing dir is a
        // warning, mirroring a missing tab dir.
        assert_eq!(cfg.windows[0].roots.len(), 1);
        assert!(warnings
            .iter()
            .any(|w| w.message.contains("root dir does not exist")));
    }

    #[test]
    fn root_unreadable_dir_warns() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("warden-locked-root-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = resolve_str(&format!(
            "[[window]]\ntitle = \"dev\"\n  [[window.root]]\n  dir = \"{}\"\n",
            dir.display()
        ));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let (_cfg, warnings) = got.unwrap();
        assert!(warnings
            .iter()
            .any(|w| w.message.starts_with("root dir can't be read:")));
    }

    #[test]
    fn root_vs_root_duplicate_name_errors() {
        let err = resolve_str(
            r##"
[[window]]
title = "dev"
  [[window.root]]
  name = "dup"
  dir = "~/a"
  [[window.root]]
  name = "dup"
  dir = "~/b"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::DuplicateSection {
                window: "dev".into(),
                name: "dup".into()
            }
        );
    }

    #[test]
    fn present_invalid_colour_still_errors() {
        let err = resolve(
            parse(
                r##"
[[window]]
title = "work"
colour = "not-a-colour"
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ResolveError::Window(WindowError::BadColour { .. })
        ));
    }

    // Window titles are validated for emptiness after trimming, so they must also be
    // deduped and stored trimmed — otherwise a trailing-space typo ("work" vs "work ")
    // slips past uniqueness as a distinct key, and later fixing the space reads as a
    // Window title change → destructive (close+reopen). Tab titles are trimmed the same
    // way for display, but don't feed identity — see the dir-collision test below.

    #[test]
    fn window_titles_differing_only_by_whitespace_collide() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
  [[window.tab]]
  dir = "/tmp"

[[window]]
title = "work "
  [[window.tab]]
  dir = "/tmp"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::DuplicateTitle("work".into()))
        );
    }

    #[test]
    fn tabs_sharing_a_dir_without_id_collide_regardless_of_title() {
        // Both tabs resolve to the same dir "/tmp", so their identity (id-else-dir)
        // collides — independent of the (here-irrelevant) title whitespace difference.
        let err = resolve_str(
            r##"
[[window]]
title = "work"
  [[window.tab]]
  title = "api"
  dir = "/tmp"
  [[window.tab]]
  title = "api "
  dir = "/tmp"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::DuplicateTabIdentity {
                window: "work".into(),
                identity: "/tmp".into(),
            }
        );
    }

    #[test]
    fn explicit_title_is_stored_trimmed() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "  work  "
  [[window.tab]]
  title = "  api  "
  dir = "/tmp"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].title, "work");
        assert_eq!(cfg.windows[0].tabs[0].title, "api");
        assert_eq!(cfg.windows[0].tabs[0].key, "/tmp");
    }

    #[test]
    fn section_names_differing_only_by_whitespace_collide() {
        let err = resolve_str(
            r##"
[[window]]
title = "work"
  [[window.group]]
  name = "backend"
    [[window.group.tab]]
    dir = "/tmp"
  [[window.group]]
  name = "backend "
    [[window.group.tab]]
    dir = "/tmp"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::Window(WindowError::DuplicateGroupName {
                window: "work".into(),
                group: "backend".into(),
            })
        );
    }

    #[test]
    fn open_on_start_defaults_to_true() {
        let cfg = resolve(
            parse(
                r##"
[[window]]
title = "work"
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap()
        .0;
        assert!(cfg.windows[0].open_on_start);
    }

    #[test]
    fn open_on_start_explicit_false_and_true() {
        let cfg = resolve(
            parse(
                r##"
[[window]]
title = "a"
open_on_start = false
  [[window.tab]]
  dir = "/tmp"

[[window]]
title = "b"
open_on_start = true
  [[window.tab]]
  dir = "/tmp"
"##,
            )
            .unwrap(),
        )
        .unwrap()
        .0;
        assert!(!cfg.windows[0].open_on_start);
        assert!(cfg.windows[1].open_on_start);
    }

    #[test]
    fn identity_is_dir_when_no_id_and_titles_may_repeat() {
        // Two tabs, same title, different dirs → both resolve (titles need not be unique),
        // keys are the normalized dirs.
        let (cfg, _w) = resolve(
            parse(
                r##"
[[window]]
title = "w"
  [[window.tab]]
  title = "same"
  dir = "/tmp/a"
  [[window.tab]]
  title = "same"
  dir = "/tmp/b"
"##,
            )
            .unwrap(),
        )
        .unwrap();
        let keys: Vec<&str> = cfg.windows[0].tabs.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, vec!["/tmp/a", "/tmp/b"]);
        assert_eq!(cfg.windows[0].tabs[0].id, None);
    }

    #[test]
    fn duplicate_dir_without_id_is_an_error() {
        let err = resolve(
            parse(
                r##"
[[window]]
title = "w"
  [[window.tab]]
  dir = "/tmp/a"
  [[window.tab]]
  dir = "/tmp/a"
"##,
            )
            .unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::DuplicateTabIdentity {
                window: "w".into(),
                identity: "/tmp/a".into()
            }
        );
    }

    #[test]
    fn explicit_ids_disambiguate_a_shared_dir() {
        let (cfg, _w) = resolve(
            parse(
                r##"
[[window]]
title = "w"
  [[window.tab]]
  id = "server"
  dir = "/tmp/a"
  [[window.tab]]
  id = "shell"
  dir = "/tmp/a"
"##,
            )
            .unwrap(),
        )
        .unwrap();
        let keys: Vec<&str> = cfg.windows[0].tabs.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, vec!["server", "shell"]);
    }

    #[test]
    fn empty_id_falls_back_to_dir() {
        let (cfg, _w) = resolve(
            parse(
                r##"
[[window]]
title = "w"
  [[window.tab]]
  id = ""
  dir = "/tmp/a/"
"##,
            )
            .unwrap(),
        )
        .unwrap();
        // empty id = unset; trailing slash normalized away.
        assert_eq!(cfg.windows[0].tabs[0].key, "/tmp/a");
        assert_eq!(cfg.windows[0].tabs[0].id, None);
    }

    #[test]
    fn apply_resume_swaps_program_only() {
        assert_eq!(
            apply_resume(Some("wrapper"), "agent --resume X"),
            "wrapper --resume X"
        );
    }

    #[test]
    fn apply_resume_none_keeps_report() {
        assert_eq!(apply_resume(None, "agent --resume X"), "agent --resume X");
    }

    #[test]
    fn apply_resume_keeps_quoted_args() {
        assert_eq!(
            apply_resume(Some("wrapper"), "agent resume 'a b'"),
            "wrapper resume 'a b'"
        );
    }

    #[test]
    fn apply_resume_edge_shapes() {
        assert_eq!(apply_resume(Some("wrapper"), "agent"), "wrapper");
        assert_eq!(
            apply_resume(Some("wrapper"), "  agent  resume"),
            "  wrapper  resume"
        );
        assert_eq!(apply_resume(Some("wrapper"), ""), "");
        assert_eq!(apply_resume(Some("wrapper"), "  \t"), "  \t");
    }

    #[test]
    fn resume_cascades_like_cmd() {
        let (cfg, _) = resolve_str(
            r##"
resume = "global-resume"
[[window]]
title = "work"
colour = "#000000"
resume = "win-resume"
  [[window.tab]]
  title = "inherits"
  dir = "/tmp/a"
  [[window.tab]]
  title = "overrides"
  dir = "/tmp/b"
  resume = "tab-resume"
  [[window.tab]]
  title = "opts-out"
  dir = "/tmp/c"
  resume = ""
  [[window.group]]
  name = "g"
    [[window.group.tab]]
    title = "grouped"
    dir = "/tmp/g"
  [[window.root]]
  dir = "/tmp/roots"
  resume = "root-resume"
  [[window.root]]
  name = "plain-root"
  dir = "/tmp/roots2"
[[window]]
title = "plain"
colour = "#000000"
  [[window.tab]]
  title = "from-global"
  dir = "/tmp/d"
"##,
        )
        .unwrap();
        let work = &cfg.windows[0];
        assert_eq!(work.tabs[0].resume.as_deref(), Some("win-resume"));
        assert_eq!(work.tabs[1].resume.as_deref(), Some("tab-resume"));
        assert_eq!(work.tabs[2].resume, None);
        assert_eq!(
            work.tabs[3].resume.as_deref(),
            Some("win-resume"),
            "groups add no cascade level"
        );
        assert_eq!(work.roots[0].resume.as_deref(), Some("root-resume"));
        assert_eq!(work.roots[1].resume.as_deref(), Some("win-resume"));
        assert_eq!(
            cfg.windows[1].tabs[0].resume.as_deref(),
            Some("global-resume")
        );
    }

    #[test]
    fn split_cascades_per_key_nearest_level_winning() {
        let (cfg, _) = resolve_str(
            r##"
[split]
side = "left"
size = 0.3
cmd = "scratch-global"
[[window]]
title = "work"
colour = "#000000"
  [[window.tab]]
  title = "inherits"
  dir = "/tmp/a"
  [[window.tab]]
  title = "overrides"
  dir = "/tmp/b"
  [window.tab.split]
  size = 0.4
  [[window.tab]]
  title = "opts-out"
  dir = "/tmp/c"
  split = false
  [[window.tab]]
  title = "enabled"
  dir = "/tmp/d"
  split = true
[[window]]
title = "plain"
colour = "#000000"
split = false
  [[window.tab]]
  title = "window-opted-out"
  dir = "/tmp/e"
"##,
        )
        .unwrap();
        let work = &cfg.windows[0].tabs;
        let inherited = work[0].split.as_ref().unwrap();
        assert_eq!(inherited.side, SplitSide::Left);
        assert_eq!(inherited.size, 0.3);
        assert_eq!(inherited.scratch_startup(), Some("scratch-global"));
        let own = work[1].split.as_ref().unwrap();
        assert_eq!(own.side, SplitSide::Left);
        assert_eq!(own.size, 0.4);
        assert_eq!(own.scratch_startup(), Some("scratch-global"));
        assert_eq!(work[2].split, None, "split = false opts the tab out");
        let on = work[3].split.as_ref().unwrap();
        assert_eq!(
            (on.side, on.size, on.scratch_startup()),
            (SplitSide::Left, 0.3, Some("scratch-global")),
            "split = true inherits every key"
        );
        assert_eq!(
            cfg.windows[1].tabs[0].split, None,
            "a window-level false opts every tab out"
        );
    }

    /// First tab of the only window of `toml`.
    fn tab_split(toml: &str) -> Option<Split> {
        resolve_str(toml).unwrap().0.windows[0].tabs[0]
            .split
            .clone()
    }

    #[test]
    fn tab_size_only_inherits_window_side_and_cmd() {
        let s = tab_split(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [window.split]
  side = "left"
  size = 0.3
  cmd = "x"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  size = 0.25
"##,
        )
        .unwrap();
        assert_eq!(
            (s.side, s.size, s.scratch_startup()),
            (SplitSide::Left, 0.25, Some("x"))
        );
    }

    #[test]
    fn tab_cmd_replaces_window_pane_stack() {
        let s = tab_split(
            r##"
[[window]]
title = "w"
colour = "#000000"
server = "s"
  [[window.split.pane]]
  cmd = "a"
  [[window.split.pane]]
  cmd = "b"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  cmd = "c"
"##,
        )
        .unwrap();
        assert_eq!(
            s.panes,
            vec![StackPane {
                size: 1.0,
                startup: Some("c".into())
            }]
        );
    }

    #[test]
    fn split_true_inherits_every_key() {
        let s = tab_split(
            r##"
[split]
side = "left"
size = 0.3
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  split = true
"##,
        )
        .unwrap();
        assert_eq!((s.side, s.size), (SplitSide::Left, 0.3));
    }

    #[test]
    fn split_false_opts_out_despite_parent_keys() {
        let s = tab_split(
            r##"
[split]
side = "left"
size = 0.3
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  split = false
"##,
        );
        assert_eq!(s, None);
    }

    #[test]
    fn nearer_true_reenables_after_farther_false() {
        let s = tab_split(
            r##"
[[window]]
title = "w"
colour = "#000000"
split = false
  [[window.tab]]
  dir = "/tmp/a"
  split = true
"##,
        )
        .unwrap();
        assert_eq!(
            (s.side, s.size, s.scratch_startup()),
            (SplitSide::Right, DEFAULT_SPLIT_SIZE, None)
        );
    }

    #[test]
    fn unset_keys_at_every_level_use_defaults() {
        let s = tab_split(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  size = 0.4
"##,
        )
        .unwrap();
        assert_eq!(
            (s.side, s.size, s.scratch_startup()),
            (SplitSide::Right, 0.4, None)
        );
    }

    #[test]
    fn split_cmd_empty_is_bare_shell_and_root_cascades_root_window_global() {
        let (cfg, _) = resolve_str(
            r##"
[split]
cmd = "scratch-global"
[[window]]
title = "work"
colour = "#000000"
  [window.split]
  cmd = ""
  [[window.root]]
  dir = "/tmp/roots"
  [window.root.split]
  side = "left"
"##,
        )
        .unwrap();
        let root = cfg.windows[0].roots[0].split.as_ref().unwrap();
        assert_eq!(root.side, SplitSide::Left);
        assert_eq!(
            root.scratch_startup(),
            None,
            "the window's empty cmd is the nearest cmd → bare shell"
        );
    }

    #[test]
    fn split_validation_rejects_bad_side_and_size() {
        let bad_side = resolve_str(
            r##"
[split]
side = "top"
[[window]]
title = "w"
colour = "#000000"
"##,
        );
        assert_eq!(
            bad_side.unwrap_err(),
            ResolveError::BadSplitSide("top".into())
        );
        let bad_size = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  size = 0.95
"##,
        );
        assert_eq!(bad_size.unwrap_err(), ResolveError::BadSplitSize(0.95));
    }

    #[test]
    fn no_split_anywhere_resolves_none() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].split, None);
    }

    #[test]
    fn split_size_nan_is_rejected() {
        // NaN != NaN, so the error has to be matched structurally rather than compared by
        // equality — a naive `assert_eq!` against `BadSplitSize(f64::NAN)` would never pass.
        let err = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  size = nan
"##,
        )
        .unwrap_err();
        assert!(
            matches!(err, ResolveError::BadSplitSize(n) if n.is_nan()),
            "expected BadSplitSize(NaN), got {err:?}"
        );
    }

    #[test]
    fn split_side_is_trimmed_before_matching() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  side = " left "
"##,
        )
        .unwrap();
        assert_eq!(
            cfg.windows[0].tabs[0].split.as_ref().unwrap().side,
            SplitSide::Left
        );
    }

    #[test]
    fn root_inherits_window_opt_out_over_global_split() {
        let (cfg, _) = resolve_str(
            r##"
[split]
side = "left"
size = 0.3
[[window]]
title = "w"
colour = "#000000"
split = false
  [[window.root]]
  dir = "/tmp/roots"
"##,
        )
        .unwrap();
        assert_eq!(
            cfg.windows[0].roots[0].split, None,
            "a window-level false opts a root out too, over the global table"
        );
    }
    #[test]
    fn server_cascades_tab_over_window_over_global() {
        let (cfg, _) = resolve_str(
            r#"
server = "g"
[[window]]
title = "a"
server = "w"
  [[window.tab]]
  title = "own"
  dir = "/x"
  server = "t"
  [[window.tab]]
  title = "win"
  dir = "/y"
[[window]]
title = "b"
  [[window.tab]]
  title = "glob"
  dir = "/z"
"#,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].server.as_deref(), Some("t"));
        assert_eq!(cfg.windows[0].tabs[1].server.as_deref(), Some("w"));
        assert_eq!(cfg.windows[1].tabs[0].server.as_deref(), Some("g"));
    }

    #[test]
    fn blank_server_opts_out() {
        let (cfg, _) = resolve_str(
            r#"
[[window]]
title = "a"
server = "local"
  [[window.tab]]
  title = "t"
  dir = "/x"
  server = ""
"#,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].server, None);
    }

    #[test]
    fn server_is_trimmed_and_local_is_case_insensitive() {
        let (cfg, warnings) = resolve_str(
            r#"
[[window]]
title = "a"
  [[window.tab]]
  title = "t"
  dir = "~/warden-no-such-dir-xyz"
  server = " Local "
  [[window.tab]]
  title = "u"
  dir = "/x"
  server = " remote-host "
  [[window.root]]
  name = "projects"
  dir = "/srv/warden-no-such-root-xyz"
  server = "LOCAL"
"#,
        )
        .unwrap();
        let tabs = &cfg.windows[0].tabs;
        assert_eq!(tabs[0].server.as_deref(), Some(LOCAL_SERVER));
        assert_ne!(
            tabs[0].dir,
            PathBuf::from("~/warden-no-such-dir-xyz"),
            "a local tab's dir still expands"
        );
        assert_eq!(tabs[1].server.as_deref(), Some("remote-host"));
        assert_eq!(cfg.windows[0].roots.len(), 1, "a LOCAL root is discovered");
        assert_eq!(
            cfg.windows[0].roots[0].server.as_deref(),
            Some(LOCAL_SERVER)
        );
        assert!(!warnings.iter().any(|w| w.message.contains("remote roots")));
    }

    #[test]
    fn remote_dir_keeps_tilde_and_skips_missing_warning() {
        let (cfg, warnings) = resolve_str(
            r#"
[[window]]
title = "a"
  [[window.tab]]
  title = "t"
  dir = "~/proj"
  server = "remote-host"
"#,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].tabs[0].dir, PathBuf::from("~/proj"));
        assert!(!warnings
            .iter()
            .any(|w| w.message.contains("dir does not exist")));
    }

    #[test]
    fn local_server_dir_still_expands_and_warns() {
        let (cfg, warnings) = resolve_str(
            r#"
[[window]]
title = "a"
  [[window.tab]]
  title = "t"
  dir = "~/warden-no-such-dir-xyz"
  server = "local"
"#,
        )
        .unwrap();
        assert_ne!(
            cfg.windows[0].tabs[0].dir,
            PathBuf::from("~/warden-no-such-dir-xyz")
        );
        assert!(warnings
            .iter()
            .any(|w| w.message.contains("dir does not exist")));
    }

    #[test]
    fn remote_root_is_warned_and_skipped() {
        let (cfg, warnings) = resolve_str(
            r#"
[[window]]
title = "a"
  [[window.root]]
  name = "projects"
  dir = "/srv/projects"
  server = "remote-host"
"#,
        )
        .unwrap();
        assert!(cfg.windows[0].roots.is_empty());
        assert!(warnings.iter().any(|w| w.message
            == "root \"projects\": server must be \"local\" (remote roots aren't discovered yet)"));
    }

    #[test]
    fn remote_root_still_validates_its_split() {
        let err = resolve_str(
            r#"
[[window]]
title = "a"
  [[window.root]]
  name = "projects"
  dir = "/srv/projects"
  server = "remote-host"
  [window.root.split]
  size = 5.0
"#,
        )
        .unwrap_err();
        assert_eq!(err, ResolveError::BadSplitSize(5.0));
    }

    #[test]
    fn probe_interval_is_capped() {
        let (cfg, _) = resolve_str("probe_interval = 9223372036854775807\n").unwrap();
        assert_eq!(cfg.probe_interval, PROBE_INTERVAL_MAX);
    }

    fn stack_of(split_toml: &str) -> Result<Vec<StackPane>, ResolveError> {
        let (cfg, _) = resolve_str(&format!(
            "[[window]]\ntitle = \"w\"\ncolour = \"#000000\"\n  [[window.tab]]\n  dir = \"/tmp/a\"\n  server = \"local\"\n  [window.tab.split]\n{split_toml}"
        ))?;
        Ok(cfg.windows[0].tabs[0].split.clone().unwrap().panes)
    }

    fn sizes(p: &[StackPane]) -> Vec<f64> {
        p.iter().map(|p| p.size).collect()
    }

    fn assert_sizes(p: &[StackPane], want: &[f64]) {
        let got = sizes(p);
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-9, "{got:?} != {want:?}");
        }
    }

    #[test]
    fn split_cmd_is_a_one_pane_stack() {
        let p = stack_of("cmd = \"x\"\n").unwrap();
        assert_eq!(
            p,
            vec![StackPane {
                size: 1.0,
                startup: Some("x".into())
            }]
        );
    }

    #[test]
    fn pane_stack_shares_remainder() {
        let p = stack_of(
            "[[window.tab.split.pane]]\nsize = 0.15\n[[window.tab.split.pane]]\nsize = 0.15\n[[window.tab.split.pane]]\nsize = 0.1\n[[window.tab.split.pane]]\n",
        )
        .unwrap();
        assert_sizes(&p, &[0.15, 0.15, 0.1, 0.6]);
    }

    #[test]
    fn two_unsized_share_equally() {
        let p = stack_of(
            "[[window.tab.split.pane]]\nsize = 0.2\n[[window.tab.split.pane]]\n[[window.tab.split.pane]]\n",
        )
        .unwrap();
        assert_sizes(&p, &[0.2, 0.4, 0.4]);
    }

    #[test]
    fn all_sized_normalise() {
        let p = stack_of(
            "[[window.tab.split.pane]]\nsize = 0.2\n[[window.tab.split.pane]]\nsize = 0.2\n",
        )
        .unwrap();
        assert_sizes(&p, &[0.5, 0.5]);
    }

    #[test]
    fn cmd_and_pane_conflict() {
        assert_eq!(
            stack_of("cmd = \"x\"\n[[window.tab.split.pane]]\n").unwrap_err(),
            ResolveError::SplitCmdAndPanes
        );
    }

    #[test]
    fn nine_panes_rejected() {
        let toml = "[[window.tab.split.pane]]\n".repeat(9);
        assert_eq!(stack_of(&toml).unwrap_err(), ResolveError::TooManyPanes(9));
    }

    #[test]
    fn pane_size_out_of_range() {
        assert_eq!(
            stack_of("[[window.tab.split.pane]]\nsize = 0.95\n").unwrap_err(),
            ResolveError::BadPaneSize(0.95)
        );
    }

    #[test]
    fn pane_sizes_overflow() {
        assert_eq!(
            stack_of(
                "[[window.tab.split.pane]]\nsize = 0.9\n[[window.tab.split.pane]]\nsize = 0.08\n[[window.tab.split.pane]]\n"
            )
            .unwrap_err(),
            ResolveError::PaneSizesOverflow
        );
    }

    #[test]
    fn all_sized_stack_scaled_below_floor_rejected() {
        assert_eq!(
            stack_of(
                "[[window.tab.split.pane]]\nsize = 0.05\n[[window.tab.split.pane]]\nsize = 0.9\n[[window.tab.split.pane]]\nsize = 0.9\n"
            )
            .unwrap_err(),
            ResolveError::PaneSizesOverflow
        );
    }

    #[test]
    fn dir_key_is_lexically_normalised() {
        for (a, b) in [
            ("/tmp/a", "/tmp//a"),
            ("/tmp/a", "/tmp/./a"),
            ("/tmp/a", "/tmp/a//"),
            ("a", "./a"),
            ("~/x", "~/x/."),
        ] {
            assert_eq!(
                normalize_dir_key(Path::new(a)),
                normalize_dir_key(Path::new(b)),
                "{a} vs {b}"
            );
        }
        assert_eq!(normalize_dir_key(Path::new("/")), "/");
        assert_eq!(normalize_dir_key(Path::new("/tmp/../a")), "/tmp/../a");
    }

    const THREE: &str = "  [[window.tab.split.pane]]\n  cmd = \"a\"\n  [[window.tab.split.pane]]\n  cmd = \"b\"\n  [[window.tab.split.pane]]\n  cmd = \"c\"\n";

    fn tab_with_stack(server: &str) -> (Config, Vec<Warning>) {
        resolve_str(&format!(
            "[[window]]\ntitle = \"w\"\ncolour = \"#000000\"\n  [[window.tab]]\n  title = \"t\"\n  dir = \"/tmp/a\"\n{server}{THREE}"
        ))
        .unwrap()
    }

    #[test]
    fn plain_tab_stack_warns_and_keeps_last() {
        let (cfg, warnings) = tab_with_stack("");
        let s = cfg.windows[0].tabs[0].split.as_ref().unwrap();
        assert_eq!(s.panes.len(), 1);
        assert_eq!(s.scratch_startup(), Some("c"));
        assert!(warnings.iter().any(|w| w.message
            == "tab \"t\": stacked scratch panes need a Rex tab (server); using its last pane"));
    }

    #[test]
    fn rex_tab_keeps_whole_stack() {
        let (cfg, warnings) = tab_with_stack("  server = \"local\"\n");
        assert_eq!(
            cfg.windows[0].tabs[0].split.as_ref().unwrap().panes.len(),
            3
        );
        assert!(warnings.iter().all(|w| !w.message.contains("stacked")));
    }

    #[test]
    fn tab_size_only_keeps_window_pane_stack() {
        let s = tab_split(
            r##"
[[window]]
title = "w"
colour = "#000000"
server = "s"
  [[window.split.pane]]
  cmd = "a"
  size = 0.25
  [[window.split.pane]]
  cmd = "b"
  [[window.tab]]
  dir = "/tmp/a"
  [window.tab.split]
  size = 0.3
"##,
        )
        .unwrap();
        assert_eq!(s.size, 0.3);
        let cmds: Vec<_> = s.panes.iter().map(|p| p.startup.as_deref()).collect();
        assert_eq!(cmds, [Some("a"), Some("b")]);
        assert_eq!(s.panes[0].size, 0.25);
    }

    #[test]
    fn root_tab_split_size_inherits_root_and_window() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [window.split]
  side = "left"
  [[window.root]]
  dir = "/tmp/roots"
  cmd = "r"
    [[window.root.tab]]
    dir = "/tmp/roots/proj"
    [window.root.tab.split]
    size = 0.25
"##,
        )
        .unwrap();
        let root = &cfg.windows[0].roots[0];
        assert_eq!(root.overrides.len(), 1);
        let o = &root.overrides[0];
        assert_eq!(o.dir, PathBuf::from("/tmp/roots/proj"));
        assert_eq!(o.startup.as_deref(), Some("r"));
        let s = o.split.as_ref().unwrap();
        assert_eq!((s.side, s.size), (SplitSide::Left, 0.25));
        // The root's own split (window side, default size) is untouched.
        assert_eq!(root.split.as_ref().unwrap().size, DEFAULT_SPLIT_SIZE);
    }

    #[test]
    fn root_tab_for_missing_project_is_a_warning() {
        let (cfg, warnings) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.root]]
  dir = "/tmp/roots"
    [[window.root.tab]]
    dir = "/tmp/roots/definitely-not-here"
    cmd = "x"
"##,
        )
        .unwrap();
        assert_eq!(cfg.windows[0].roots[0].overrides.len(), 1);
        assert!(warnings
            .iter()
            .any(|w| w.message.contains("definitely-not-here")));
    }

    #[test]
    fn root_tab_split_false_opts_out_of_root_split() {
        let (cfg, _) = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.root]]
  dir = "/tmp/roots"
  split = true
    [[window.root.tab]]
    dir = "/tmp/roots/p"
    split = false
"##,
        )
        .unwrap();
        assert!(cfg.windows[0].roots[0].split.is_some());
        assert!(cfg.windows[0].roots[0].overrides[0].split.is_none());
    }

    #[test]
    fn duplicate_root_tab_dir_is_an_error() {
        let err = resolve_str(
            r##"
[[window]]
title = "w"
colour = "#000000"
  [[window.root]]
  name = "R"
  dir = "/tmp/roots"
    [[window.root.tab]]
    dir = "/tmp/roots/p"
    [[window.root.tab]]
    dir = "/tmp/roots/p/"
"##,
        )
        .unwrap_err();
        assert_eq!(
            err,
            ResolveError::DuplicateRootTab {
                window: "w".into(),
                root: "R".into(),
                dir: "/tmp/roots/p".into()
            }
        );
    }
}
