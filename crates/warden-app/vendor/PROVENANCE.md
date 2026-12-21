---
type: reference
links:
  - rel: part-of
    to: docs/surface.md
    note: docs/surface.md documents the revendor procedure that updates this file
---

# Vendored libghostty

`GhosttyKit.xcframework` (macOS slice only, its `Headers/ghostty.h` included) + `resources/` are **[Ghostty](https://github.com/ghostty-org/ghostty) compiled from a pinned, unmodified upstream commit** by our own CI: **[github.com/lockyc/libghostty-build](https://github.com/lockyc/libghostty-build)**. Ghostty is MIT-licensed; the notice travels with the compiled bytes in `LICENSE-ghostty` (this directory). The library and the resources come from the **same release** — keep them in lockstep.

## This build

- **Source:** `lockyc/libghostty-build` release [`ghostty-546aed3`](https://github.com/lockyc/libghostty-build/releases/tag/ghostty-546aed3).
- **Ghostty commit (unmodified upstream):** `546aed3779c827bacceacc66dac884916ff73992` (`main`, 2026-12-21; libghostty-vt headers report 1.1.1).
- **Release asset `GhosttyKit.xcframework.zip` sha256:** `034a6484e197b0dbc329aa6f078a45001db74593b62dc7dd6b5aa9481c80d8ab`.
- **Release asset `GhosttyResources.zip` sha256:** `4e3b1497513115b02aaabf910351d89a665438988d98864dbb755dc9eeb6d5a0`.
- **Release asset `libghostty-vt-macos.zip` sha256:** `f2d9d234e8c09a36a9e0dd379918b271dd5390f688714c758d6a8bc232ab8d74` — Ghostty's standalone VT library (`-Demit-lib-vt`), universal and debug-stripped, vendored to `crates/warden-relay/vendor/libghostty-vt/` (`lib/libghostty-vt.a` sha256 `3fe4f7f73d83286ca00835b92928b5810865a5b21ccafcaa10262d1f9d09c27c`, plus `include/ghostty/`).
- **Committed `macos-arm64_x86_64/libghostty.a` sha256:** `2510b3db1d3ae5b07dfb263342e902cf31a082f1f81046f521e5b40b847dac8e`.
- **Toolchain:** Zig 0.17.0 (Ghostty's `minimum_zig_version` at that commit) on a GitHub `macos-15` runner (Sequoia SDK — the SDK the build is verified against). Built via Ghostty's own `-Demit-xcframework` target.
- **Provenance:** the release carries a GitHub **build-provenance attestation** over each of the three zips (`gh attestation verify <zip> --repo lockyc/libghostty-build`).

## `resources/` — required, not optional

`resources/` holds libghostty's **runtime** resources from the same release: `terminfo/` (tic-compiled `xterm-ghostty`) and `ghostty/shell-integration/`. `tauri.conf.json` bundles them to `warden.app/Contents/Resources/{terminfo,ghostty}`, and unbundled dev runs are pointed at this directory via `GHOSTTY_RESOURCES_DIR` (`main.rs::configure_ghostty_resources`).

**Ship them or warden is a broken libghostty host.** At surface spawn libghostty climbs from the executable for the sentinel `Contents/Resources/terminfo/78/xterm-ghostty`; miss it and it *silently* exports `TERM=xterm-256color` instead of `xterm-ghostty`. Every program in the tab then thinks it's a plain xterm and loses **synchronized output (DEC 2026)**, styled/coloured underlines, and shell integration. Synchronized output is the sharp edge: it is the only signal that makes libghostty pause rendering, so without it tmux's unbracketed redraws get sampled half-drawn — and an unfocused surface, which paints its hollow cursor on *every* frame, flickers that cursor at mid-repaint positions (the "cursor flashes around the screen when the window isn't focused" bug). The failure is silent, so `just revendor-ghostty` hard-fails if the sentinel is missing.

## What was repackaged (bytes unmodified)

The compiled libghostty bytes are exactly upstream's; `libghostty-build` only re-wraps them:

- Ghostty's native xcframework ships the macOS archive as `ghostty-internal.a` (renamed from `libghostty.a` since v1.3.1) and bundles iOS slices. We extract the macOS-universal archive, name it `libghostty.a` (warden links `-lghostty` → `libghostty.a`), and keep only the `macos-arm64_x86_64` slice.
- **Debug-stripped** (`strip -S`): Zig ReleaseFast emits ~280MB of DWARF; stripped to ~48MB with the exported `ghostty_*` C API intact.

## Updating

Bump `GHOSTTY_REF` in `libghostty-build`, let its CI republish, then `just revendor-ghostty` (verifies all three sha256s and swaps this directory) and refresh the shas above. **A rebuild is not reproducible: re-running the CI on the *same* ref clobbers the release assets with byte-different ones** (the Zig static archive embeds build paths/timestamps), so a revendor then churns the committed 48MB `libghostty.a` for no functional change. Re-run the build only to change the pin or the packaging — not to "refresh" it. **libghostty's embedding C API is officially unstable** — after a version jump, diff `Headers/ghostty.h` against `crates/warden-app/src/ffi/mod.rs` (the `size_of!` guards in `ffi/mod.rs` fail the build on struct-size drift and `build.rs` derives every enum value (`DECODED`); diff the callback signatures by hand — `docs/surface.md` § version jump). libghostty-vt is the opposite: its C ABI is semver-stable from 1.0, so within `vt-1.x` the hand-written declarations in `warden-relay/src/vt.rs` hold, and only a major bump needs them re-checked against `include/ghostty/vt/`.

## Security note

warden links this archive in-process with full user privileges (it spawns the user's shells). It is a build **we** control from a commit **we** pin, with build-provenance attestation — not a third party's self-attested prebuilt. Verify the attestation (above) and the committed `.a` sha256 if in doubt.
