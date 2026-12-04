mod agents_split;
mod app;
mod chrome;
mod config_writer;
mod context_press;
mod engine_feed;
mod focus_probe;
mod font_registry;
mod fonts;
/// Host sessions, client side (plan 037): one connection owner per
/// connected `roost-session`, publishing onto the engine feed.
mod host_conn;
mod input;
/// The Linux native seam, `cfg`'d whole for the reason [`macos`] is.
#[cfg(target_os = "linux")]
mod linux;
/// The AppKit seam. `cfg`'d whole rather than stubbed per-function: every
/// call site pairs with a `not(macos)` no-op of its own, so nothing outside
/// macOS ever names an AppKit type.
#[cfg(target_os = "macos")]
mod macos;
mod notifications;
mod palette_scroll;
mod paste_image;
mod perf;
mod png_encode;
mod resize_grip;
mod screenshot;
/// Secure Keyboard Entry's state machine. Compiled where it is used —
/// macOS — and wherever the tests run, which is every host.
#[cfg(any(target_os = "macos", test))]
mod secure_input;
mod sidebar_resize;
mod strip_reorder;
mod terminal_widget;
mod url_launcher;

use std::fs::OpenOptions;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context;
use iced::advanced::input_method;
use iced::keyboard::key::Named;
use iced::keyboard::Key;
use iced::{event, keyboard, mouse, time, window, Event, Point, Size, Subscription, Task, Theme};
use roost_engine::single_instance;
use roost_ipc::messages::ops;
use roost_ipc::paths::{BundleProfile, BundleProfileKind};
use roost_ipc::IpcClient;
use roost_ui_model::context_menu::{ContextAction, ContextTarget};
use roost_ui_model::file_transfer::Candidate;
use roost_ui_model::keys::{HostId, ProjectKey, TabKey};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::app::App;

/// `$HOME` for the cwd segment of the window title. Read once: the title fn
/// runs on every update batch, and the value cannot change under a live
/// process.
static HOME_DIR: LazyLock<String> = LazyLock::new(|| {
    std::env::var_os("HOME")
        .map(|home| home.to_string_lossy().into_owned())
        .unwrap_or_default()
});

#[derive(Debug, Clone)]
enum Message {
    /// The engine feed has (probably) something to drain — see
    /// `engine_feed::wake_subscription`. Spurious wakes are expected and
    /// free.
    EngineReady,
    /// A mutation dispatched to the engine runtime finished. Carries only
    /// `Send + Clone` data — errors arrive already stringified.
    EngineOp(app::EngineOpResult),
    /// A banner is up and its expiry is due. Armed only while one is.
    StatusTick,
    /// A palette visibility request is outstanding. Armed only while one is.
    PaletteRetryTick,
    /// A tab the workspace lists still has no terminal. Armed only while
    /// the pending-attach set is non-empty.
    AttachRetryTick,
    /// A host reorder is holding its preview and the belt needs a clock.
    /// Armed only while a hold is up.
    ReorderHoldTick,
    /// A creation or a parked focus is waiting on a mirror. Armed only
    /// while one is.
    PendingSelectionTick,
    /// A selection drag is held past the terminal's edge. Armed only
    /// while one is.
    SelectionAutoscrollTick,
    /// The Agents panel shows a working or waiting agent, whose age has
    /// to keep counting. Armed only while it does.
    AgentsClockTick,
    /// A file-drop debounce window elapsed — a one-shot, not a timer.
    FileDropDeadline,
    FullScreenSettled(u64),
    /// The background resize wave may be due — a one-shot, not a timer.
    BackgroundResizeDeadline,
    WindowOpened(window::Id),
    WindowResized(window::Id, Size),
    /// The window's scale factor: asked for as it opens, then reported
    /// whenever it moves to a display with another.
    WindowRescaled(f32, app::ScaleSource),
    /// The window's outer top-left moved — macOS only, the one platform
    /// that remembers the frame.
    WindowMoved(Point),
    WindowFrameChecked(Option<app::window_frame::CheckedFrame>),
    WindowFrameDue {
        generation: u64,
        mode: window::Mode,
        outer: Option<Point>,
        content: Size,
    },
    WindowFocus(window::Id, bool),
    /// A banner click's activation token was spent on the window (#351).
    #[cfg(target_os = "linux")]
    NotificationRaised {
        token: String,
        attempt: linux::wayland::Attempt,
    },
    ScreenshotCaptured(window::Screenshot),
    ClipboardReadCompleted {
        request_id: u64,
        value: Option<String>,
    },
    ClipboardWriteCompleted(u64),
    /// A paste's file-list read finished (`UiTask::ClipboardReadFiles`).
    ClipboardFilesRead {
        request_id: u64,
        result: Result<Vec<std::path::PathBuf>, paste_image::ProbeError>,
    },
    /// A clipboard image probe finished — a temp PNG's path for a local
    /// tab, the encoded bytes for a host one, or why neither happened.
    ///
    /// `tab` is the tab whose paste asked for it, host-qualified: the
    /// probe blocks, so this is a delayed callback and its target must
    /// not be reinterpreted against whatever id-space is live when it
    /// lands. `request_id` is the paste's, whose hold on the clipboard
    /// queue this ends.
    PasteImageMaterialized {
        request_id: u64,
        tab: TabKey,
        result: Result<paste_image::Materialized, paste_image::ProbeError>,
    },
    /// A dropped batch has been `metadata`'d off the UI thread — or the
    /// inspection ran past [`INSPECT_BUDGET`] (or did not join), which is
    /// the `Err`: nothing waiting on a gesture may wait forever.
    FilesInspected {
        id: u64,
        result: Result<Vec<Candidate>, String>,
    },
    /// One `session.put_file` answered.
    UploadSettled {
        host: HostId,
        gesture: u64,
        index: usize,
        result: host_conn::UploadResult,
    },
    UrlOpenCompleted(Result<(), String>),
    FileOpenCompleted(Result<(), String>),
    FullScreenMode(window::Mode),
    Keyboard(keyboard::Event),
    /// A platform input-method event the terminal widget claimed. The
    /// app-level `event::listen_with` below only forwards keyboard
    /// events, so this is the only route composition ever takes.
    Ime(input_method::Event),
    CapturedEscape,
    CapturedEnterRelease,
    /// A captured event that moves which Option keys are down: the
    /// Option sides follow every Alt key event, not only the ones no
    /// widget claimed.
    CapturedOptionKey(keyboard::Event),
    TerminalPointer(terminal_widget::TerminalPointer),
    WindowFileDropped {
        window_id: window::Id,
        path: std::path::PathBuf,
    },
    ProjectSelected(ProjectKey),
    BeginRenameProject(ProjectKey),
    AgentSelected(TabKey),
    /// The Agents panel header's sort word.
    CycleAgentPanelSort,
    /// The tab band's Take size button (plan 084 D7).
    TakeSize(TabKey),
    TabSelected(TabKey),
    BeginRenameTab(TabKey),
    TabStrip(strip_reorder::StripEvent),
    ProjectStrip(strip_reorder::StripEvent),
    StripPointerReleased,
    RenameDraftChanged(String),
    RenameSubmit,
    RenamePointerDismiss,
    CloseTab(TabKey),
    NewTab,
    NewProject,
    /// The sidebar's inline "↻ Reconnect" row, carrying the saved host's
    /// stable id (plan 037 §3.1). C7's `Connect Host: <label>` palette
    /// verb lands on the same app entry — the one that raises the
    /// upgrade prompt for a mismatched build rather than re-dialing it.
    HostReconnect(String),
    /// A button on the terminal area's notice (plan 072 §D7b). Separate
    /// from [`Self::HostReconnect`] because it carries the notice it was
    /// drawn on, for [`roost_ui_model::notice::click_still_lands`].
    NoticeAction {
        key: roost_ui_model::notice::NoticeKey,
        action: roost_ui_model::notice::NoticeActionId,
    },
    /// The band's `reduced fidelity` pill and the inline row under it,
    /// carrying the saved host's stable id (plan 056 §3.4). The palette's
    /// `host:update:` / `host:restart:` verbs land on the same app entry,
    /// which is the one that decides — from the transport, re-read there
    /// — which card the press opens.
    HostFidelityAction(String),
    /// The Add Host dialog's two fields and its confirming button (plan
    /// 037 §3.1) — the one free-text flow in the host verb family.
    AddHostNameChanged(String),
    AddHostSocketChanged(String),
    /// The dialog's primary action, from a focused field's `on_submit` or
    /// from Enter/Space on a ringed button. Distinct from
    /// [`Self::AddHostConfirmPressed`] because a submit out of a field
    /// must leave the Tab ring on that field.
    AddHostSubmit,
    /// "Add & Connect" pressed with the pointer, which also moves the Tab
    /// ring onto it (plan 044 §3.4).
    AddHostConfirmPressed,
    /// The widget tree answered `UiTask::AddHostTabStep`: `found` is the
    /// id that actually holds keyboard focus, or `None` when nothing
    /// does. `backwards` rides along so a Shift+Tab whose answer lands
    /// after the ring changed still steps the way it was pressed.
    AddHostTabFound {
        found: Option<iced::advanced::widget::Id>,
        backwards: bool,
    },
    /// A pointer press landed while the Add Host dialog is up. Forwarded
    /// regardless of capture status — a press into a text field IS
    /// captured, and that is exactly the press that moves widget focus
    /// out from under the ring.
    AddHostPointerPressed,
    /// The widget tree answered `UiTask::AddHostFocusResync`. Corrects
    /// the ring to what the tree says; never steps it.
    AddHostFocusResynced {
        found: Option<iced::advanced::widget::Id>,
    },
    /// Dismiss whichever host modal is up: Cancel, the backdrop, or Esc.
    HostDialogCancel,
    /// A press that landed on the modal card itself. Swallowed, so it
    /// does not reach the backdrop's dismiss underneath.
    HostDialogCardPressed,
    /// The Stop Session confirmation's destructive button.
    HostStopConfirm,
    /// The `roostctl` link card's primary button: copy its line or
    /// command, or Repair (#261).
    CliLinkCardConfirm,
    /// The local-backend switch confirmation's destructive button
    /// (plan 063 §D8). The direction is on the dialog, not the message:
    /// the card is the only thing that knows which way the user was
    /// asked, and re-deriving it here could disagree with the copy.
    LocalSwitchConfirm,
    /// The upgrade prompt's primary button, whichever of the two it is
    /// (plan 037 §3.7, plan 039 §3.5): "Restart session" for a host this
    /// client could spawn for, or "Update roost-session on <label>" for
    /// one reached over ssh — which starts a read-only probe and a
    /// second, specific consent card, and installs nothing by itself. A
    /// host that can be offered neither has no button at all.
    HostRestartConfirm,
    /// The bootstrap consent card's primary button: Install, Update or
    /// Start, whichever the probe's answer made this card.
    HostBootstrapConfirm,
    /// One of the agent-hooks card's five switches (plan 064 §3.5),
    /// by row index. The index rather than the agent because the rows
    /// ARE the card's state: an index names the row the user pressed
    /// whatever the inventory grows to.
    AgentHooksToggled(usize),
    /// The agent-hooks card's primary button — "Instrument N" on first
    /// run, "Apply" from the palette.
    AgentHooksConfirm,
    ConfirmDeleteCancel,
    ConfirmDeleteConfirm,
    ConfirmDeleteCardPressed,
    /// A right-click on a row (`ContextPressArea`), in window
    /// coordinates.
    ContextMenuRequested {
        target: ContextTarget,
        at: iced::Point,
    },
    /// The pointer moved onto the open menu's row at this index, or
    /// (`None`) off the menu.
    ContextMenuHovered(Option<usize>),
    ContextMenuChosen(ContextAction),
    /// A press outside the open menu.
    ContextMenuDismiss,
    /// A press on the menu panel itself, between its rows. Swallowed, so
    /// it does not reach the dismiss underneath.
    ContextMenuPanelPressed,
    SidebarResizeDragged {
        width: f32,
    },
    SidebarResizeEnded,
    SidebarDragCollapsed,
    AgentsSplitDragged {
        fraction: f32,
        epoch: u64,
    },
    AgentsSplitEnded {
        epoch: u64,
    },
    PaletteQueryChanged(String),
    PaletteActivate(String),
    PaletteConfirm,
    PaletteDismiss,
    PaletteCardPressed,
    PaletteScrolled,
    PaletteVisibilityMeasured {
        session: u64,
        revision: u64,
        measurement_generation: u64,
        reveal: bool,
        visibility: palette_scroll::Visibility,
    },
    /// End the run loop. Sent by `UiTask::Exit` rather than exiting where
    /// the request is raised, so the exit is processed on a LATER update
    /// than the one that observed the empty workspace — see `map_task`.
    Exit,
}

/// The compiled-in default profile, and only the default:
/// `ROOST_BUNDLE_PROFILE` still overrides it inside `BundleProfile::resolve`,
/// which is what keeps the dev harnesses correct no matter how the binary was
/// compiled — they all pin that variable explicitly.
///
/// A packaged Linux build adopts the production `roost` namespace an
/// installed Roost already owns, so an in-place upgrade keeps the user's
/// socket, `state.json` and logs. The `linux` guard keeps the feature inert
/// everywhere else: on macOS the `Linux` kind still resolves — to
/// `Roost-linux` — but nothing ships or launches it there, so an unguarded
/// feature would silently point a Mac build at a profile no Mac process
/// owns, away from the `Roost-iced` paths the harnesses and a dev
/// `Roost-Iced.app` use.
///
/// Parameterized rather than a bare `#[cfg]` at the call site so all four
/// cells are unit-testable in a single build.
fn default_profile_kind(packaged: bool, linux: bool) -> BundleProfileKind {
    if packaged && linux {
        BundleProfileKind::Linux
    } else {
        BundleProfileKind::Iced
    }
}

/// `CFBundleIdentifier` of a dev `Roost-Iced.app` (`bundle-iced.sh`'s
/// default `ROOST_BUNDLE_IDENTITY=dev`).
#[cfg(test)]
const ICED_BUNDLE_ID: &str = "ai.stridelabs.Roost.iced";

/// `CFBundleIdentifier` of the shipped `Roost.app`
/// (`ROOST_BUNDLE_IDENTITY=production`).
const PRODUCTION_BUNDLE_ID: &str = "ai.stridelabs.Roost";

/// The macOS default profile, decided from the app bundle the binary is
/// running out of rather than from compile-time flags.
///
/// Only the shipped `Roost.app` resolves `Mac`, whose paths are the ones the
/// Swift `Roost.app` used, so a user it replaces keeps their socket, state,
/// locks and logs. Everything else — a dev `Roost-Iced.app`, an unknown id,
/// and a bare `target/debug/roost-iced` (an unbundled process still has a
/// main `CFBundle`, but its identifier is nil) — resolves `Iced`, so a dev
/// build runs beside an installed Roost.app.
fn mac_bundle_default_kind(bundle_id: Option<&str>) -> BundleProfileKind {
    match bundle_id {
        Some(PRODUCTION_BUNDLE_ID) => BundleProfileKind::Mac,
        _ => BundleProfileKind::Iced,
    }
}

/// The compiled-in default `main` starts from, per host OS. macOS defers to
/// the bundle probe; every other host keeps the `linux-package` logic above
/// untouched, so a packaged Linux build still resolves `Linux`.
fn host_default_kind(
    packaged: bool,
    linux: bool,
    macos: bool,
    bundle_id: Option<&str>,
) -> BundleProfileKind {
    if macos {
        mac_bundle_default_kind(bundle_id)
    } else {
        default_profile_kind(packaged, linux)
    }
}

/// Read the running process's main-bundle identifier. `None` when the binary
/// is not running out of a `.app` (or the bundle declares no identifier).
///
/// A `CFBundle` identifier read is not AppKit surface, so this stays correct
/// whatever the M6 6b native-seam decision turns out to be.
#[cfg(target_os = "macos")]
pub(crate) fn main_bundle_identifier() -> Option<String> {
    objc2_core_foundation::CFBundle::main_bundle()?
        .identifier()
        .map(|id| id.to_string())
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn main_bundle_identifier() -> Option<String> {
    None
}

/// The three `cfg!`s `main` actually resolves its profile from, hoisted to
/// consts so a test can assert against the same values rather than
/// re-evaluating its own copy (which would pass even if these drifted).
const PACKAGED: bool = cfg!(feature = "linux-package");
const PACKAGED_PLATFORM: bool = cfg!(target_os = "linux");
const HOST_MACOS: bool = cfg!(target_os = "macos");

#[derive(Debug, PartialEq, Eq)]
enum Standalone {
    Version,
    Help,
}

const HELP: &str = "\
Roost is a desktop app: run `roost` to open its window.
To drive a running Roost from a terminal or a script, use `roostctl`
(`roostctl --help`).

Usage: roost [-h | --help | -V | --version]

  -h, --help     Print this help
  -V, --version  Print the version
";

/// A flag that answers on its own when it is the whole command line.
/// Anything else, a file from the desktop entry's `%F` included, starts
/// the app as before.
fn standalone_flag(args: &[std::ffi::OsString]) -> Option<Standalone> {
    let [only] = args else {
        return None;
    };
    match only.to_str()? {
        "--version" | "-V" => Some(Standalone::Version),
        "--help" | "-h" => Some(Standalone::Help),
        _ => None,
    }
}

fn print_standalone(flag: &Standalone) -> anyhow::Result<()> {
    use std::io::Write as _;
    let text = match flag {
        Standalone::Version => format!("roost {}\n", env!("CARGO_PKG_VERSION")),
        Standalone::Help => HELP.to_string(),
    };
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}

fn main() -> anyhow::Result<()> {
    // First, so `roost --version` answers with no display, no log
    // directory and no running instance in the way.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(flag) = standalone_flag(&args) {
        return print_standalone(&flag);
    }
    #[cfg(target_os = "macos")]
    macos::menu::suppress_appkit_full_screen_item();
    let bundle_id = main_bundle_identifier();
    let profile = BundleProfile::resolve(host_default_kind(
        PACKAGED,
        PACKAGED_PLATFORM,
        HOST_MACOS,
        bundle_id.as_deref(),
    ))?;
    init_logging(&profile)?;
    match roost_ipc::raise_open_file_limit() {
        Ok((old, new)) => tracing::info!(old, new, "soft open-file limit"),
        Err(error) => tracing::warn!(%error, "raising the soft open-file limit failed"),
    }
    // Everything past this point can log, so route its `Err` through
    // tracing before it reaches `main`'s return — without this, an error
    // from here on reaches stderr only, never the log file.
    run(&profile, bundle_id.as_deref()).inspect_err(|error| tracing::error!("{error:#}"))
}

fn run(profile: &BundleProfile, bundle_id: Option<&str>) -> anyhow::Result<()> {
    roost_vt::install_image_decoder().context("install the Kitty PNG decoder")?;
    tracing::info!(
        bundle_id = bundle_id.unwrap_or("unbundled"),
        profile = profile.kind.as_str(),
        "resolved bundle identity"
    );
    // Profile resolution ran before the subscriber existed, so the
    // resolver's own stale-value warn was discarded; re-check now that
    // it can land in the log.
    if let Some(value) = roost_ipc::paths::unrecognized_profile_env() {
        tracing::warn!(
            value,
            profile = profile.kind.as_str(),
            "ROOST_BUNDLE_PROFILE not recognized; using the default profile"
        );
    }
    roost_engine::crash::install_panic_hook(
        profile.log_dir.clone(),
        profile.app_label,
        env!("CARGO_PKG_VERSION"),
    );
    forced_test_panic();

    // Before the locks and the bootstrap: without a display iced cannot
    // make its event loop and panics only after the bootstrap has bound
    // the socket and dialled the session (issue #712), most often when
    // `roost` was typed over ssh in place of `roostctl`.
    display_preflight(HOST_MACOS, |name| std::env::var_os(name))?;

    // Single-instance via flock-on-pidfile, one lock per resource: the
    // socket/bind lock (taken first) and the state lock. Both are fatal
    // if they fail for any reason other than contention — starting
    // without either guard is what the locks exist to prevent.
    let attempt =
        single_instance::acquire_locks(profile.socket_lock_path(), profile.state_lock_path());
    let locks = match attempt {
        Ok(locks) => locks,
        Err(single_instance::LocksError::SocketHeld { pid, .. }) => {
            activate_existing(profile, pid);
            return Ok(());
        }
        Err(single_instance::LocksError::StateHeld { pid, path }) => {
            // We hold the socket lock, so nothing is listening on our
            // socket: the holder is on a different runtime dir, with no
            // socket for us to activate it through. Refuse.
            return Err(anyhow::anyhow!(
                "another Roost (pid {pid}) is using this state directory; exiting \
                 rather than writing state.json from two processes.\nState lock: {}",
                path.display()
            ));
        }
        Err(error) => return Err(anyhow::anyhow!("single-instance lock failed: {error}")),
    };

    install_agent_env(profile);
    let app = App::bootstrap(profile, locks)?;
    let opening = app.window_opening();
    let initial = Arc::new(Mutex::new(Some(app)));
    let boot = {
        let initial = Arc::clone(&initial);
        move || {
            initial
                .lock()
                .expect("Iced bootstrap state lock poisoned")
                .take()
                .expect("Iced boot closure called more than once")
        }
    };

    iced::application(boot, update, view)
        .title(title)
        .theme(theme)
        .subscription(subscription)
        .font(include_bytes!("../../../third_party/inter/Inter-Regular.ttf").as_slice())
        .font(include_bytes!("../../../third_party/inter/Inter-Medium.ttf").as_slice())
        .font(include_bytes!("../../../third_party/inter/Inter-SemiBold.ttf").as_slice())
        .default_font(chrome::chrome_font(iced::font::Weight::Normal))
        .window(window_settings(profile, opening))
        .run()
        .context("run Iced application")
}

/// Hand every tab this UI spawns in-process the agent integration's
/// variables (a session's tabs get its own). After the locks, so a second
/// launch that only raises the first probes nothing.
fn install_agent_env(profile: &BundleProfile) {
    roost_engine::process::set_tab_env(roost_agent_install::tab_env::hook(profile));
}

/// Forces a panic when `ROOST_TEST_PANIC` is set, so the crash-report path
/// can be exercised end to end against a real binary. Env-gated the same way
/// as `ROOST_TEST_MODE`, and called before the single-instance lock so it can
/// never disturb a running instance.
fn forced_test_panic() {
    match std::env::var("ROOST_TEST_PANIC").as_deref() {
        Ok("1") => panic!("ROOST_TEST_PANIC: forced startup panic"),
        Ok("thread") => {
            // The join never returns — the hook aborts the process from the
            // spawned thread. It is here so main can't race ahead into app
            // init (and a real window) before the abort lands.
            // A spawn failure must not fall through into app init —
            // expect() panics on main, which the hook also catches.
            let handle = std::thread::Builder::new()
                .name("roost-test-panic".into())
                .spawn(|| panic!("ROOST_TEST_PANIC: forced thread panic"))
                .expect("ROOST_TEST_PANIC: failed to spawn panic thread");
            let _ = handle.join();
        }
        _ => {}
    }
}

/// Refuse to start on Linux when no desktop is reachable: none of the
/// variables winit dials an X11 or Wayland server through is set to a
/// non-empty value. macOS always has its window server.
fn display_preflight(
    host_macos: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> anyhow::Result<()> {
    let has_display = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
        .into_iter()
        .any(|name| var(name).is_some_and(|value| !value.is_empty()));
    if host_macos || has_display {
        return Ok(());
    }
    anyhow::bail!(
        "no display: DISPLAY, WAYLAND_DISPLAY and WAYLAND_SOCKET are all unset. \
         Start Roost from a desktop session; to drive a running Roost from here, \
         use `roostctl`."
    )
}

/// macOS `titlebar_transparent` drops the standard titlebar material so the
/// bar takes the window's own background, landing much closer to the Swift
/// app's solid `#24292C` band than the stock dark chrome. `title_hidden` and
/// `fullsize_content_view` stay off deliberately: the latter would slide
/// content under the titlebar, and `servicing.rs` reports
/// `terminal_top = BAND_HEIGHT` (the macOS pixel lane scans those rows), so
/// it is not a window-settings change alone. Linux `PlatformSpecific` is a
/// disjoint struct: `application_id` fills WM_CLASS (X11) / app_id (Wayland),
/// which winit otherwise leaves empty — the dynamic window title made an
/// empty class unfindable for tooling. The id comes from the resolved
/// profile, so a packaged build announces the production identity the
/// installed desktop entry already declares as its `StartupWMClass`; it is
/// the same id the notification adapter sends as its `desktop-entry` hint,
/// so shells group both under one identity.
///
/// `opening` is the frame `state.json` remembered (plan 074 §D5b). On
/// macOS iced applies a `Position::Specific` with `set_outer_position`
/// right after creation, so the window never shows at a default spot
/// first.
#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
fn window_settings(
    profile: &BundleProfile,
    opening: app::window_frame::OpeningFrame,
) -> window::Settings {
    window::Settings {
        size: opening.size,
        position: opening
            .position
            .map_or(window::Position::Default, window::Position::Specific),
        min_size: Some(app::MIN_WINDOW_SIZE),
        #[cfg(target_os = "macos")]
        platform_specific: window::settings::PlatformSpecific {
            titlebar_transparent: true,
            title_hidden: false,
            fullsize_content_view: false,
        },
        #[cfg(target_os = "linux")]
        platform_specific: window::settings::PlatformSpecific {
            application_id: profile.app_id.to_owned(),
            ..window::settings::PlatformSpecific::default()
        },
        ..window::Settings::default()
    }
}

/// Every message goes through here so the tab-strip reveal and the
/// exit-on-empty request have exactly one drain each: `reconcile()` queues
/// them, and it is reached through too many paths (click, keybind, palette,
/// notification click, raw IPC) for each of them to remember to carry the
/// task itself. Batched rather than chained — the dispatched task may be a
/// long-lived engine future, and neither drain must wait behind it. The
/// macOS menu-bar gate rides here for the same reason: every route
/// transition passes through some message, and only one of them is the
/// one that moved it. So does the terminal notice's generation, which
/// must see a notice that went away before it comes back, and the local
/// session's background resize wave, whose triggers are as scattered. And
/// so does the context menu's close, which follows whatever took input
/// from it or removed its row, by any path, and the terminals' pointer
/// cancel when anything rewraps the terminal widget. So does Secure
/// Keyboard Entry, whose inputs — the active tab, its prompt, the toggle —
/// move on as many paths, and so does which local session a lost
/// connection may start again, whose inputs — the mode, the slot, a
/// switch, an action on the host — do too.
fn update(app: &mut App, message: Message) -> Task<Message> {
    let dispatched = dispatch(app, message);
    app.observe_context_menu();
    app.sync_menu_gating();
    app.sync_secure_input();
    app.sync_session_respawn();
    let (_, notice) = app.observe_notice();
    app.observe_terminal_wrapping(notice.is_some());
    Task::batch([
        dispatched,
        app.take_tab_reveal_task().map_task(),
        app.take_exit_task().map_task(),
        app.take_background_resize_task().map_task(),
    ])
}

fn dispatch(app: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::EngineReady => app.service_engine_ready().map_task(),
        Message::EngineOp(result) => {
            app.engine_op_completed(result);
            Task::none()
        }
        Message::StatusTick => {
            app.expire_status();
            Task::none()
        }
        Message::PaletteRetryTick => app.take_palette_visibility_task().map_task(),
        Message::AttachRetryTick => {
            app.retry_pending_attachments();
            Task::none()
        }
        Message::ReorderHoldTick => {
            app.reorder_hold_tick();
            Task::none()
        }
        Message::PendingSelectionTick => {
            app.pending_selection_tick();
            Task::none()
        }
        Message::SelectionAutoscrollTick => {
            app.selection_autoscroll_tick();
            Task::none()
        }
        Message::AgentsClockTick => {
            app.agents_clock_tick();
            Task::none()
        }
        Message::FileDropDeadline => app.file_drop_deadline().map_task(),
        Message::FullScreenSettled(generation) => app.full_screen_settled(generation).map_task(),
        Message::BackgroundResizeDeadline => {
            app.background_resize_deadline();
            Task::none()
        }
        Message::WindowOpened(id) => app.window_opened(id).map_task().chain(
            window::scale_factor(id)
                .map(|scale| Message::WindowRescaled(scale, app::ScaleSource::Opened)),
        ),
        Message::WindowResized(id, size) => app.window_resized(id, size).map_task(),
        Message::WindowRescaled(scale_factor, source) => {
            app.window_rescaled(scale_factor, source);
            Task::none()
        }
        Message::WindowMoved(outer) => app.window_moved(outer).map_task(),
        Message::WindowFrameChecked(observed) => app.window_frame_checked(observed).map_task(),
        Message::WindowFrameDue {
            generation,
            mode,
            outer,
            content,
        } => {
            app.window_frame_due(generation, mode, outer, content);
            Task::none()
        }
        Message::WindowFocus(id, focused) => {
            let task = app.window_opened(id).map_task();
            app.native_window_focus(focused);
            task.chain(app.query_full_screen().map_task())
        }
        #[cfg(target_os = "linux")]
        Message::NotificationRaised { token, attempt } => {
            app.notification_raised(token, attempt);
            Task::none()
        }
        Message::ScreenshotCaptured(capture) => app.screenshot_captured(&capture).map_task(),
        Message::ClipboardReadCompleted { request_id, value } => {
            app.clipboard_read_completed(request_id, value).map_task()
        }
        Message::ClipboardWriteCompleted(request_id) => {
            app.clipboard_write_completed(request_id).map_task()
        }
        Message::ClipboardFilesRead { request_id, result } => {
            app.clipboard_files_read(request_id, result).map_task()
        }
        Message::PasteImageMaterialized {
            request_id,
            tab,
            result,
        } => app
            .paste_image_materialized(request_id, tab, result)
            .map_task(),
        Message::FilesInspected { id, result } => app.files_inspected(id, result).map_task(),
        Message::UploadSettled {
            host,
            gesture,
            index,
            result,
        } => app.upload_settled(host, gesture, index, result).map_task(),
        Message::Keyboard(event) => {
            app.observe_option_key(&event);
            app.keyboard(event).map_task()
        }
        Message::Ime(event) => {
            match event {
                // A session boundary cannot carry an older composition
                // across it — Iced's own `TextInput` drops its preedit on
                // `Opened` for the same reason.
                input_method::Event::Opened | input_method::Event::Closed => {
                    app.ime_session_boundary()
                }
                input_method::Event::Preedit(text, cursor) => app.ime_preedit(text, cursor),
                input_method::Event::Commit(text) => app.ime_commit(&text),
            }
            Task::none()
        }
        Message::CapturedOptionKey(event) => {
            app.observe_option_key(&event);
            Task::none()
        }
        Message::CapturedEscape => app.captured_escape().map_task(),
        Message::CapturedEnterRelease => {
            app.captured_enter_release();
            Task::none()
        }
        Message::AddHostTabFound { found, backwards } => {
            app.add_host_tab_found(found.as_ref(), backwards).map_task()
        }
        Message::AddHostPointerPressed => app.add_host_pointer_pressed().map_task(),
        Message::AddHostFocusResynced { found } => {
            app.add_host_focus_resynced(found.as_ref());
            Task::none()
        }
        Message::UrlOpenCompleted(result) => {
            app.url_open_completed(result);
            Task::none()
        }
        Message::FileOpenCompleted(result) => {
            app.file_open_completed(result);
            Task::none()
        }
        Message::FullScreenMode(mode) => {
            app.full_screen_mode(mode);
            Task::none()
        }
        Message::TerminalPointer(event) => match event {
            terminal_widget::TerminalPointer::Event(event) => app.pointer(event).map_task(),
            terminal_widget::TerminalPointer::Wheel(event) => app.wheel(event).map_task(),
            terminal_widget::TerminalPointer::Leave { tab } => {
                app.pointer_leave(tab);
                Task::none()
            }
        },
        Message::WindowFileDropped { window_id, path } => {
            app.file_dropped(window_id, path).map_task()
        }
        Message::RenameDraftChanged(draft) => {
            app.rename_draft_changed(draft);
            Task::none()
        }
        Message::TabStrip(event) => app.tab_strip_event(event).map_task(),
        Message::ProjectStrip(event) => app.project_strip_event(event).map_task(),
        Message::StripPointerReleased => app.strip_pointer_released().map_task(),
        Message::SidebarResizeDragged { width } => {
            app.sidebar_resize_dragged(width);
            Task::none()
        }
        Message::SidebarResizeEnded => {
            app.sidebar_resize_ended();
            Task::none()
        }
        Message::SidebarDragCollapsed => {
            app.sidebar_drag_collapsed();
            Task::none()
        }
        Message::AgentsSplitDragged { fraction, epoch } => {
            app.agents_split_dragged(fraction, epoch);
            Task::none()
        }
        Message::AgentsSplitEnded { epoch } => {
            app.agents_split_ended(epoch);
            Task::none()
        }
        Message::RenameSubmit => app.submit_rename_editor().map_task(),
        Message::RenamePointerDismiss => {
            app.rename_pointer_dismiss();
            Task::none()
        }
        Message::PaletteQueryChanged(query) => {
            app.palette_query_changed(&query);
            Task::none()
        }
        Message::PaletteActivate(id) => app.palette_activate(&id).map_task(),
        Message::PaletteConfirm => app.palette_confirm().map_task(),
        Message::PaletteDismiss => app.palette_pointer_dismiss().map_task(),
        Message::PaletteCardPressed
        | Message::ConfirmDeleteCardPressed
        | Message::ContextMenuPanelPressed => Task::none(),
        Message::ContextMenuRequested { target, at } => {
            app.context_menu_requested(target, at);
            Task::none()
        }
        Message::ContextMenuHovered(index) => {
            app.context_menu_hovered(index);
            Task::none()
        }
        Message::ContextMenuChosen(action) => app.context_menu_chosen(action).map_task(),
        Message::ContextMenuDismiss => {
            app.close_context_menu();
            Task::none()
        }
        Message::PaletteScrolled => {
            app.palette_scrolled();
            Task::none()
        }
        Message::PaletteVisibilityMeasured {
            session,
            revision,
            measurement_generation,
            reveal,
            visibility,
        } => {
            app.palette_visibility_measured(
                session,
                revision,
                measurement_generation,
                reveal,
                visibility,
            );
            Task::none()
        }
        // Ending the run loop drops the program state, so `App::drop`
        // (workspace flush + fsync) runs — no `process::exit` anywhere on
        // this path.
        Message::Exit => iced::exit(),
        message @ (Message::ProjectSelected(_)
        | Message::BeginRenameProject(_)
        | Message::AgentSelected(_)
        | Message::CycleAgentPanelSort
        | Message::TakeSize(_)
        | Message::TabSelected(_)
        | Message::BeginRenameTab(_)
        | Message::CloseTab(_)
        | Message::NewTab
        | Message::NewProject
        | Message::HostReconnect(_)
        | Message::NoticeAction { .. }
        | Message::HostFidelityAction(_)
        | Message::AddHostNameChanged(_)
        | Message::AddHostSocketChanged(_)
        | Message::AddHostSubmit
        | Message::AddHostConfirmPressed
        | Message::HostDialogCancel
        | Message::HostDialogCardPressed
        | Message::HostStopConfirm
        | Message::LocalSwitchConfirm
        | Message::CliLinkCardConfirm
        | Message::HostRestartConfirm
        | Message::HostBootstrapConfirm
        | Message::AgentHooksToggled(_)
        | Message::AgentHooksConfirm
        | Message::ConfirmDeleteCancel
        | Message::ConfirmDeleteConfirm) => message.apply(app).map_task(),
    }
}

fn view(app: &App) -> iced::Element<'_, Message> {
    strip_reorder::ReleaseBoundary::new(app.view(), app.has_drag_preview()).into()
}

/// Which state-conditional members the subscription set carries. Kept as
/// a plain value so the state → armed-members mapping is testable without
/// a window, a renderer, or a bootstrapped `App`.
///
/// Mostly timers, and one event listener: `add_host_pointer` is a second
/// `listen_with` armed only while the Add Host card is up, so the rest of
/// the app never pays a message per mouse press for a dialog that is not
/// open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ArmedTimers {
    status: bool,
    palette_retry: bool,
    attach_retry: bool,
    reorder_hold: bool,
    add_host_pointer: bool,
    pending_selection: bool,
    selection_autoscroll: bool,
    agents_clock: bool,
}

impl ArmedTimers {
    fn of(app: &App) -> Self {
        Self {
            status: app.status_active(),
            palette_retry: app.palette_retry_pending(),
            attach_retry: app.attach_retry_pending(),
            reorder_hold: app.reorder_hold_pending(),
            add_host_pointer: app.add_host_dialog_open(),
            pending_selection: app.pending_selection_waiting(),
            selection_autoscroll: app.selection_autoscroll_pending(),
            agents_clock: app.agents_clock_armed(),
        }
    }

    /// How many conditional members this state should contribute — the
    /// expected-length term the subscription test asserts against.
    #[cfg(test)]
    fn count(self) -> usize {
        usize::from(self.status)
            + usize::from(self.palette_retry)
            + usize::from(self.attach_retry)
            + usize::from(self.reorder_hold)
            + usize::from(self.add_host_pointer)
            + usize::from(self.pending_selection)
            + usize::from(self.selection_autoscroll)
            + usize::from(self.agents_clock)
    }
}

fn subscription(app: &App) -> Subscription<Message> {
    subscription_with(app.wake_handle(), ArmedTimers::of(app))
}

fn subscription_with(wake: Arc<tokio::sync::Notify>, armed: ArmedTimers) -> Subscription<Message> {
    let mut members = vec![
        // Unconditional, and identified by a constant hash: the wake
        // stream must survive every conditional member joining or leaving
        // this batch, because a restarted stream can drop a permit.
        engine_feed::wake_subscription(wake),
        window::open_events().map(Message::WindowOpened),
        window::resize_events().map(|(id, size)| Message::WindowResized(id, size)),
        window::events().filter_map(|(id, event)| window_event_message(id, event)),
        event::listen_with(|event, status, _window| {
            let Event::Keyboard(event) = event else {
                return None;
            };
            match status {
                event::Status::Ignored => Some(Message::Keyboard(event)),
                event::Status::Captured if is_escape_press(&event) => Some(Message::CapturedEscape),
                event::Status::Captured if is_enter_release(&event) => {
                    Some(Message::CapturedEnterRelease)
                }
                event::Status::Captured if input::OptionSides::observes(&event) => {
                    Some(Message::CapturedOptionKey(event))
                }
                event::Status::Captured => None,
            }
        }),
    ];
    // Every remaining unconditional member above is event-driven: with
    // the 16 ms tick gone, an idle app schedules no timer at all. Each
    // conditional member's recipe is its interval plus the TypeId of its
    // mapping closure, so two of them sharing an interval is not a
    // collision — `conditional_timers_join_the_subscription_set_only_with_the_state_that_needs_them`
    // holds that.
    if armed.status {
        members.push(time::every(app::STATUS_TICK_INTERVAL).map(|_| Message::StatusTick));
    }
    if armed.palette_retry {
        members.push(time::every(app::PALETTE_RETRY_INTERVAL).map(|_| Message::PaletteRetryTick));
    }
    if armed.attach_retry {
        members.push(time::every(app::ATTACH_RETRY_INTERVAL).map(|_| Message::AttachRetryTick));
    }
    if armed.reorder_hold {
        members.push(time::every(app::host_reorder_hold_tick()).map(|_| Message::ReorderHoldTick));
    }
    if armed.pending_selection {
        members.push(
            time::every(app::PENDING_SELECTION_TICK_INTERVAL)
                .map(|_| Message::PendingSelectionTick),
        );
    }
    if armed.selection_autoscroll {
        members.push(
            time::every(app::SELECTION_AUTOSCROLL_INTERVAL)
                .map(|_| Message::SelectionAutoscrollTick),
        );
    }
    if armed.agents_clock {
        members.push(time::every(app::AGENTS_CLOCK_INTERVAL).map(|_| Message::AgentsClockTick));
    }
    if armed.add_host_pointer {
        // Deliberately status-blind, unlike the keyboard member above: a
        // press into a `text_input` IS captured, and that is precisely the
        // press that moves widget focus out from under the drawn ring.
        // Its own closure, so its recipe hash cannot collide with the
        // keyboard listener's.
        members.push(event::listen_with(|event, _status, _window| {
            matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            )
            .then_some(Message::AddHostPointerPressed)
        }));
    }
    Subscription::batch(members)
}

fn window_event_message(id: window::Id, event: window::Event) -> Option<Message> {
    match event {
        window::Event::Focused => Some(Message::WindowFocus(id, true)),
        window::Event::Rescaled(scale_factor) => Some(Message::WindowRescaled(
            scale_factor,
            app::ScaleSource::Moved,
        )),
        window::Event::Unfocused => Some(Message::WindowFocus(id, false)),
        window::Event::FileDropped(path) => Some(Message::WindowFileDropped {
            window_id: id,
            path,
        }),
        window::Event::Moved(outer) if app::window_frame::REMEMBERS_WINDOW_FRAME => {
            Some(Message::WindowMoved(outer))
        }
        _ => None,
    }
}

#[cfg(target_os = "macos")]
fn check_window_frame(id: window::Id, check: app::window_frame::FrameCheck) -> Task<Message> {
    window::run(id, move |window| macos::window_frame::check(window, check))
        .map(Message::WindowFrameChecked)
}

/// Nothing to check where nothing is remembered, and nothing asks.
#[cfg(not(target_os = "macos"))]
fn check_window_frame(_id: window::Id, _check: app::window_frame::FrameCheck) -> Task<Message> {
    Task::done(Message::WindowFrameChecked(None))
}

/// Text inputs capture Escape before `keyboard::listen`, but Escape is an
/// application-level cancel for inline rename and palette frames. Forward that
/// one captured press while keeping captured Enter/printable input widget-owned
/// so submit and activation cannot dispatch twice.
fn is_escape_press(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: Key::Named(Named::Escape),
            repeat: false,
            ..
        }
    )
}

fn is_enter_release(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyReleased {
            key: Key::Named(Named::Enter),
            ..
        }
    )
}

fn title(app: &App) -> String {
    app.window_title(&HOME_DIR)
}

fn theme(_app: &App) -> Theme {
    Theme::Dark
}

fn init_logging(profile: &BundleProfile) -> anyhow::Result<()> {
    std::fs::create_dir_all(&profile.log_dir)
        .with_context(|| format!("create log directory {}", profile.log_dir.display()))?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.log_path())
        .with_context(|| format!("open {}", profile.log_path().display()))?;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(Mutex::new(file)),
        )
        .try_init()
        .map_err(|error| anyhow::anyhow!("initialize tracing: {error}"))?;
    Ok(())
}

fn activate_existing(profile: &BundleProfile, pid: i32) {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            runtime.block_on(async {
                let activate = async {
                    let mut client = IpcClient::connect(&profile.socket_path).await?;
                    client
                        .call_raw(ops::APP_ACTIVATE, serde_json::json!({}))
                        .await?;
                    anyhow::Ok(())
                };
                tokio::time::timeout(Duration::from_secs(2), activate)
                    .await
                    .map_err(std::io::Error::other)?
                    .map_err(std::io::Error::other)
            })
        });
    if let Err(error) = result {
        tracing::warn!(
            pid,
            error = %error,
            "Roost (Iced) is already running, but activating it failed"
        );
    }
}

/// How long a dropped batch's `metadata` walk may take before the
/// gesture gives up on it. Generous — it is a stall guard, not a
/// deadline: a hung network mount is the case it exists for, and nothing
/// waiting on a gesture may wait forever (plan 047 §3.4).
const INSPECT_BUDGET: Duration = Duration::from_secs(30);

fn inspect_budget() -> Duration {
    INSPECT_BUDGET.mul_f64(crate::host_conn::task::scale())
}

/// Bring the window to the front. A click's activation token is spent
/// first, through [`linux::wayland`] (which says why `gain_focus` alone does
/// not reach a Wayland compositor); `gain_focus` still follows, and is what
/// raises an X11 window.
#[cfg(target_os = "linux")]
fn raise(id: window::Id, token: Option<String>) -> Task<Message> {
    let Some(token) = token else {
        return window::gain_focus(id);
    };
    window::run(id, move |window| {
        let attempt = linux::wayland::activate(window, &token);
        Message::NotificationRaised { token, attempt }
    })
    .chain(window::gain_focus(id))
}

#[cfg(not(target_os = "linux"))]
fn raise(id: window::Id, _token: Option<String>) -> Task<Message> {
    window::gain_focus(id)
}

trait UiTask {
    fn map_task(self) -> Task<Message>;
}

impl UiTask for app::UiTask {
    fn map_task(self) -> Task<Message> {
        match self {
            app::UiTask::None => Task::none(),
            app::UiTask::Then(first, second) => first.map_task().chain(second.map_task()),
            app::UiTask::Alongside(first, second) => {
                Task::batch([first.map_task(), second.map_task()])
            }
            app::UiTask::EngineOp(future) => Task::future(future).map(Message::EngineOp),
            app::UiTask::Raise { id, token } => raise(id, token),
            app::UiTask::FocusWidget(id) => iced::widget::operation::focus(id),
            app::UiTask::SelectAllWidget(id) => iced::widget::operation::select_all(id),
            // `iced::widget::operation` has a Task-returning `focus` but no
            // `unfocus`, so this runs the core operation directly.
            app::UiTask::UnfocusWidgets => iced::advanced::widget::operate(
                iced::advanced::widget::operation::focusable::unfocus::<()>(),
            )
            .discard(),
            app::UiTask::AddHostTabStep { backwards } => {
                iced::advanced::widget::operate(focus_probe::find_focused_or_none())
                    .map(move |found| Message::AddHostTabFound { found, backwards })
            }
            app::UiTask::AddHostFocusResync => {
                iced::advanced::widget::operate(focus_probe::find_focused_or_none())
                    .map(|found| Message::AddHostFocusResynced { found })
            }
            app::UiTask::Resize(id, size) => window::resize(id, size),
            app::UiTask::Screenshot(id) => window::screenshot(id).map(Message::ScreenshotCaptured),
            app::UiTask::ClipboardRead { request_id, target } => {
                let message = move |value| Message::ClipboardReadCompleted { request_id, value };
                match target {
                    roost_engine::ipc::ClipboardOp::System => iced::clipboard::read().map(message),
                    // iced's primary-selection calls are no-ops on macOS;
                    // the selection is the named pasteboard (plan 073 D1).
                    #[cfg(target_os = "macos")]
                    roost_engine::ipc::ClipboardOp::Selection => Task::perform(
                        tokio::task::spawn_blocking(macos::pasteboard::selection_read),
                        move |joined| {
                            message(joined.unwrap_or_else(|error| {
                                tracing::warn!(%error, "selection pasteboard read did not join");
                                None
                            }))
                        },
                    ),
                    #[cfg(not(target_os = "macos"))]
                    roost_engine::ipc::ClipboardOp::Selection => {
                        iced::clipboard::read_primary().map(message)
                    }
                }
            }
            app::UiTask::ClipboardWrite {
                request_id,
                target,
                text,
            } => {
                let done = Task::done(Message::ClipboardWriteCompleted(request_id));
                match target {
                    roost_engine::ipc::ClipboardOp::System => {
                        iced::clipboard::write(text).chain(done)
                    }
                    #[cfg(target_os = "macos")]
                    roost_engine::ipc::ClipboardOp::Selection => Task::perform(
                        tokio::task::spawn_blocking(move || {
                            macos::pasteboard::selection_write(&text)
                        }),
                        move |joined| {
                            let written = joined.map_err(|error| error.to_string());
                            if let Err(error) = written.and_then(|written| written) {
                                tracing::warn!(%error, "selection pasteboard write failed");
                            }
                            Message::ClipboardWriteCompleted(request_id)
                        },
                    ),
                    #[cfg(not(target_os = "macos"))]
                    roost_engine::ipc::ClipboardOp::Selection => {
                        iced::clipboard::write_primary(text).chain(done)
                    }
                }
            }
            app::UiTask::ClipboardReadFiles { request_id } => Task::perform(
                paste_image::bounded(
                    "clipboard files",
                    paste_image::read_budget(),
                    tokio::task::spawn_blocking(paste_image::read_file_list),
                ),
                move |result| Message::ClipboardFilesRead { request_id, result },
            ),
            // Answered from the blocking closure, as `ClipboardWriteImage`
            // is below and for the same reason.
            app::UiTask::ClipboardWriteFiles {
                request_id,
                paths,
                reply,
            } => Task::perform(
                tokio::task::spawn_blocking(move || {
                    let _ = reply.send(paste_image::write_files(&paths));
                }),
                move |_joined| Message::ClipboardWriteCompleted(request_id),
            ),
            // The reply is answered from inside the blocking closure
            // rather than from the completion arm: `Task::perform`'s
            // mapper is an `Fn`, so it cannot consume a oneshot sender,
            // and this is the only place the platform's own verdict is
            // in hand. A panic there drops the sender, which the
            // dispatcher reports as `internal` — the queue still
            // resumes below.
            app::UiTask::ClipboardWriteImage {
                request_id,
                png,
                reply,
            } => Task::perform(
                tokio::task::spawn_blocking(move || {
                    let _ = reply.send(paste_image::write_png(&png));
                }),
                move |_joined| Message::ClipboardWriteCompleted(request_id),
            ),
            app::UiTask::OpenUrl { url } => {
                Task::perform(url_launcher::open(url), Message::UrlOpenCompleted)
            }
            app::UiTask::OpenFile { path, seed } => Task::perform(
                url_launcher::open_file(path, seed),
                Message::FileOpenCompleted,
            ),
            app::UiTask::ToggleFullScreen(id) => window::mode(id)
                .then(move |mode| {
                    window::set_mode::<Message>(
                        id,
                        if mode == window::Mode::Fullscreen {
                            window::Mode::Windowed
                        } else {
                            window::Mode::Fullscreen
                        },
                    )
                })
                .chain(window::mode(id).map(Message::FullScreenMode)),
            app::UiTask::QueryFullScreen(id) => window::mode(id).map(Message::FullScreenMode),
            // `spawn_blocking` is legal here because iced_winit wraps every
            // `update` in `Executor::enter`, i.e. this runs inside the
            // application's tokio runtime. The blocking pool is what keeps
            // the clipboard round-trip and the PNG encode off the UI thread.
            app::UiTask::PasteImageProbe {
                request_id,
                tab,
                sink,
            } => Task::perform(
                paste_image::bounded(
                    "clipboard image",
                    paste_image::read_budget(),
                    tokio::task::spawn_blocking(move || paste_image::probe(sink)),
                ),
                move |result| Message::PasteImageMaterialized {
                    request_id,
                    tab,
                    result,
                },
            ),
            // Bounded: a `metadata` on a hung mount would otherwise hold
            // the gesture's slot — and its reply — for the life of the
            // process.
            app::UiTask::InspectFiles { id, paths } => Task::perform(
                tokio::time::timeout(
                    inspect_budget(),
                    tokio::task::spawn_blocking(move || app::file_transfer::inspect(paths)),
                ),
                move |settled| {
                    let result = match settled {
                        Ok(Ok(candidates)) => Ok(candidates),
                        Ok(Err(error)) => {
                            tracing::warn!(id, %error, "file inspection did not join");
                            Err("inspecting the dropped files did not finish".to_string())
                        }
                        Err(_) => {
                            tracing::warn!(id, "file inspection ran past its budget");
                            Err("inspecting the dropped files took too long".to_string())
                        }
                    };
                    Message::FilesInspected { id, result }
                },
            ),
            app::UiTask::Upload {
                host,
                gesture,
                index,
                future,
            } => Task::future(future).map(move |result| Message::UploadSettled {
                host,
                gesture,
                index,
                result,
            }),
            app::UiTask::FullScreenSettle { delay, generation } => {
                Task::perform(tokio::time::sleep(delay), move |()| {
                    Message::FullScreenSettled(generation)
                })
            }
            app::UiTask::CheckWindowFrame { id, check } => check_window_frame(id, check),
            // The mode, position and size are read at the deadline, not
            // remembered from before it: a full-screen transition can start
            // inside the 500 ms, and the events can be wrong or missing (see
            // `WindowFrameMemory::save_due`).
            app::UiTask::WindowFrameDeadline {
                id,
                delay,
                generation,
            } => Task::future(tokio::time::sleep(delay))
                .then(move |()| window::mode(id))
                .then(move |mode| window::position(id).map(move |outer| (mode, outer)))
                .then(move |(mode, outer)| {
                    window::size(id).map(move |content| Message::WindowFrameDue {
                        generation,
                        mode,
                        outer,
                        content,
                    })
                }),
            app::UiTask::FileDropDeadline(delay) => {
                Task::perform(tokio::time::sleep(delay), |()| Message::FileDropDeadline)
            }
            app::UiTask::BackgroundResizeDeadline(delay) => {
                Task::perform(tokio::time::sleep(delay), |()| {
                    Message::BackgroundResizeDeadline
                })
            }
            app::UiTask::PaletteVisibility {
                scroll_id,
                row_id,
                session,
                revision,
                measurement_generation,
                reveal,
            } => {
                let message = move |visibility| Message::PaletteVisibilityMeasured {
                    session,
                    revision,
                    measurement_generation,
                    reveal,
                    visibility,
                };
                if reveal {
                    iced::advanced::widget::operate(palette_scroll::ensure_visible(
                        palette_scroll::Axis::Vertical,
                        scroll_id,
                        row_id,
                    ))
                    .map(message)
                } else {
                    iced::advanced::widget::operate(palette_scroll::measure_visible(
                        palette_scroll::Axis::Vertical,
                        scroll_id,
                        row_id,
                    ))
                    .map(message)
                }
            }
            // Fire-and-forget: the outcome carries no state the app needs
            // (nothing retries — the next activation issues a fresh
            // reveal), and the operation logs its own geometry pass under
            // `RUST_LOG=roost_iced=debug`.
            app::UiTask::RevealTab { scroll_id, pill_id } => {
                iced::advanced::widget::operate(palette_scroll::ensure_visible(
                    palette_scroll::Axis::Horizontal,
                    scroll_id,
                    pill_id,
                ))
                .discard()
            }
            app::UiTask::SnapToTop(id) => {
                iced::widget::operation::snap_to(id, iced::widget::operation::RelativeOffset::START)
            }
            // One message hop before `iced::exit()`, deliberately. The
            // `project.delete` that emptied the workspace is served on the
            // engine runtime: its handler mutates the workspace (which
            // publishes the broadcast this exit rides in on) and only then
            // writes the reply frame. Exiting inside the same update would
            // put the socket teardown in a race with that write; the hop
            // pushes the exit to a later update, after the runtime has been
            // round-tripped.
            app::UiTask::Exit => Task::done(Message::Exit),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::hash::Hasher as _;

    use super::*;
    use iced::advanced::subscription;
    use iced::keyboard::key::{Code, Physical};
    use iced::keyboard::Location;

    #[test]
    fn only_a_lone_version_or_help_flag_answers_on_its_own() {
        let flag = |args: &[&str]| {
            let args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            standalone_flag(&args)
        };
        assert_eq!(flag(&[]), None);
        assert_eq!(flag(&["--version"]), Some(Standalone::Version));
        assert_eq!(flag(&["-V"]), Some(Standalone::Version));
        assert_eq!(flag(&["--help"]), Some(Standalone::Help));
        assert_eq!(flag(&["-h"]), Some(Standalone::Help));
        assert_eq!(flag(&["file.txt"]), None);
        assert_eq!(flag(&["--version", "x"]), None);
    }

    #[test]
    fn linux_starts_only_with_a_non_empty_x11_or_wayland_variable() {
        let only = |set: &'static str, value: &'static str| {
            move |name: &str| (name == set).then(|| value.into())
        };
        let refusal = display_preflight(false, |_| None).unwrap_err();
        assert!(refusal.to_string().contains("roostctl"), "{refusal}");
        assert!(display_preflight(false, only("DISPLAY", "")).is_err());
        assert!(display_preflight(false, only("DISPLAY", ":0")).is_ok());
        assert!(display_preflight(false, only("WAYLAND_DISPLAY", "wayland-1")).is_ok());
        assert!(display_preflight(false, only("WAYLAND_SOCKET", "3")).is_ok());
    }

    #[test]
    fn macos_starts_without_any_display_variable() {
        assert!(display_preflight(true, |_| None).is_ok());
    }

    fn press(key: Key) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: Physical::Code(Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }
    }

    /// The ids Iced's tracker keys this subscription set on.
    fn recipe_ids(subscription: Subscription<Message>) -> Vec<u64> {
        subscription::into_recipes(subscription)
            .iter()
            .map(|recipe| {
                let mut hasher = subscription::Hasher::default();
                recipe.hash(&mut hasher);
                hasher.finish()
            })
            .collect()
    }

    /// One member per bit, in field order.
    fn armed(bits: u16) -> ArmedTimers {
        let bit = |n: u16| bits & (1 << n) != 0;
        ArmedTimers {
            status: bit(0),
            palette_retry: bit(1),
            attach_retry: bit(2),
            reorder_hold: bit(3),
            add_host_pointer: bit(4),
            pending_selection: bit(5),
            selection_autoscroll: bit(6),
            agents_clock: bit(7),
        }
    }

    /// The five members an idle app always carries: the engine wake plus
    /// the window-open, window-resize, window-event and keyboard
    /// listeners. All four listeners are event-driven and the wake only
    /// fires when the feed is fed, so this count is also the "no periodic
    /// wakeups when idle" guard — a timer that crept back into the
    /// unconditional set would move it.
    const UNCONDITIONAL_MEMBERS: usize = 5;

    /// The whole point of the conditional members: an idle app carries
    /// none of them, each piece of live state adds exactly its own, and
    /// none of them displaces an unconditional member — the wake stream
    /// least of all, whose identity must survive this churn.
    #[test]
    fn conditional_timers_join_the_subscription_set_only_with_the_state_that_needs_them() {
        let wake = Arc::new(tokio::sync::Notify::new());
        let idle = recipe_ids(subscription_with(Arc::clone(&wake), ArmedTimers::default()));
        assert_eq!(ArmedTimers::default().count(), 0, "idle arms no timer");
        assert_eq!(
            idle.len(),
            UNCONDITIONAL_MEMBERS,
            "an idle app subscribes to the wake and the window/keyboard events, nothing periodic"
        );

        // Every combination, so a member that forgot its own arming
        // condition (or shares a recipe id with another) is caught.
        for bits in 0u16..256 {
            let timers = armed(bits);
            let ids = recipe_ids(subscription_with(Arc::clone(&wake), timers));
            let unique: HashSet<u64> = ids.iter().copied().collect();
            assert_eq!(
                unique.len(),
                ids.len(),
                "{timers:?}: two members sharing a recipe id would silently drop one"
            );
            assert_eq!(
                ids.len(),
                idle.len() + timers.count(),
                "{timers:?}: armed member count"
            );
            assert!(
                idle.iter().all(|id| unique.contains(id)),
                "{timers:?}: the unconditional members keep their identity"
            );
        }
    }

    #[test]
    fn captured_keyboard_forwarding_recognizes_escape_only() {
        assert!(is_escape_press(&press(Key::Named(Named::Escape))));
        assert!(!is_escape_press(&press(Key::Named(Named::Enter))));
        assert!(!is_escape_press(&press(Key::Character("x".into()))));
    }

    #[test]
    fn captured_enter_release_is_forwarded_for_failed_submit_rearming() {
        let keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            location,
            modifiers,
            ..
        } = press(Key::Named(Named::Enter))
        else {
            unreachable!()
        };
        let release = keyboard::Event::KeyReleased {
            key,
            modified_key,
            physical_key,
            location,
            modifiers,
        };
        assert!(is_enter_release(&release));
        assert!(!is_enter_release(&press(Key::Named(Named::Enter))));
    }

    #[test]
    fn native_file_drop_mapping_preserves_window_and_raw_path() {
        let id = window::Id::unique();
        let path = std::path::PathBuf::from("/tmp/My File.png");
        let message = window_event_message(id, window::Event::FileDropped(path.clone()))
            .expect("file drop maps to an application message");
        let Message::WindowFileDropped {
            window_id,
            path: mapped,
        } = message
        else {
            panic!("unexpected native file-drop message")
        };
        assert_eq!(window_id, id);
        assert_eq!(mapped, path);
        assert!(window_event_message(id, window::Event::FilesHoveredLeft).is_none());
    }

    #[test]
    fn a_rescale_reaches_the_app_with_its_scale_factor() {
        let message = window_event_message(window::Id::unique(), window::Event::Rescaled(1.5));
        assert!(
            matches!(
                message,
                Some(Message::WindowRescaled(scale, app::ScaleSource::Moved)) if scale == 1.5
            ),
            "a rescale must map to a display move at 1.5"
        );
    }

    #[test]
    fn only_a_packaged_linux_build_adopts_the_production_profile() {
        assert_eq!(
            default_profile_kind(true, true),
            BundleProfileKind::Linux,
            "the Linux .deb adopts the `roost` namespace in place"
        );
        assert_eq!(default_profile_kind(true, false), BundleProfileKind::Iced);
        assert_eq!(default_profile_kind(false, true), BundleProfileKind::Iced);
        assert_eq!(default_profile_kind(false, false), BundleProfileKind::Iced);
    }

    #[test]
    fn only_the_production_bundle_resolves_the_mac_profile() {
        assert_eq!(
            mac_bundle_default_kind(Some("ai.stridelabs.Roost")),
            BundleProfileKind::Mac,
            "the shipped Roost.app adopts the paths the Swift app used"
        );
        assert_eq!(
            mac_bundle_default_kind(Some(ICED_BUNDLE_ID)),
            BundleProfileKind::Iced
        );
        assert_eq!(
            mac_bundle_default_kind(Some("ai.stridelabs.Roost.other")),
            BundleProfileKind::Iced,
            "a prefix of the production id is not the production id"
        );
        assert_eq!(
            mac_bundle_default_kind(Some("com.example.Other")),
            BundleProfileKind::Iced
        );
        assert_eq!(
            mac_bundle_default_kind(None),
            BundleProfileKind::Iced,
            "a bare binary has no main-bundle identifier"
        );
    }

    /// The probe must not reach the non-macOS default: a packaged Linux
    /// build still resolves `Linux` no matter what the (always-`None`)
    /// bundle id says.
    #[test]
    fn only_macos_defers_to_the_bundle_probe() {
        assert_eq!(
            host_default_kind(true, true, false, None),
            BundleProfileKind::Linux
        );
        assert_eq!(
            host_default_kind(true, true, false, Some(ICED_BUNDLE_ID)),
            BundleProfileKind::Linux
        );
        assert_eq!(
            host_default_kind(true, true, false, Some(PRODUCTION_BUNDLE_ID)),
            BundleProfileKind::Linux
        );
        assert_eq!(
            host_default_kind(false, false, true, Some(PRODUCTION_BUNDLE_ID)),
            BundleProfileKind::Mac
        );
        assert_eq!(
            host_default_kind(true, true, true, None),
            BundleProfileKind::Iced,
            "on macOS the bundle probe decides, not the packaging feature"
        );
        assert_eq!(
            host_default_kind(false, false, false, None),
            BundleProfileKind::Iced
        );
    }

    /// A bare `cargo test` binary is never inside a `.app`, so the probe must
    /// report `None` rather than picking up some ambient bundle. On Linux
    /// this is the stub; on macOS it is the real CFBundle read, which is the
    /// case worth pinning (an unbundled process HAS a main bundle — only its
    /// identifier is nil).
    #[test]
    fn an_unbundled_process_reports_no_identifier() {
        assert_eq!(main_bundle_identifier(), None);
    }

    /// The four-cell test above never compiles the feature, so it passes
    /// whether or not the gate reaches the call site. This one asserts on
    /// `PACKAGED` — the same const `main` resolves from — so it fails if the
    /// feature stops flowing to the profile decision. Asserting a locally
    /// re-evaluated `cfg!(feature = ...)` here instead would be tautological.
    ///
    /// A misspelled feature name is caught earlier and harder: an unknown
    /// name makes `cfg!` an `unexpected_cfgs` warning, and both the Makefile
    /// and CI lint this crate with `-D warnings`.
    #[cfg(feature = "linux-package")]
    #[test]
    fn the_packaging_feature_reaches_the_profile_decision() {
        // Passing `PACKAGED` (not a re-evaluated `cfg!`) is what makes this
        // real: if the feature stopped reaching `main`'s const, this would be
        // `default_profile_kind(false, true)` — `Iced`, and the test fails.
        assert_eq!(
            default_profile_kind(PACKAGED, true),
            BundleProfileKind::Linux,
            "a packaged Linux build must adopt the production profile"
        );
    }
}
