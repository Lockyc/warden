---
type: decision
links:
  - rel: part-of
    to: CLAUDE.md
    note: the watch list for what would make warden better, beside the Rex and libghostty ledger
  - rel: see-also
    to: docs/multiplexer-direction.md
    note: owns Rex, libghostty and protocol news; this doc owns what warden could do with it
research:
  bears-on: >-
    What would make warden better to run coding agents in. Three kinds of find count: a feature of a
    program warden hosts (Claude Code, Codex, Rex) that is off or broken in a warden tab, a Rex or
    libghostty capability warden could use and doesn't, and something a rival does that warden
    doesn't. A find is judged by what the person at the keyboard would notice.
  sources:
    - name: Claude Code release notes
      check: https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md
      note: >-
        read every line newer than the as-of date. The entries worth having name a terminal
        ("in Ghostty and kitty"), a pane, a click or a picture, and a keyword search misses them
    - name: Claude Code features that depend on the terminal's name
      check: scripts/terminal-gates.py "ghostty <version>" "rex <version>", from a folder Claude Code trusts
      note: >-
        a difference between the two runs is a feature switched off in Rex tabs. Rerun it on each new
        Claude Code version. It sees the start screen and mouse movement only
    - name: Codex release notes
      check: gh release list -R openai/codex -L 20 --exclude-pre-releases, then gh release view <tag>
    - name: Rex capabilities warden doesn't use
      check: rex api list against `rg 'com.superlogical|"session\.' crates/warden-app/src/rex`
      note: news of a release is multiplexer-direction.md's; this asks what warden leaves unused
    - name: libghostty actions warden ignores
      check: the "libghostty actions warden still ignores" item in docs/FOLLOWUPS.md against include/ghostty.h
    - name: What people ask of terminals running Claude Code
      check: >-
        gh api -X GET search/issues -f q='repo:anthropics/claude-code is:issue is:open terminal in:title'
        -f sort=reactions
  rivals:
    - name: cmux
      check: >-
        https://raw.githubusercontent.com/manaflow-ai/cmux/main/CHANGELOG.md, and its issues sorted by
        reactions
      note: the closest rival, a Mac app on libghostty. Its GitHub releases are nightly builds, so read the changelog
    - name: Herdr
      check: gh release list -R herdrdev/herdr -L 8, then gh release view; issues sorted by reactions
      note: >-
        the repo moved from ogulcancelik/herdr, and the search API rejects the old name. Previews carry
        no notes
    - name: Rex's own apps
      check: the superlogical MCP's list_feedback for macOS, sorted by votes, and the Mac releases in list_changelog
    - name: Others
      check: web search for new terminals and agent managers since the as-of date
      note: T3 Code, bb, workmux, worktrunk and Zellij are known. They replace the terminal or run inside one
  discover:
    needs: docs/FOLLOWUPS.md
    sources:
      - name: crates.io
        check: https://crates.io/api/v1/crates?q=<need>&sort=recent-updates
        note: needs a user-agent header
      - name: GitHub
        check: gh search repos "<need>" --sort updated -L 20
---

# What would make warden better

The Rex ledger, [`multiplexer-direction.md`](multiplexer-direction.md), records what changed upstream. This one asks what warden should do about it, and what other tools do better. A candidate someone decides to build moves to [`FOLLOWUPS.md`](FOLLOWUPS.md) and leaves this list.

## Candidates

- **Listening ports on an agent's row.** Rex's `com.superlogical.terminal.ports` lists each port a terminal's programs listen on, and `ports_changed` follows it, on the control connection warden already holds. A row could show `:5173` and open it on a click. cmux shows ports in its sidebar. Worth building when agents often start dev servers.
- **Git branch and pull request on a tab.** cmux shows both for each workspace. The branch is one file read in the tab's `dir`. The pull request needs `gh` and a poll. Worth building when several projects sit on branches at once.
- **Undo closing a scratch shell.** ⌘⇧T brings back an agent, but a closed scratch shell is gone. Rex's `client.undo_close` reopens what a client just closed, its programs still running.
- **Worktrees.** 57 votes on Rex's own feedback, and built into Herdr: start an agent in its own git worktree and tidy it up afterwards. cmux also moves its sidebar and new splits into the worktree Claude Code enters. Worth building when agents here run in worktrees.
- **Environment variables per tab.** `env = { … }`, cascading like `cmd`. Rex saves variables given when a terminal is created (`rex split --env`). It would let a config switch on a program's feature for Rex tabs, as images need today, with no shell setup.

## Blocked upstream

- **Pointer shapes in Claude Code.** In a plain tab the pointer changes over text, buttons and links. In a Rex tab it never does, because Claude Code sends the shape (OSC 22) only to a terminal that names itself Ghostty, kitty or foot, and Rex's server answers `rex`. No variable overrides it. Unlock: Claude Code accepts Rex by name.
- **Images in Claude Code, without setup.** Rex tabs draw them once `CLAUDE_CODE_FORCE_TERMINAL_IMAGES=1` is set in the pane's shell before `claude` starts. Set through `--settings`, it did nothing. Unlock for no setup: anthropics/claude-code#112838.

## Declined

- **A built-in browser** (cmux): curator is the browser app beside warden.
- **A global hotkey window** (a top cmux request): `warden://open` bound to a hotkey does it.
- **Forking a conversation into a new tab** (anthropics/claude-code#24123): warden has Fork.
- **Agents that prompt and wait on each other** (Herdr): Rex's CLI and its agent skill do this in any Rex tab, and warden shows the result.

## Status ledger

- **2026-12-22**: first run, on Claude Code 2.1.354, Rex 1.0.1, cmux 0.65.2 and Herdr 0.9.5. Claude Code 2.1.353 added image thumbnails and pointer shapes for terminals it knows by name. Both were off in Rex tabs. Images work with the variable, checked in a Rex tab. Codex 0.176.0 to 0.179.0 has nothing a warden tab blocks, going by its notes. The most-wanted requests for Rex's Mac app that warden already covers are agent restore, session colours and deep links. Read: Claude Code's notes from 2.1.351, and only its entries naming a terminal, a click or a worktree back to 2.1.295; cmux's unreleased and 0.65.2 notes; Herdr's 0.9.3 to 0.9.5 notes; the most-wanted issues of cmux and Claude Code. Not done: the `discover` catalogues.
