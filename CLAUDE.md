# Roost — Project Conventions

## Direction (read first)

Roost is the place to run and supervise coding agents across your
machines: a Mac + Linux desktop terminal multiplexer built around
libghostty-vt, with hosts reached over SSH and a mobile companion. Keep
it simple; new work should make running agents better, not make Roost
bigger. It ships **one desktop UI**, Rust + iced, on both platforms
(the Swift app was retired in v0.1.0, DL-33), and serves a JSON IPC
socket for external tooling (`roostctl`, agent hooks, the agent skill).
A tab's shell runs either in-process or in `roost-session`
(`crates/roost-session/`), the same engine as a headless daemon that the
desktop app is a client of. A fresh install starts its local tabs on a
`roost-session` it manages, an existing setup keeps the backend it has
(DL-27), and `roostctl session start` starts one by hand. The same
daemon on another machine, reached over SSH, is a host in the sidebar.
Roost mobile, a Flutter + Rust Android client of `roost-session`
(`mobile/`), shipped as a prototype in v0.1.0 (DL-34).

* Desktop UI: Rust + iced, `crates/roost-iced/` — packaged as `/usr/bin/roost` on Linux and
  as `Roost.app` on macOS (bundle id `ai.stridelabs.Roost`; scripts and resources in `mac/`).
  Dev macOS builds are `Roost-Iced.app` (`ai.stridelabs.Roost.iced`).
* CLI: `crates/roost-cli/` (binary `roostctl`).
* IPC + path resolution: `crates/roost-ipc/`.
* Toolkit-neutral engine (workspace, PTY runtime, persistence, events, IPC dispatch): `crates/roost-engine/`;
  configuration + presentation models: `crates/roost-ui-model/`.
* Headless session daemon: `crates/roost-session/`.
* Host-session client core: `crates/roost-client/` (state machine, mirror, reconnect, op queue, uploads; `roost-iced` is its consumer).
* Agent adapters (hook JSON in, `tab.agent_report` out): `crates/roost-agent/`; hook install into agents' own configs: `crates/roost-agent-install/`.
* Mobile: the Flutter app in `mobile/`, its Rust core `crates/roost-mobile/`, and the in-process SSH dialer `crates/roost-ssh/`.
* libghostty-vt FFI + OSC: `crates/roost-vt/`, `crates/roost-osc/`; shared URL detection: `crates/roost-url/`.

**North star.** Every surface — UI clicks, hotkeys, `roostctl`, agent
hooks, agents driving Roost through the skill, and any future scripting
surface (Lua is not implemented, DL-12) — routes through **one core: the
workspace operation set**; the UI is a *reaction* to the core's events,
never its own source of truth. One contract (`roost-ipc`'s op set), one
desktop implementation (Rust + iced on macOS and Linux); Roost mobile is
a second client of the same contract, through `roost-session`. Optimize
for **testability, programmability, clean architecture**: adding a
capability is "add an op + thin adapters", not per-surface logic. When
in doubt, ask: *does this route through the one op set and keep the UI
reactive?*

See [docs/development/vision.md](docs/development/vision.md) for what
Roost is for, the principles, the directions under discovery and the
decision index; [docs/development/decision-history.md](docs/development/decision-history.md)
for the full text of each decision (DL-N); and
[docs/reference/ipc.md](docs/reference/ipc.md) for the JSON IPC wire
format.

## Branch policy

`main` is the primary branch (the `feature/rust-port` refactor branch
merged into `main` and is retired). Topic branches (`polish/*`, `refactor/*`, feature branches)
open PRs into `main`. **Merges are manual**: CI must be green, then the
committer merges — no auto-merge (the repo's `allow_auto_merge` is off;
use `/merge-pr`). The single required check is **`ci-success`** from
`.github/workflows/ci.yml` (rust and iced build+test plus the functional
E2E job `e2e-iced` (within `iced-build-e2e`) — path-filtered
so jobs run only when relevant code changes; `tools/roosttest_unit/test_ci_contract.py`
fails if a job is left out of its `needs`). Releases gate on the same
`ci-success` via a `ci-gate` job in `release.yml`.

`claude/discuss-architecture-refactor-cjU3E` is the predecessor refactor
branch and is **frozen** at `00b3d10`. Do not start new work on it.

## What this is

Sidebar of projects, tabs per project, each tab a terminal. The
differentiator is multi-project workspace with notification routing
for AI coding agents (Claude Code, Codex, etc.). Inspiration: cmux.
Constraint: smaller scope than cmux.

See `docs/development/vision.md` for the direction and principles, and
`docs/reference/architecture.md` for diagrams.

## Architecture

- One UI: Rust + iced, on macOS (`Roost.app`) and Linux (the package).
  It embeds the workspace + PTY supervisor in-process.
- libghostty-vt is the terminal engine — VT parsing, screen state, OSC
  parsing, key/mouse encoding.
- The renderer is ours: iced + wgpu on both platforms. We walk
  libghostty-vt's render state and draw cell-aligned rects + text.
- The PTY is ours — `portable-pty` (`crates/roost-engine/src/pty.rs`, the
  shared engine crate the iced UI embeds) on both platforms. One PTY per
  tab.
- External tools dial the running UI process at the bundle profile's
  socket path (`~/Library/Caches/Roost/roost.sock` for Mac,
  `$XDG_RUNTIME_DIR/roost/roost.sock` for Linux — fallback
  `/tmp/roost-<uid>/roost.sock`). The headless `roost-session`'s socket is
  `~/Library/Caches/RoostSession/roost.sock` on Mac and, on Linux, under
  the uid's passwd home — `<pw_dir>/.local/state/roost-session/run/roost.sock`,
  not `XDG_RUNTIME_DIR` — with `ROOST_SESSION_SOCKET_DIR` replacing the
  directory (`docs/reference/paths.md`). The wire format is newline-delimited
  JSON; see `docs/reference/ipc.md`.

## Threading (critical)

iced's winit event loop is single-threaded for its `update`/`view` cycle
(and AppKit, under the macOS build, for UI work). Every widget
operation MUST happen on that thread. libghostty-vt handles + `vt_write`
calls are also main-thread-only.

| Layer                              | Thread / Actor                                                                |
|-------------------------------------|--------------------------------------------------------------------------------|
| iced `update`+`view` (and AppKit calls on macOS) | Main thread only (the winit event loop thread)                |
| libghostty-vt handle + vt_write     | Main thread only, driven from `update`                                        |
| PTY read                            | per-tab `tokio::spawn_blocking` read loop (`roost-engine`); background thread |
| PTY write                           | a per-tab ordered `tokio` task draining an input+resize command channel       |
| Engine → UI feed                    | Workspace events + PTY output + IPC requests land on one channel from background tokio tasks; a `Notify`-backed iced `Subscription` wakes `update` to drain it on the main thread (`crates/roost-iced/src/engine_feed.rs`) |
| OSC dispatch                        | Delivered through the engine feed above                                       |
| IPC server accept loop              | Detached background task; handler hops back to main via the engine feed for state mutations |

When in doubt: if it touches iced's `update`/`view`, AppKit, or
libghostty-vt, it runs on the main thread.

## Library preferences

| Concern              | Library                                                        | Notes                                                                                                |
|----------------------|----------------------------------------------------------------|------------------------------------------------------------------------------------------------------|
| AppKit seams (macOS) | `objc2` (`crates/roost-iced/src/macos/`)                       | Menu bar, notifications, Dock badge, Sparkle, Secure Keyboard Entry; `cfg(target_os = "macos")`.      |
| PTY                  | `portable-pty` (Rust)                                          | Lives in `roost-engine`, shared by the iced UI. One PTY per tab.                                       |
| Persistence          | `state.json` (atomic tmp + rename; write-through, fsync on clean exit) | No SQLite. Projects, next_id, and per-project tab **layout** (title+cwd+position) + active selection — relaunch re-opens prior tabs as fresh shells in their dirs (no process/scrollback). Inline write-through during the session (page-cache cheap, no fsync); `Workspace::flush()` fsyncs on clean exit and freezes further writes. Crash loses at most the kernel writeback window; the atomic rename means the file is never torn. |
| libghostty-vt        | cgo via `roost-vt` (`--features ffi`)                          | Pinned Ghostty SHA in `third_party/ghostty/build.sh`.                                                |
| JSON IPC             | `roost-ipc` (server + client + framing + paths + target picker) | Newline-delimited JSON, 16 MiB frame cap; client + server share the wire-types module.               |
| swash (vendored patch) | `third_party/swash` via `[patch.crates-io]`                  | Pristine 0.2.10 pinned, plus a small set of malformed-font guards (issues #292 + #299 — debug SIGABRTs, an unbounded name-table read, and a hang when iced/cosmic-text shapes such a font), plus one non-safety rendering delta: hinting off on macOS (plan 073 D8). `README.roost.md` enumerates the deltas + removal condition. |
| zbus (Linux notifications) | iced-side `org.freedesktop.Notifications` (`crates/roost-iced`) | Spec session-bus client, not a DE-specific stack. macOS notifications use a separate, native `UNUserNotificationCenter` backend instead (`crates/roost-iced/src/macos/notifications.rs`, issue #303 closed), not zbus. |
| arboard                | iced-side clipboard image read on paste (`crates/roost-iced`) | `image-data` + `wayland-data-control` with X11 fallback; PNG encoding stays on the existing `png` crate. |
| png                    | roost-vt's Kitty PNG decoder (`crates/roost-vt/src/image.rs`, behind `ffi`) + iced's clipboard images | Pure Rust, `=0.18.1` in `[workspace.dependencies]`. `roost-session` and `roost-iced` install the one decoder (`install_image_decoder`) at startup, so every copy of a tab decodes alike. |
| Inter (bundled font)   | `third_party/inter` (`include_bytes!` via `roost-iced`)       | v4.1 static Regular/Medium/SemiBold, SIL OFL 1.1; iced chrome font only (terminal cells keep the configured monospace); single `chrome_font()` seam so a future config swap is small. `README.roost.md` has provenance + removal condition. |
| JetBrains Mono (bundled font) | `third_party/jetbrains-mono` (`include_bytes!` via `roost-iced`'s `fonts.rs`) | v2.304 static Regular/Bold/Italic/BoldItalic, SIL OFL 1.1; the iced terminal font's default and the generic `Monospace`, so an unset or unresolved `font-family` never depends on what is installed. Loaded straight into iced's font database as the first statement of `App::bootstrap` (before the one-shot `font_registry` scan), not through `.font()`. OFL stanza in `packaging/copyright`; `bundle-iced.sh` copies both font licenses into `Contents/Resources/`. `README.roost.md` has provenance + removal condition. |

If you need a new dependency, prefer pure-Rust options. FFI via `roost-vt` is permitted because there's
no Rust binding for libghostty-vt's C API; reaching for it elsewhere
requires the same justification bar — name the constraint, keep the
wrapper small.

## Style

- Prefer flat package layouts and concrete types until duplication
  forces an interface. No `Manager`, `Coordinator`, `Service`,
  `Helper` — name things for what they are.
- Errors are returned, not logged-and-swallowed. Log at the boundary
  that handles them.
- Rust unit tests live inline in `#[cfg(test)] mod tests`; `tests/*_test.rs`
  is for cross-crate integration tests. In the binary crates (`roost-iced`,
  `roost-cli`) a test there cannot link against the crate (no lib target),
  but one that spawns the built binary through `env!("CARGO_BIN_EXE_<name>")`
  is fine (`crates/roost-cli/tests/`).
- **Install [`cargo-nextest`](https://nexte.st)** — optional, but `make
  test-rust` picks it up and runs ~2.5× faster (158s → 63s). Without it the
  same binaries run under `cargo test`; `make which-runner` says which you
  are getting. The one rule it imposes: nextest gives **each test its own
  process**, so a test may not rely on in-binary state another test set, and
  anything throttling a *system-wide* resource needs a group in
  `.config/nextest.toml` — which is where the why is written down.
- Default to no comments. Add a comment only when the WHY is
  non-obvious — a hidden constraint, a workaround, a tricky
  invariant. Don't comment what well-named code already says.
  State that WHY **once**, where the thing is defined — not again at
  every call site, and not restated in the doc of the test that pins
  it.
- No `// TODO: ...` left in committed code. Either do it, file an
  issue, or leave a `// XXX:` for known dead-ends.

## Troubleshooting

- **Mac UI logs**: `~/Library/Logs/Roost/roost.log` for the production
  `Roost.app`, `~/Library/Logs/Roost-iced/roost.log` for dev
  `Roost-Iced.app` builds (same synchronous file appender as Linux, so
  entries survive a crash).
- **Linux UI logs**: the UI writes `$XDG_STATE_HOME/roost/roost.log`
  (default `~/.local/state/roost/roost.log`) **and** tees to stdout
  (synchronous file appender in `crates/roost-iced/src/main.rs`, so
  entries survive a crash). `tail -f` it while reproducing; set
  `RUST_LOG=info,roost_ipc=debug` to adjust. The host-client modules
  (`roost-client`) log under `roost_client`, so add `roost_client=debug` to
  see their debug lines.
- **IPC wire trace**: launch the UI with `RUST_LOG=roost_ipc=debug`
  to see
  per-frame logging. The wire format is human-readable JSON; `nc -U`
  can hand-craft requests against the socket for debugging.
- **Claude integration testing**: see
  [docs/development/claude-testing.md](docs/development/claude-testing.md)
  for end-to-end test instructions covering tab state, notification
  banners, sidebar rollup, and the hook lifecycle. To *see* the live
  UI when verifying a change, `roostctl screenshot --out /tmp/shot.png`
  renders the running window to a PNG in-process (no OS screen capture;
  works even when the window is unfocused or occluded). Under the
  GLES/GL fallback renderer, `roostctl screenshot` can return geometry
  without text and a frozen frame (#496) — check which renderer is in
  use from the UI log's `Selected: AdapterInfo { … backend: … }` line,
  and use `tools/wayland/weston-run.sh` (headless weston) when a
  trustworthy picture is needed.
- **Test-harness map**: the harnesses are organized in three layers —
  see [`tools/README.md`](tools/README.md) (functional / visual /
  real-input) for which to reach for.
- **Host-session dev loop + live harness**: [`tools/session/`](tools/session/README.md)
  — `dev-session.sh build|fetch|check|launch|all` builds a matching
  `roost-session` natively in a shed of the *target's* arch and hands it
  to the app's own bootstrap via `ROOST_SESSION_INSTALL_BIN` (arch is
  guarded on both sides); `tools/session/live/` is the ssh auto-reconnect
  harness against a real `sshd` (`mutate.sh selftest`, lanes L1–L5),
  run by hand in a shed, one lane at a time — not a CI lane (#395).
  Host connection state is observable through `roostctl host status
  --json` (`host.status`); tests assert on it, never on the log.
- **Linux testing on a Mac**: the iced UI's real-input tiers (X11/Xvfb,
  weston/Wayland, and the cage+uinput Wayland pointer-drag guard) only
  run on Linux, and Docker Desktop can't run the cage+uinput tier (no
  `/dev/uinput`). Use a **shed** (Apple VZ Linux microVM, real kernel +
  uinput) via the **`linux-test` skill** / `tools/shed/shed-test.sh`
  (mounts the repo, provisions via `.shed/provision.yaml`, builds
  `roost-iced` + `roostctl` shed-local, runs the three iced real-input
  lanes — mirrors CI's `e2e-iced-wayland-drag`).
- **Mac testing (local or a remote Mac over ssh)**: the **`mac-test`
  skill** has the lane map (which `make` targets force-quit a running app),
  the "don't break the human's session" checks, the production-identity
  guard (`ROOST_TEST_ALLOW_PRODUCTION_IDENTITY`), launching a dev build, the
  real-input harness + `make mac-real-input-check`, and the remote-Mac
  recipe.
- **Linux testing natively (Pop!_OS COSMIC)**: on a Linux dev box you
  don't need a VM — build + run the suite directly. The **`popos-test`
  skill** covers the apt deps, `make e2e-iced` / `e2e-iced-ci` under the
  live session and the weston headless tier, the **seat0 caveat** (the
  live COSMIC session owns input, so the cage+uinput real-input tier
  can't run locally — use CI/shed), workspace isolation, and where logs
  live.
- **Visual smoke (screenshots)**: `tools/screenshot/` drives a dev
  `roost-iced` build through `roostctl` (`launch.sh`/`quit.sh`/`smoke.sh iced`),
  captures labeled screenshots + a `manifest.md` of per-shot
  expectations, and includes `pngtool.py` (stdlib PNG inspect/crop —
  cross-platform) for programmatic pixel assertions. The same harness
  runs on macOS and Linux. See [`tools/screenshot/README.md`](tools/screenshot/README.md).
- **Real-input injection (Linux)**: [`tools/input/linux/`](tools/input/linux/README.md)
  exercises the actual key-encoder + mouse-gesture + clipboard path on
  Linux (COSMIC/Wayland) with no image libraries — `/dev/uinput`
  key/pointer injectors, a clipboard reader, and a single-monitor helper
  for reliable absolute-pointer injection. Linux-only. See its README for the
  screen↔window coordinate mapping and gotchas. The Mac counterpart is
  `tools/input/mac/` (real CGEvents + Accessibility via a never-rebuilt TCC
  anchor app; `make e2e-iced-real-input-mac`) — see
  [`test-automation.md`](docs/development/test-automation.md#the-mac-real-input-harness).
- **Functional E2E (pytest)**: [`tools/roosttest/`](tools/roosttest/README.md)
  is the primary automated suite — a thin Python IPC client drives a real
  UI (`--roost-target iced`) and asserts on the op set (`tab.dump` /
  `tab.list` / `palette.*` / `identify`), so it exercises exactly what
  users + `roostctl` drive. No sleeps (condition waits), content via text
  not pixels. `make e2e` runs the curated `e2e-iced` lane, which is a
  required CI gate (within `iced-build-e2e`: headless under Xvfb/weston on
  Linux, and on a macOS GUI-session runner — the harness clears any stale
  instance before launch and scales its timeouts up via
  `ROOST_TEST_TIMEOUT_SCALE`; `make e2e-iced-bundle` drives the bundle). This is where new
  cross-cutting behavior gets a regression test; the screenshot
  (`tools/screenshot/`) and input-injection (`tools/input/linux/`) harnesses cover
  what it can't (pixels, real key/pointer events).
  - **Test-mode IPC ops** (`ROOST_TEST_MODE=1` at UI launch — CI sets
    it): `tab.feed_pty_bytes` injects bytes into a live tab's drain,
    `tab.capture_pty_input` reads what the UI queued onto the input
    side, and the (ungated) `tab.dump_resolved` walks the viewport
    through the production color resolver. Together they cover
    byte-level OSC/reply wiring end-to-end without needing a real
    shell — pattern walk in
    [`tools/roosttest/README.md`](tools/roosttest/README.md#osc-routed-regression-patterns).
    A sibling env gate, `ROOST_TEST_PANIC`, forces the crash-report +
    abort path in the iced UI for end-to-end verification: `=1` panics
    on the main thread at startup, `=thread` panics from a named
    background thread. It fires right after the panic hook is installed
    and before the single-instance lock, so it never touches a running
    instance. `ROOST_TEST_EVENT_DELAY_MS=<ms>` (read only under
    `ROOST_TEST_MODE=1`) holds each workspace event that long before the
    iced UI's event pump forwards it, so a request overtakes the event of
    the mutation it follows (#640's window 2) every time; it is for that
    proof, not the curated lanes. `ROOST_TEST_EVENT_PUSH_DELAY_MS=<ms>`
    (same gate) holds each batch in `roost-engine`'s event relay before it
    is queued for the socket, so a session's stop overtakes it every time
    (#602).

## Docs

**Not part of `make check` or the `ci-success` gate.** The docs site has
its own toolchain (uv/Python) and its own CI workflows; the Rust
gates do not cover it. Run it for commits touching `docs/`,
`zensical.toml`, `pyproject.toml`, `uv.lock`, `CHANGELOG.md`, or either
docs workflow —
both workflows trigger on those shared inputs (and each additionally on
its own file), because a dependency or lockfile change can break the
build just as easily as a content change:

```bash
make docs            # uv run --locked zensical build --strict
make docs-serve      # preview on http://127.0.0.1:7070
```

The site is [Zensical](https://zensical.org) (not MkDocs — migrated 2026-08),
configured in `zensical.toml`, built into `site-build/`. `--strict` fails
on broken links and anchors and is what both CI workflows run, so run it
locally before pushing docs changes. Note `zensical serve --strict` is
unsupported; verify strictness via `build`.

The look comes from the shared
[stridelabs-docs-theme](https://github.com/charliek/stridelabs-docs-theme)
package, pinned by tag in `pyproject.toml`. Palette, fonts and feature
toggles live there, not here — do not add `theme.palette`, `theme.features`,
or a `[project.theme.font]` table to `zensical.toml`. The last is the
sharp edge: it re-enables Zensical's Google Fonts `<link>` on every page
while the theme's self-hosted faces keep loading anyway.

Working notes in `discovery/` live outside `docs/` on purpose. Zensical
has no `exclude_docs` equivalent; files under `docs_dir` are published.

Two gotchas worth knowing: Zensical **silently ignores unknown config
keys** even under `--strict`, so a green build does not prove a config
edit did what you meant; and the `pymdownx.emoji` callables live in the
`zensical.extensions.emoji` namespace — the Material for MkDocs
`material.extensions.emoji` namespace aborts the build.

## Build

- libghostty-vt is pinned to a specific Ghostty commit in
  `third_party/ghostty/build.sh`. Run it once before the first
  `cargo build`; it caches.
- Toolchain via `mise`: rust pinned in `rust-toolchain.toml`, zig
  `0.17.x`. Run `mise install` after cloning.
- Linux dev: the iced UI itself needs no GTK packages; `apt install
  libgtk-4-dev libadwaita-1-dev` (Ubuntu) is only needed to build
  `tools/input/linux/iced_native_file_drop_check.py`'s throwaway GTK
  app, which it launches as an XDND drag source to exercise
  `roost-iced`'s native file-drop target.
- Mac dev bundle: `make bundle-iced` (`mac/scripts/bundle-iced.sh debug`)
  produces `mac/build/Roost-Iced.app`. The shipped `Roost.app` is the same
  script with `ROOST_BUNDLE_IDENTITY=production`, which also needs
  `ROOST_BUNDLE_SPARKLE_FEED_URL` and `ROOST_BUNDLE_SPARKLE_ED_PUBLIC_KEY`;
  CI (`release.yml`) does that, after `mac/scripts/verify-sparkle-key.sh`.

## What Roost is NOT

- Not a Ghostty replacement.
- Not a tmux replacement.
- Not multi-window. One window, projects in sidebar, tabs in
  projects.
- Not a browser host.
- Not Windows. Mac + Linux only.
- Not git-aware in MVP. The sidebar shows no git state.
- No task tabs in MVP.

## Useful references checked out next door

Reference projects live in `../thirdparty/`. Check a project's LICENSE
before borrowing from it: a copyleft project is a design reference only,
and none of its code is quoted or paraphrased here.

- `../thirdparty/ghostling/main.c` — single-file C reference for libghostty-vt
  embedding. Direct template for the spike.
- `../thirdparty/ghostty/include/ghostty.h` — the C API.
- `../thirdparty/ghostty/src/lib_vt.zig` — exhaustive list of exported C
  symbols.
- `../thirdparty/herdr/` — the session substrate the host-session
  decisions are measured against (Apache-2.0).
- `../thirdparty/cmux/` — Swift/AppKit reference (another project); data model and CLI protocol
  patterns. GPL-3.0-or-later, so design-level only: no code.
