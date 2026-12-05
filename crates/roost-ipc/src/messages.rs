//! Wire-format types. Mirrors `docs/reference/ipc.md` 1:1.
//!
//! All identifier fields (tab/project ids) are 64-bit ints but
//! serialize as JSON strings via the [`string_int64`] helper module —
//! JSON numbers lose precision past 2^53 and the legacy proto schema
//! gives us int64 ids.
//!
//! Byte payloads use base64 via [`bytes_base64`]. Tested for binary
//! fidelity (0x00..0xff round-trip) in `tests/binary_fidelity.rs`.
//!
//! Server-side request structs carry `#[serde(deny_unknown_fields)]`
//! so unknown fields are rejected (matches the strict server policy
//! in the spec). Response and event structs do NOT carry that
//! attribute — clients see them as permissive, allowing the server
//! to add fields in a backwards-compatible way.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent::{AgentLifecycle, AgentTabState, DroppedReports, Ownership, ShellState};
use crate::local_route::LocalBackendMode;
use crate::process::TabProcess;
use crate::program_status::ProgramStatusSummary;

// ============================================================================
// Shared types
// ============================================================================

/// `TabState` — JSON string enum. Values: `"none"`, `"running"`,
/// `"needs_input"`, `"idle"`. The legacy proto's `TAB_STATE_UNSPECIFIED`
/// is intentionally omitted; the server always picks a concrete state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TabState {
    #[default]
    None,
    Running,
    NeedsInput,
    Idle,
}

/// Tab snapshot. Used in `tab.open` / `tab.list` / `tab.opened` event.
///
/// `state` and `hook_active` are **derived**, not stored alongside what
/// they derive from. `hook_active` is the hook layer's
/// (`crate::agent::is_live`); `state` is the composed lifecycle's legacy
/// projection: [`Self::program_status`]'s `effective_lifecycle` when the
/// tab has program-status records, else `crate::agent::effective` of the
/// three agent axes below. They stay on the wire because every shipped
/// client reads them; `state` stays a closed four-value enum for the
/// reason spelled out on [`crate::agent::effective`].
///
/// The axes themselves carry `#[serde(default)]` without exception so an
/// older client decoding a newer server — and the reverse — keeps
/// working while the two UIs land in separate commits (plan 002 §3.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tab {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub id: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    pub title: String,
    pub cwd: String,
    pub state: TabState,
    pub has_notification: bool,
    pub is_active: bool,
    pub user_titled: bool,
    pub position: i32,
    pub created_at: i64,
    pub last_active: i64,
    pub hook_active: bool,
    #[serde(default)]
    pub shell_state: ShellState,
    #[serde(default)]
    pub agent_lifecycle: AgentLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownership: Option<Ownership>,
    /// Whether the tab's PTY is at a password prompt right now: line mode
    /// with echo off (`ICANON && !ECHO`), sampled off the PTY master. Live
    /// state, never persisted.
    ///
    /// Omitted while `false`, so every tab a server sends without it — an
    /// older session's included — reads as not at a prompt, and a vector
    /// recorded before the field existed still round-trips byte for byte.
    #[serde(default, skip_serializing_if = "is_false")]
    pub password_input: bool,
    /// Agent reports this tab's server dropped (`tab.agent_report`
    /// answered `accepted: false`), plus a count of program-status vetoes,
    /// which were accepted: how many, and the latest drop. A veto is
    /// counted once per `(source, session_id)` stream and never becomes
    /// `last`. Live diagnostic state on the server that holds the tab,
    /// never persisted and carried by no event, so read it from that
    /// server. Omitted until a report is dropped or vetoed.
    ///
    /// Decoded leniently: a record this build can't read (a newer
    /// server's new `reason`, say) reads as absent rather than failing
    /// the whole `Tab`, since a diagnostic must never cost a client its
    /// tab list.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_dropped_reports"
    )]
    pub dropped_reports: Option<DroppedReports>,
    /// The tab's program status (OSC 7501) composed with its hook layer;
    /// see [`ProgramStatusSummary`]. Present while the tab has any record.
    /// Decoded leniently, like `dropped_reports`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_program_status"
    )]
    pub program_status: Option<ProgramStatusSummary>,
    /// The stamped process behind the tab's agent state; see
    /// [`TabProcess`]. Present while one is stamped. Decoded leniently,
    /// like `program_status`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_process"
    )]
    pub process: Option<TabProcess>,
}

impl Tab {
    /// The three agent axes as the one record `crate::agent` operates
    /// on: the hook layer, without program status. Consumers that need
    /// what the tab shows read [`Self::effective_lifecycle`] instead.
    pub fn agent_state(&self) -> AgentTabState {
        AgentTabState {
            shell: self.shell_state,
            lifecycle: self.agent_lifecycle,
            ownership: self.ownership.clone(),
        }
    }

    /// The lifecycle the tab presents: program status's composed one when
    /// the tab has records, else the hook layer's.
    pub fn effective_lifecycle(&self) -> AgentLifecycle {
        crate::program_status::effective_lifecycle(
            &self.agent_state(),
            self.program_status.as_ref(),
        )
    }
}

/// Project snapshot. Used in `project.create` / `tab.list` /
/// `project.created` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub id: i64,
    pub name: String,
    pub cwd: String,
    pub position: i32,
    pub created_at: i64,
    #[serde(default)]
    pub tabs: Vec<Tab>,
}

// ============================================================================
// Request envelope (untyped — the dispatcher parses the params per op)
// ============================================================================

/// Raw request envelope before per-op typing.
///
/// The server reads each frame as a `RawRequest` first, then matches on
/// `op` and re-parses `params` into the typed per-op struct below. This
/// keeps the envelope decoder generic while still letting each op's
/// param struct carry `#[serde(deny_unknown_fields)]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawRequest {
    /// Client-allocated correlation id. String-wrapped int64.
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub id: i64,
    /// Dotted-lowercase op name (e.g. `"tab.open"`).
    pub op: String,
    /// Per-op parameter object. Defaults to an empty object when the
    /// client omits the field.
    #[serde(default = "empty_object")]
    pub params: serde_json::Value,
}

fn empty_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

// ============================================================================
// Response envelope
// ============================================================================

/// Response envelope — either success (`ok: true` + `result`) or
/// failure (`ok: false` + `error`).
///
/// Permissive on the client side (unknown fields ignored) so the
/// server can extend response payloads forward-compatibly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Response {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub id: i64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ResponseError>,
}

/// Error body — kebab-case stable `code`, human-readable `message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResponseError {
    pub code: String,
    pub message: String,
}

impl Response {
    /// Build a success envelope from a JSON value.
    pub fn ok(id: i64, result: serde_json::Value) -> Response {
        Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Build an error envelope from a stable code + message.
    pub fn err(id: i64, code: impl Into<String>, message: impl Into<String>) -> Response {
        Response {
            id,
            ok: false,
            result: None,
            error: Some(ResponseError {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

// ============================================================================
// Event envelope (server push)
// ============================================================================

/// Server-push event, delivered inside an [`EventBatch`].
///
/// Delivered after `events.subscribe` on a host-session socket, and on
/// a UI socket running its tabs in-process (live only there — see
/// `dispatch_outcome` in `roost-engine/src/ipc.rs`). The
/// serializer that mints these from the workspace's own event enum
/// lives in `roost-engine/src/event_push.rs`; the exhaustive name
/// catalog is the `EVENT_*` constants in [`ops`].
///
/// Permissive by default (no `deny_unknown_fields`) so future
/// server-side additions to the event envelope itself don't break
/// older clients. The inner `data` is a free-form `Value` so
/// per-event additions are already forward-compatible. The
/// server-side strictness lives on the *request* path, not on the
/// event-push path which is server→client only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventEnvelope {
    pub event: String,
    pub data: serde_json::Value,
}

/// One of the two envelopes a subscriber sees that are **not** carried
/// inside an [`EventBatch`]: the terminal control frame a host session
/// writes immediately before it closes a push connection.
///
/// Neither is in the `EVENT_*` catalogue in [`ops`] on purpose — those
/// name workspace facts that ride a batch under a revision, and these
/// name a transport decision. Each carries no revision, is exempt from
/// the client's gap check, never enters a replay, and is always the
/// last frame on the connection.
pub const SESSION_STOPPING_EVENT: &str = "session.stopping";

/// `data` of the [`SESSION_STOPPING_EVENT`] envelope.
///
/// `reason` is `"stop"`: the session is shutting down and the
/// connection is over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionStoppingEvent {
    pub reason: String,
}

/// The other terminal control frame, written by a UI socket that ends
/// an in-process `events.subscribe` stream on purpose — see
/// [`SESSION_STOPPING_EVENT`] for what the two share.
pub const STREAM_ENDED_EVENT: &str = "stream.ended";

/// `data` of the [`STREAM_ENDED_EVENT`] envelope.
///
/// `reason` is `"backend-switch"`: the UI is moving its tabs to another
/// local backend, and the workspace this stream reads is about to stop
/// being the one on screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StreamEndedEvent {
    pub reason: String,
}

// ============================================================================
// Identify
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdentifyParams {
    #[serde(default)]
    pub client_name: String,
    #[serde(default)]
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IdentifyResult {
    pub socket_path: String,
    pub pid: i32,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub active_project_id: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub active_tab_id: i64,
    pub app_label: String,
    pub app_id: String,
    pub ui_version: String,
    pub protocol_version: u32,
    /// Which local backend this UI runs its own tabs on (plan 063 §D1).
    /// Absent from a server older than the field, which is always
    /// in-process — the default this deserializes to.
    #[serde(default)]
    pub local_backend: LocalBackendMode,
    /// The local host session's socket, present only under
    /// `local_backend = session`. A client that wants the events a UI
    /// socket cannot serve subscribes there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_session_socket: Option<String>,
    /// The phase of a local-backend switch in flight (plan 063 §D8a),
    /// absent while the UI is idle.
    ///
    /// Present so a client refused `busy` can see *why*, and so a test
    /// can tell the phases apart — the mode above flips at one documented
    /// point inside the sequence, and nothing else on the wire
    /// distinguishes "before" it from "after".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_backend_switch: Option<String>,
    /// Why the last attempt to write `state.json` failed, absent while
    /// the layout is landing (#481). A UI serves no event stream, so
    /// this field is the whole of its durability surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    /// The ops this socket would dispatch right now (plan 066 §3.1).
    /// `None` — a server older than the field — and a list without the
    /// name both mean "not served".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops: Option<Vec<String>>,
    /// This UI process's identity, minted once at launch. Absent from a
    /// session socket, whose identity is `session.identify.session_id`,
    /// and from a server older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
}

// ============================================================================
// Tab lifecycle
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabOpenParams {
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub project_id: i64,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cols: u32,
    #[serde(default)]
    pub rows: u32,
    #[serde(default)]
    pub title: String,
    /// `Some(false)` opens the tab without selecting it or its project.
    /// Absent and `Some(true)` both select it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activate: Option<bool>,
    /// The tab whose working directory the new tab starts in, when the
    /// server can resolve one; see `ipc.md`'s `tab.open` for precedence.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_string_int64"
    )]
    #[schemars(with = "Option<String>")]
    pub cwd_from_tab: Option<i64>,
    /// A local opener's display, bus and agent values
    /// ([`crate::opener::LOCAL_SET`] names only); `{}` states a local
    /// opener that brings none. See `ipc.md`'s "Tab environment".
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "env_values"
    )]
    pub env: Option<BTreeMap<String, String>>,
    /// The caller declaring itself remote, with its SSH identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<TabOrigin>,
}

/// A `tab.open` caller's own `SSH_CONNECTION` / `SSH_CLIENT`. Closed,
/// unlike [`BridgeOrigin`]: a misspelt key here would otherwise open a
/// remote tab that silently carries nothing.
///
/// Decoded by hand: a derived struct deserializer also takes a positional
/// array, and its type errors quote the value they refused — here an SSH
/// client's address.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabOrigin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_client: Option<String>,
}

const TAB_ORIGIN_SHAPE: &str =
    "`origin` must be an object whose `ssh_connection` and `ssh_client` are strings";

impl<'de> Deserialize<'de> for TabOrigin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let Value::Object(map) = Value::deserialize(deserializer)? else {
            return Err(D::Error::custom(TAB_ORIGIN_SHAPE));
        };
        let mut origin = TabOrigin::default();
        for (key, value) in map {
            let slot = match key.as_str() {
                "ssh_connection" => &mut origin.ssh_connection,
                "ssh_client" => &mut origin.ssh_client,
                _ => {
                    return Err(D::Error::unknown_field(
                        &key,
                        &["ssh_connection", "ssh_client"],
                    ))
                }
            };
            *slot = match value {
                Value::Null => None,
                Value::String(value) => Some(value),
                _ => return Err(D::Error::custom(TAB_ORIGIN_SHAPE)),
            };
        }
        Ok(origin)
    }
}

/// `TabOpenParams.env`'s decoder: an object of strings, or null. Its
/// refusal names the shape, never a value serde would have quoted.
fn env_values<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    use serde::de::Error;
    const SHAPE: &str = "`env` must be an object whose values are strings";
    match Option::<Value>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Value::Object(map)) => map
            .into_iter()
            .map(|(name, value)| match value {
                Value::String(value) => Ok((name, value)),
                _ => Err(D::Error::custom(SHAPE)),
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err(D::Error::custom(SHAPE)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabOpenResult {
    pub tab: Tab,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabCloseParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabListResult {
    pub projects: Vec<Project>,
    /// The commit revision this snapshot was taken at — the fence a
    /// client pairs with an [`EventBatch`] stream: discard every batch
    /// whose `revision` is `<=` this, apply the rest.
    ///
    /// Present wherever the same socket serves that stream — a
    /// host-session socket, and a UI socket running its tabs in-process —
    /// read under one lock with the snapshot. A UI socket under
    /// `local-backend = session` omits the key entirely: it serves no
    /// stream there, so a fence would be a number with nothing to fence
    /// against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabWriteParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    /// Raw bytes encoded as base64. See `bytes_base64`.
    #[serde(with = "bytes_base64")]
    #[schemars(with = "String")]
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabResizeParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub cols: u32,
    pub rows: u32,
}

// ============================================================================
// Tab content dump (terminal grid → text)
// ============================================================================

/// `tab.dump` request. Returns the tab's live terminal *viewport* as
/// text — the determinism backbone for content assertions in automated
/// tests (assert on exact text instead of OCR / pixel-matching) — plus
/// however many rows of history above it `scrollback` asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabDumpParams {
    /// Bare engine id, or the `h<host>.<id>` wire spelling for an
    /// attached host tab's client-side terminal (UI socket only).
    pub tab_id: WireTabRef,
    /// How many history rows above the viewport to return. `0` is no
    /// scrollback; anything past [`MAX_DUMP_SCROLLBACK`] is clamped.
    ///
    /// Omitted when unset so a viewport-only request stays
    /// byte-identical to what clients have always sent — this struct is
    /// `deny_unknown_fields`, so a server predating the key rejects the
    /// whole request rather than ignoring it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub scrollback: u32,
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// The most history rows one [`TabDumpParams`] may ask for. A larger
/// request is **clamped, never refused**, so a client can ask for
/// "everything" without knowing the tab's retention. A maximum exists
/// at all because a dump is a synchronous read of a live terminal: the
/// rows are formatted on the thread that owns it, so an unbounded ask
/// would stall that terminal's rendering and input for the duration.
pub const MAX_DUMP_SCROLLBACK: u32 = 10_000;

/// Cursor position within the dumped viewport, 0-indexed from the top-left.
/// Absent when the cursor is off-viewport or hidden by the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabDumpCursor {
    pub row: u32,
    pub col: u32,
    pub visible: bool,
}

/// `tab.dump` response. `rows_text` has one entry per visible row with
/// trailing blanks trimmed, reconstructing what's on screen (a blank
/// cell renders as a space so columns line up). Permissive on the wire
/// so per-cell color fields can be added forward-compatibly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabDumpResult {
    pub cols: u32,
    pub rows: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<TabDumpCursor>,
    pub rows_text: Vec<String>,
    /// How many history rows sit above the **current viewport** — the
    /// one `rows_text` shows — so the two halves stay adjacent however
    /// far the terminal is scrolled up.
    ///
    /// `default` so a client built against this shape still decodes a
    /// response from a server that predates it.
    #[serde(default)]
    pub scrollback_rows: u32,
    /// The last `min(requested, scrollback_rows)` of those rows, top to
    /// bottom, its final entry the row immediately above `rows_text[0]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scrollback_text: Vec<String>,
    /// DECSET 2004 is set: the program in the tab asked for pasted text
    /// to arrive between `ESC[200~` and `ESC[201~`.
    ///
    /// `default` so a result from a server that predates it reads as off.
    #[serde(default)]
    pub bracketed_paste: bool,
}

// ============================================================================
// Command palette (overlay introspection + drive)
// ============================================================================
//
// The palette is a UI overlay, not workspace state, so these ops route
// through the UI seam (a `UiTask` in iced / the `UiBridge` on Mac)
// rather than the workspace. They make the palette a driveable, testable
// command surface: open it, read its rows, filter, and activate a row —
// where activating dispatches the *same* command an item's keybind would
// (a command row's id IS the KeybindAction id), so a palette test is also
// a command-dispatch test. Every op replies with the resulting
// `PaletteStateResult`, so a driver asserts without a second round-trip.

/// `palette.open` params: which root frame to present. Empty or
/// `"commands"` opens the command palette, `"launcher"` the
/// custom-command launcher, `"custom"` the script-backed provider
/// palette and `"agents"` the agent-jump palette. Any other kind is
/// rejected `invalid-param`; `notifications` and `host_targets` are
/// frame ids a palette can show, not kinds `palette.open` accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaletteOpenParams {
    #[serde(default)]
    pub kind: String,
}

/// `palette.query` params: replace the current frame's filter text
/// (resetting selection to the top match), as if the user typed it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaletteQueryParams {
    pub query: String,
}

/// `palette.activate` params: confirm the visible row whose item id
/// matches — exactly as pressing Enter on it would, running its command
/// or drilling into its sub-frame. `not-found` if no visible row has
/// that id.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaletteActivateParams {
    pub id: String,
}

/// `palette.state` / `palette.dismiss` carry no params. Declared as
/// empty + strict structs so the handler validates the envelope like
/// every other op rather than ACK-ing arbitrary payloads — same
/// rationale as [`AppActivateParams`]. Distinct types keep each op's
/// contract its own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaletteStateParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaletteDismissParams {}

/// One visible palette row. `id` is the activation key (a KeybindAction
/// id for command rows; a theme name / notification id in sub-frames).
/// `agent` is present only on rows the agents frame (`kind: "agents"`)
/// builds — absent on every other row. Because this type is shared with
/// `palette.present` requests, an `agent` supplied there is ignored
/// (those rows render generic) — including a *malformed* one: the field
/// decodes leniently to `None` rather than failing the request, matching
/// the pre-agent behavior where the key was unknown and dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PaletteItemView {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_agent_row"
    )]
    pub agent: Option<PaletteAgentRow>,
}

fn lenient_agent_row<'de, D>(de: D) -> Result<Option<PaletteAgentRow>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(de)?;
    Ok(value.and_then(|v| serde_json::from_value(v).ok()))
}

/// The agents palette frame's per-row payload (§3.9). Wired from the
/// tab's `effective_lifecycle` (`crate::agent::effective_lifecycle`) —
/// the same value the tab pill and sidebar rollup render — so dot color,
/// status text, and rank can never disagree with them. `metrics_text` is
/// absent while a git-metrics probe is still pending and always present
/// once resolved (`"—"` or the formatted string), so pending vs. resolved
/// is observable on the wire. `agent` (plan 046 §3.7) is the display
/// name derived from `ownership.source` — `roost_ui_model::agent_palette
/// ::agent_display_name` — folded into the row's own `title` too, so a
/// caller that only reads the palette's flat item list still sees which
/// agent a row belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PaletteAgentRow {
    pub effective_lifecycle: AgentLifecycle,
    pub agent: String,
    pub project: String,
    pub name: String,
    pub status_text: String,
    pub time_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics_text: Option<String>,
}

/// Snapshot of the palette after an op. `open` is false when no palette
/// is up (the remaining fields are then default/empty). When open,
/// `frame` is the current frame id (`"commands"` | `"launcher"` |
/// `"custom"` | `"agents"` | `"notifications"` | `"host_targets"` |
/// `"themes"` | `"fonts"` | `"present"`, or `"provider:items:<n>"` for a
/// provider drill-in), `query`/`selection` are the live filter +
/// highlight, and `items` are the filtered rows in display order.
/// Permissive on the wire for forward-compatible fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PaletteStateResult {
    pub open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub selection: u32,
    #[serde(default)]
    pub items: Vec<PaletteItemView>,
    /// Whether the highlighted row is fully within the scrolled
    /// viewport — the observable for the keep-selection-visible behavior
    /// (the palette scrolls the highlight into view as it moves). `None`
    /// when a UI can't report it (e.g. no selection, or a UI that
    /// doesn't expose list geometry); only set this `false` when the
    /// selected row is genuinely clipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_in_view: Option<bool>,
}

/// `palette.present` params: open the palette on a caller-supplied list
/// of rows and block until the user picks one or dismisses. This is the
/// programmatic twin of the command palette — a script (or a Roost
/// provider) hands Roost a list and Roost returns the chosen `id`. The
/// item shape is the same [`PaletteItemView`] the read ops emit, so the
/// "present a list / read a list" contract is one schema. `title` and
/// `placeholder` are optional chrome; `items` is required (an empty list
/// is rejected `invalid-param` — nothing to present).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PalettePresentParams {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub placeholder: String,
    pub items: Vec<PaletteItemView>,
}

/// Reply for `palette.present`: the user's choice. `selected_id` carries
/// the activated row's id; `dismissed` is true when the user closed the
/// palette without picking (Esc / focus loss / another palette opening
/// over it). Exactly one is meaningful — `dismissed: true` leaves
/// `selected_id` `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PalettePresentResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_id: Option<String>,
    #[serde(default)]
    pub dismissed: bool,
}

// ============================================================================
// Selection + clipboard (test ops, drive selection + read/seed pasteboard)
// ============================================================================
//
// These exist so `tools/roosttest/` can drive selection state and assert on
// the host clipboard end-to-end — neither was possible with the prior op
// set (no mouse simulation; no way to read the OS clipboard from outside
// the UI process). They also make selection a first-class op-set citizen
// per CLAUDE.md's "one core, two implementations" principle.

/// (col, row) in **viewport** coordinates — what the user would see if they
/// could click the cell. Server-side the UI pins each endpoint with a
/// libghostty tracked grid ref, so the selection follows its content
/// through scrolling, eviction and reflow (mirrors mouseDown /
/// drag_begin).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectionPoint {
    pub col: u16,
    pub row: u16,
}

/// `selection.set` request: drop any existing selection and create a new
/// one anchored at `anchor` with the cursor at `cursor`. Both are viewport
/// (col, row); rows outside `[0, tab_rows)` are rejected `invalid-param`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectionSetParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub anchor: SelectionPoint,
    pub cursor: SelectionPoint,
}

/// `selection.clear` request: drop the selection on this tab (no-op if
/// none active).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectionClearParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// `selection.dump` request: read back the current selection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectionDumpParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// `selection.dump` response. `text` is `None` when no selection exists
/// (or when both endpoints have scrolled off-screen and copy currently
/// returns nothing — same lossy behavior as `⌘C` / Ctrl+Shift+C today).
/// `anchor_visible` / `cursor_visible` report whether each endpoint is
/// currently in the viewport — useful for asserting clip behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectionDumpResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub anchor_visible: bool,
    pub cursor_visible: bool,
}

/// `clipboard.dump` request. `target`: `"system"` reads the system
/// clipboard (`NSPasteboard.general` / CLIPBOARD); `"selection"` reads
/// the per-app selection pasteboard (named `NSPasteboard` on Mac /
/// PRIMARY on Linux). Unknown values are rejected `invalid-param`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClipboardDumpParams {
    pub target: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClipboardDumpResult {
    /// `None` when the target has no text content (PRIMARY off Linux,
    /// or an empty pasteboard).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// `clipboard.write` request. Test-only seeding for the inverse of
/// `clipboard.dump` — lets a test set a known pasteboard value before
/// asserting paste behavior. Not a security regression: any process on
/// the host can already write the OS clipboard.
///
/// **Exactly one of `text` / `image_png`** (plan 047 §3.5). `text` was
/// required until the image form existed; it is optional now so a
/// caller can seed a PNG instead, and a request carrying neither is
/// `missing-param`. `image_png` is the seam the host-paste e2e needs —
/// there is no other way to put a real image on the clipboard from an
/// IPC-only harness.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClipboardWriteParams {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A PNG image, base64-encoded like every other bytes field. See
    /// `bytes_base64_opt`.
    #[serde(
        default,
        with = "bytes_base64_opt",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<String>")]
    pub image_png: Option<Vec<u8>>,
}

/// `clipboard.write_files` request (plan 073 D2): put `paths` on the
/// system clipboard the way a file manager's copy leaves them, so a test
/// can paste copied files. Gated on `ROOST_TEST_MODE=1`, and its own op
/// rather than a field on [`ClipboardWriteParams`] so no existing type
/// changes shape.
///
/// Every path must be **absolute** (relative → `invalid-param`). An
/// empty list writes nothing and leaves the clipboard as it was.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClipboardWriteFilesParams {
    pub paths: Vec<String>,
}

// ============================================================================
// Test-only ops (ROOST_TEST_MODE=1)
// ============================================================================
//
// `tab.feed_pty_bytes` + `tab.capture_pty_input` are gated by the
// `ROOST_TEST_MODE=1` env var set at UI launch. They drive PTY output
// into a live tab and observe what the UI would have written back —
// the missing rung that lets `tools/roosttest/` cover OSC drains,
// reply round-trips, and other byte-level wiring end-to-end. See
// `docs/development/test-automation.md` ("Test-mode IPC ops") for the
// full rationale.
//
// `tab.dump_resolved` is NOT gated: it's a richer read of the same
// render state `tab.dump` already exposes, useful to anyone debugging
// "why is this row gray." The resolver walk it pins is exactly the
// one the production paint path runs, so it doubles as the
// regression net for the bold-color resolver call site (#142).
//
// `app.dialog_dump` + `app.dialog_answer` are the same kind of seam
// one layer up: they read which host modal is on screen and press its
// buttons. They exist because `tools/roosttest/` drives a real UI over
// this socket and nothing else, so without them the consent dialog the
// ssh bootstrap is gated on (plan 039 §3.5) could not be exercised at
// all — and unlike the upgrade prompt, whose button composes ops a test
// can send directly, the bootstrap job is deliberately UI-only and has
// no such back door.
//
// They are a **test seam and not a production surface**. Nothing but
// `ROOST_TEST_MODE=1` can reach them, `roostctl` grows no verb for
// them, and the rule they exist to protect is the opposite of a
// remote-control API: a modal must never be raised at — or answered by
// — a machine.

/// `tab.feed_pty_bytes` request: inject bytes into a tab's PTY-output
/// drain as if the supervisor had emitted them. Indistinguishable
/// from real PTY output to the OSC scanner + libghostty — same
/// `TabOutput` channel, same downstream handlers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabFeedPtyBytesParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    /// Raw bytes encoded as base64. See `bytes_base64`.
    #[serde(with = "bytes_base64")]
    #[schemars(with = "String")]
    pub data: Vec<u8>,
}

/// `tab.capture_pty_input` request: return the bytes the UI has
/// queued onto this tab's PTY-input channel (keystrokes, paste,
/// synthesized OSC replies). `drain=true` consumes the buffer;
/// `drain=false` peeks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabCapturePtyInputParams {
    /// Bare engine id, or the `h<host>.<id>` wire spelling for an
    /// attached host tab (UI socket only) — the capture then reads the
    /// INPUT-frame bytes the UI queued toward that host.
    pub tab_id: WireTabRef,
    #[serde(default)]
    pub drain: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCapturePtyInputResult {
    /// Captured input bytes, base64-encoded on the wire.
    #[serde(with = "bytes_base64")]
    #[schemars(with = "String")]
    pub data: Vec<u8>,
}

/// `tab.feed_ime` request: drive an IME preedit/commit/session-boundary
/// event through the terminal's active keyboard route — the same
/// production path (`ime_preedit` / `ime_commit` / `ime_session_boundary`)
/// a real input-method event takes. Routes by the UI's keyboard route,
/// not directly by `tab_id`: `tab_id` must match the tab currently
/// holding the route, so a stale/wrong id fails loudly instead of
/// silently feeding the wrong tab. Gated like `tab.feed_pty_bytes`
/// (ROOST_TEST_MODE=1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabFeedImeParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    /// `"preedit" | "commit" | "clear"`.
    pub action: String,
    #[serde(default)]
    pub text: String,
    /// Byte offsets into `text` for the preedit cursor/underline span.
    /// Both must be given together — one without the other, or
    /// `cursor_start > cursor_end`, is rejected with `invalid-param`.
    #[serde(default)]
    pub cursor_start: Option<usize>,
    #[serde(default)]
    pub cursor_end: Option<usize>,
}

/// `app.dialog_dump` request: which host modal is on screen, and what
/// it says. Gated on `ROOST_TEST_MODE=1`; see the section header above
/// for why this is a test seam rather than a surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppDialogDumpParams {}

/// What `app.dialog_dump` answers.
///
/// Deliberately the *rendered* strings rather than the state behind
/// them: what a test needs to assert is that the user is being told the
/// right thing, and re-deriving that from a state dump would be the
/// test writing the copy rule a second time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppDialogDumpResult {
    /// `"add" | "confirm_stop" | "confirm_restart" | "bootstrap"`, or
    /// `null` when no host modal is up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
    /// The bootstrap card's variant — `"install" | "update" | "start"`.
    /// `null` for every other dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    /// The agent-hooks card's mode — `"first_run" | "preferences"`
    /// (plan 064 §3.5). `null` for every other dialog. Separate from
    /// `variant` because it is a different question: `variant` says what
    /// a bootstrap would *do*, and this says who raised the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub title: String,
    pub body: String,
    /// Every button on the card, in render order (the dismissing one
    /// first, as the panel draws it).
    pub buttons: Vec<String>,
    /// The saved host's **id** — not its label, which is what the
    /// rendered `title`/`body` interpolate. `None` when the dialog is
    /// not about a saved host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The agent-integration card's rows, in the install engine's
    /// `ALL_AGENTS` order — the order the card draws them: every agent
    /// in preferences, only the installed file agents on first run.
    /// Empty for every other dialog, which has no rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<AppDialogAgentRow>,
}

/// One agent's row on the agent-integration card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppDialogAgentRow {
    /// The canonical agent name — `claude`, `codex`, `grok`, `cursor`,
    /// `opencode` — the same spelling the `agent-hooks` key uses.
    pub agent: String,
    /// Whether the switch is on: what Apply would write, not what is
    /// wired.
    pub on: bool,
    /// Whether this agent is installed on this machine.
    pub found: bool,
    /// How this build connects the agent: `"env"` (a plugin named in
    /// the tab environment), `"7501"` (the agent reports over OSC 7501)
    /// or `"file"` (Roost's entries in the agent's own config). Absent
    /// from an older build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
    /// The row's status line — `"Connected · nothing written"`, `"Built
    /// in"`, `"Off"`, `"not found"`, a Claude policy skip, or for a file
    /// agent `"wired v3"`, `"wired v2, out of date"`, `"found, not
    /// wired"`, `"wired, not allowed"`; followed by what the retire left
    /// behind, if anything.
    /// `null` on the first-run card, which does not render one — sent
    /// as an explicit null rather than omitted, so a reader walking the
    /// rows can tell "no status line" from "this build has no such
    /// field" without consulting the mode.
    #[serde(default)]
    pub status: Option<String>,
    /// The files Roost would write for this agent, as the card names
    /// them: only a file agent (`delivery` `"file"`) has any.
    pub files: Vec<String>,
}

/// `app.dialog_answer` request: press the visible host modal's primary
/// button, or dismiss it. The same routes a click and the Enter/Escape
/// keys take. Gated on `ROOST_TEST_MODE=1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppDialogAnswerParams {
    /// `"confirm"`, `"cancel"`, or `"toggle:<agent>"` — the last being
    /// the agent-hooks card's five switches, which are the answer that
    /// card is asking for and so cannot be pressed by confirm alone.
    pub action: String,
}

/// `app.keybind_dispatch` request: run the paste accelerator through the
/// same dispatch a real key event or native menu click takes. Gated on
/// `ROOST_TEST_MODE=1`. Exists because paste has no other IPC back door:
/// unlike a palette row, it is reachable only from a real key event, so
/// nothing in this harness could otherwise drive it (and, since C9, its
/// frozen-host-frame refusal per issue #376).
///
/// **Not a general keybind dispatcher.** `action` accepts only the
/// literal `"paste"` — every other `KeybindAction::from_name` spelling
/// (`"close_tab"`, `"new_tab"`, `"close_project"`, `"copy"`, …) is
/// rejected, because an arbitrary IPC client is not trustworthy with a
/// route that can close a live terminal, mutate workspace state, or
/// write the system clipboard. Widen this allowlist only alongside a
/// concrete test need, one name at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppKeybindDispatchParams {
    /// Must be `"paste"` — the only action this op will dispatch.
    pub action: String,
}

/// `app.notice_dump` request — nullary envelope (`{}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppNoticeDumpParams {}

/// What `app.notice_dump` answers: what the window is telling the user
/// right now, as the rendered strings — the same rule
/// [`AppDialogDumpResult`] follows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppNoticeDumpResult {
    /// Which showing of `terminal` this is. Bumped whenever the shown
    /// notice changes, including to none and back to the same one;
    /// `app.notice_answer` must name it.
    pub generation: u64,
    /// The notice in the terminal area, or `null`.
    #[serde(default)]
    pub terminal: Option<AppNoticeTerminal>,
    /// The bottom-right line — the transient toast, or the standing
    /// durability failure it uncovers — or `null`.
    #[serde(default)]
    pub bottom_line: Option<AppNoticeBottomLine>,
}

/// One terminal-area notice, as drawn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppNoticeTerminal {
    /// What the notice is about — `"session_ended"` or
    /// `"local_session_cannot_start"`. An open set: a newer UI may send a
    /// kind this build has no name for.
    pub kind: String,
    /// The saved host's id the notice is about — the value `host.*`
    /// ops take, not its label.
    pub subject: String,
    /// `"info" | "warning" | "error"`.
    pub severity: String,
    /// `"over_frame" | "empty_area"`.
    pub placement: String,
    pub message: String,
    /// The second line, or `null` when the notice draws none.
    #[serde(default)]
    pub detail: Option<String>,
    /// Every button, in render order.
    pub actions: Vec<AppNoticeAction>,
}

/// One button on a terminal-area notice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppNoticeAction {
    /// What `app.notice_answer`'s `action` names.
    pub id: String,
    pub label: String,
    pub primary: bool,
}

/// The bottom-right line, as drawn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppNoticeBottomLine {
    pub text: String,
    /// `"info" | "warning" | "error"`.
    pub severity: String,
    /// `"status"` for the toast, `"durability"` for a standing failure
    /// to save.
    pub source: String,
}

/// `app.notice_answer` request: press one action of the terminal notice
/// `app.notice_dump` returned. Gated on `ROOST_TEST_MODE=1`. Answers
/// `not-found` unless that notice — the same `kind`, `subject` and
/// `generation` — is still the one on screen and still offers `action`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppNoticeAnswerParams {
    pub kind: String,
    pub subject: String,
    pub generation: u64,
    pub action: String,
}

/// `app.key_event` request: one key press, delivered to the window as if
/// the keyboard had sent it — accelerators first, then whatever owns the
/// keyboard. Gated on `ROOST_TEST_MODE=1`, and the same "test seam, not
/// a surface" rule as `app.dialog_answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppKeyEventParams {
    /// One character (`"t"`, `"M"`, `"$"`) or a named key (`"Enter"`,
    /// `"Escape"`, `"ArrowUp"`, …).
    pub key: String,
    /// The text the press produces. Omitted, the UI derives it from
    /// `key` and `modifiers` as a platform keyboard would.
    #[serde(default)]
    pub text: Option<String>,
    /// Any of `"shift"`, `"ctrl"`, `"alt"`, `"super"`.
    #[serde(default)]
    pub modifiers: Vec<String>,
}

/// The row a context-menu test op names (plan 073 D9):
/// `{"tab_id": "<ref>"}`, `{"project_id": "<ref>"}` or
/// `{"host": "<saved id>"}`. The refs take `tab.dump`'s and
/// `project.*`'s spellings — bare for this window's local tabs, or
/// `h<host>.<id>` for a host's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppContextMenuTarget {
    TabId(WireTabRef),
    ProjectId(WireProjectRef),
    /// A host band, by the saved host's id (`host.list`'s `id`).
    Host(String),
}

/// `app.context_menu_dump` request. Gated on `ROOST_TEST_MODE=1`, and
/// the same "test seam, not a surface" rule as `app.dialog_answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppContextMenuDumpParams {
    pub target: AppContextMenuTarget,
}

/// What `app.context_menu_dump` answers: the menu that row would show
/// now, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppContextMenuDumpResult {
    pub entries: Vec<AppContextMenuEntry>,
}

/// One menu row: an item, `{"separator": true}`, or a header's text.
///
/// Untagged, so the variant is the field set; `Header` is last so a
/// payload with no header in it decodes exactly as it always did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AppContextMenuEntry {
    Item {
        /// What `app.context_menu_activate`'s `action` names.
        action: String,
        label: String,
        enabled: bool,
    },
    Separator {
        separator: bool,
    },
    /// Text only: never chosen, and not an item to activate.
    Header {
        header: String,
    },
}

/// `app.context_menu_activate` request: run one item of the menu
/// `target` would show now, through the dispatcher a click reaches.
/// Gated like `app.context_menu_dump`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppContextMenuActivateParams {
    pub target: AppContextMenuTarget,
    /// The item's `action`, as `app.context_menu_dump` lists it.
    pub action: String,
}

/// `app.context_menu_open` request: show the menu for `target` on
/// screen. Gated like `app.context_menu_dump`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppContextMenuOpenParams {
    pub target: AppContextMenuTarget,
}

/// `tab.dump_resolved` request: walk a tab's render state through
/// the same resolver the production paint path uses (including the
/// theme's bold-color override).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabDumpResolvedParams {
    /// Bare engine id, or the `h<host>.<id>` wire spelling for an
    /// attached host tab's client-side terminal (UI socket only).
    pub tab_id: WireTabRef,
}

/// `tab.expand_selection_at` request: drive the same double-/triple-
/// click word/line expansion the UI runs from a real mouse press,
/// then commit the resulting span as the tab's selection. Gated like
/// `tab.feed_pty_bytes` (ROOST_TEST_MODE=1) — promotes to a real op
/// later if hooks need it. Mirrors the `handle_click_count` /
/// `handleClickCount` shape on each port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabExpandSelectionAtParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub col: u16,
    pub row: u16,
    /// 2 → double-click (word), 3+ → triple-click (line). Values
    /// below 2 are rejected with `invalid-param`.
    pub click_count: u8,
}

/// `tab.dispatch_mouse_event` request: drive a synthetic mouse event
/// into the UI's mouse handler at cell-grid coordinates. Same path
/// the real NSEvent / GestureClick takes — gating on the negotiated
/// mouse-tracking mode, encoder choice, and SGR / X10 / pixel
/// formats happens inside the handler so this op tests exactly what
/// production does.
///
/// `kind` is one of `"press"`, `"release"`, `"motion"`. `button` is
/// `"left" | "right" | "middle" | "wheel_up" | "wheel_down" | "none"`
/// (use `"none"` for motion-without-button events under mode 1003).
/// `cell_x` / `cell_y` are 0-indexed grid coordinates. `mods` carries
/// the same bit layout as the key encoder's `Mods`. Gated by
/// `ROOST_TEST_MODE=1`.
///
/// **The Rust UI runs the whole press handler, not just the encoder**
/// (plan 063 §D11): `mods` therefore also decides whether the *link*
/// modifier is held, so a left press on a hyperlink opens it through the
/// UI's own launcher exactly as a real click does, and a press with no
/// mouse reporting negotiated begins a local selection. The link case is
/// a Linux-only E2E: `xdg-open` is resolved through `PATH`, and macOS
/// spawns `/usr/bin/open` by absolute path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabDispatchMouseEventParams {
    /// Bare engine id, or the `h<host>.<id>` wire spelling for an
    /// attached host tab (UI socket only).
    pub tab_id: WireTabRef,
    /// `"press" | "release" | "motion"`.
    pub kind: String,
    /// `"left" | "right" | "middle" | "wheel_up" | "wheel_down" | "none"`.
    pub button: String,
    pub cell_x: u32,
    pub cell_y: u32,
    /// Bit layout matches the key encoder's `Mods`: shift(0), ctrl(1),
    /// alt(2), cmd/super(3). `0` for no modifiers.
    #[serde(default)]
    pub mods: u32,
    /// Rows the pointer is past the grid: negative above row 0, positive
    /// below the last row, `0` over it. A held selection drag past either
    /// edge auto-scrolls (iced only). Omitted when `0`, for the reason
    /// [`TabDumpParams::scrollback`] gives.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub overshoot: i16,
}

/// `app.set_window_focus` request: drive the focus-tracking emit
/// path without actually moving OS focus. When mode 1004 is on, the
/// UI writes `\x1b[I` / `\x1b[O` onto the tab's input channel; tests
/// pick those up via `tab.capture_pty_input`. Gated by
/// `ROOST_TEST_MODE=1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppSetWindowFocusParams {
    pub focus: bool,
}

/// `app.cursor_shape` request: return the W3C cursor name the UI is
/// currently applying for the active tab. A transient UI-owned link hover may
/// override the last-seen OSC 22 payload; otherwise returns that payload, or
/// `"default"` if no shape has been requested yet
/// (and `"default"` for the empty-string reset form, so callers can
/// always assert against a non-empty name). Not gated — read-only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppCursorShapeParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppCursorShapeResult {
    /// W3C cursor name (`default`, `pointer`, `text`, …).
    pub shape: String,
}

/// `app.active_terminal_focused` request: report whether the active
/// tab's terminal owns the UI's *logical* keyboard route. This is
/// intentionally separate from native toplevel/compositor focus, so
/// callers can distinguish terminal input ownership from application
/// activation. Not gated — read-only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppActiveTerminalFocusedParams {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppActiveTerminalFocusedResult {
    /// True when keyboard input is logically routed to the active
    /// terminal. False when an overlay owns input or no terminal exists.
    pub focused: bool,
}

/// `app.selected_tab_id` params. Read-only, not gated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppSelectedTabIdParams {}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppSelectedTabIdResult {
    /// The tab id currently selected in the active project's AdwTabView
    /// (the on-screen tab — UI truth, independent of the core's active
    /// tab). `0` when there is no selection. Lets tests assert the UI
    /// selection and the workspace core agree.
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// `app.dock_badge` request: read the macOS Dock tile's live badge
/// label. Gated like `tab.feed_pty_bytes` (ROOST_TEST_MODE=1), and
/// implemented only by the macOS iced UI — every other UI answers
/// `not-implemented`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppDockBadgeParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppDockBadgeResult {
    /// The badge text AppKit currently holds — the notification-inbox
    /// count as a decimal string, or `null` when the badge is cleared
    /// (the UI writes `nil` at zero). Read back
    /// off the Dock tile, never recomputed from the inbox.
    pub label: Option<String>,
}

/// `app.menu_dump` request: read back the live native menu bar the
/// macOS iced UI installed. Gated like `app.dock_badge`, and
/// implemented only by the macOS iced UI — every other UI answers
/// `not-implemented`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppMenuDumpParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppMenuDumpResult {
    /// One entry per top-level menu bar item (App/File/View/Edit/
    /// Window), in `NSMenu` order.
    pub menus: Vec<MenuDump>,
}

/// One top-level menu and its items, read straight off the live
/// `NSMenu` — nothing here is re-derived from the keybind table, so a
/// table/menu drift bug shows up as a dump mismatch instead of being
/// papered over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MenuDump {
    /// The submenu's own title. For the App menu this is the profile
    /// display name — AppKit substitutes it for display, but the title
    /// string itself (what this reads) is set to the display name at
    /// install time, so no separate normalization step is needed here.
    pub title: String,
    pub items: Vec<MenuItemDump>,
}

/// One menu item, read straight off the live `NSMenuItem`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MenuItemDump {
    pub title: String,
    /// The raw `keyEquivalent` string AppKit holds (empty when the item
    /// has none, or when its equivalent is currently blanked by the
    /// gating seam).
    pub key_equivalent: String,
    /// Fixed vocabulary, always in this order:
    /// `["shift","ctrl","alt","super"]`.
    pub modifiers: Vec<String>,
    pub enabled: bool,
    /// `"on"` or `"off"` — `NSControlStateValueMixed` never appears;
    /// nothing in this menu bar ever sets it, and a dump that saw it
    /// would be an internal error.
    pub state: String,
    pub separator: bool,
    /// The wire name of the bound `KeybindAction`
    /// (`KeybindAction::to_wire_name()`), a `"select_project:<id>"` /
    /// `"select_tab:<id>"` Window-row marker, the `"quit"` /
    /// `"check_for_updates"` markers, an `"appkit:<selector>"`
    /// standard-selector item, or `null` for an inert item (Cut, Select
    /// All, separators).
    pub action: Option<String>,
}

/// `app.menu_activate` request: resolve `path` (a title path, e.g.
/// `["File", "New Tab"]`) through the live native menu bar and fire it
/// via `performActionForItemAtIndex:` — the same dispatch a real click
/// takes. Titles carry real ellipses (U+2026), not `...`. Errors on an
/// unknown path, an ambiguous one (two items sharing a title at the
/// same level — dynamic Window rows can collide; seed unique names),
/// or a disabled item (`performActionForItemAtIndex:` runs no
/// validation itself, so this op checks `isEnabled` first). Gated and
/// platform-restricted like `app.menu_dump`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppMenuActivateParams {
    pub path: Vec<String>,
}

/// `app.update_status` request: read back the Sparkle updater's state
/// from the macOS iced UI's seam. Gated and platform-restricted like
/// `app.menu_dump`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppUpdateStatusParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppUpdateStatusResult {
    /// Whether `Sparkle.framework` was found beside the executable and
    /// `dlopen`ed. False for every bare-binary build — the framework
    /// only ever ships inside `Roost-Iced.app` (plan 028 § 3.8).
    pub framework_loaded: bool,
    /// `"started"` or `"unavailable"`. Started means `-startUpdater:`
    /// succeeded, which is also what the "Check for Updates…" menu
    /// item's enabled state is derived from.
    pub updater: String,
    /// Why the updater is unavailable (no framework, a refused start),
    /// or `null` once it started.
    pub reason: Option<String>,
    /// Increments once per completed check, so a poll cannot pass on a
    /// stale `last_check` from an earlier one — condition-wait on this
    /// advancing rather than on `last_check` becoming non-null.
    pub check_id: i64,
    pub last_check: Option<UpdateCheckDump>,
}

/// The outcome of one completed update check, recorded by the seam's
/// `SPUUpdaterDelegate` callbacks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateCheckDump {
    /// `"found"` (a newer version is in the appcast), `"none"` (the
    /// feed parsed and offered nothing newer) or `"error"` (no feed, an
    /// unreachable one, a malformed appcast).
    pub outcome: String,
    /// The found update's version, from `SUAppcastItem`'s
    /// `displayVersionString`. Only set for `"found"`.
    pub version: Option<String>,
    /// The reporting error's `localizedDescription`, when there was one.
    pub detail: Option<String>,
}

/// `app.update_check` request: start a non-interactive
/// `-[SPUUpdater checkForUpdateInformation]` — no UI, no download. The
/// result lands in `app.update_status` via the delegate callbacks, so
/// callers condition-wait on `check_id` advancing. Errors when the
/// updater is unavailable. Gated and platform-restricted like
/// `app.menu_dump`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppUpdateCheckParams {}

/// `app.notification_status` request: read back the calling UI's
/// `UNUserNotificationCenter` backend state, from
/// `crates/roost-iced/src/macos/notifications.rs`. Gated on
/// `ROOST_TEST_MODE=1` like `app.menu_dump`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppNotificationStatusParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppNotificationStatusResult {
    /// `"available"` once the UN delegate installed (a bundled launch
    /// that has reached `window_opened`), `"unavailable"` otherwise —
    /// every bare-binary build, and a bundled app before its first
    /// window opens.
    pub backend: String,
    /// Why the backend is unavailable — no app bundle, or the window
    /// has not opened yet — or `null` once it is available.
    pub reason: Option<String>,
    /// The user's answer to the authorization prompt. Always `false`
    /// while unavailable. CI's TCC authorization state is unknowable,
    /// so nothing in the automated suite asserts this `true`.
    pub authorized: bool,
}

/// `app.secure_input` request: read Secure Keyboard Entry's state (plan
/// 074 §D3). Gated on `ROOST_TEST_MODE=1`; the iced UI answers on every
/// OS, with every field `false` off macOS, where the feature does not
/// exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppSecureInputParams {}

/// Secure Keyboard Entry as the UI's owner holds it: the inputs it last
/// applied, what they asked for, and what it got.
///
/// `desired == (app_active && (manual || (auto && password_input)))`;
/// `owned` is whether Roost holds an `EnableSecureEventInput` that
/// succeeded; `indicator` is whether the tab band draws the lock, which
/// is `owned` under `macos-secure-input-indication = true`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppSecureInputResult {
    pub desired: bool,
    pub owned: bool,
    pub indicator: bool,
    /// `macos-secure-keyboard-entry`, the remembered toggle.
    pub manual: bool,
    /// `macos-auto-secure-input`.
    pub auto: bool,
    /// `NSApp.isActive` when the owner last applied.
    pub app_active: bool,
    /// The active tab's `password_input` when the owner last applied.
    pub password_input: bool,
}

/// `app.cli_link` request: read, make or remove the `roostctl` link for
/// terminals outside Roost (#261). Not gated: the palette row and the
/// macOS menu item are its callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppCliLinkParams {
    /// `"status"`, `"install"` (which also repairs a link whose app is
    /// gone), `"repair"` (which also re-points a link to another Roost
    /// that is still installed) or `"uninstall"`.
    pub action: String,
}

/// What `app.cli_link` (and `roostctl cli … --json`) found or did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppCliLinkResult {
    /// The link directories after the action: `"installed"` (a link to
    /// this Roost's `roostctl`), `"broken"` (a link into an app bundle
    /// that no longer reaches it) or `"absent"`.
    pub state: String,
    /// The palette row's and menu item's label for `state`.
    pub label: String,
    /// The link `state` is about, or `null` when absent.
    #[serde(default)]
    pub link: Option<String>,
    /// Where a broken link points.
    #[serde(default)]
    pub target: Option<String>,
    /// This Roost's `roostctl`, or `null` when it has none.
    #[serde(default)]
    pub source: Option<String>,
    /// Whether `source` is inside an app bundle — the only `roostctl`
    /// a link is offered for.
    pub bundled: bool,
    /// `"status"`, `"created"`, `"repaired"`, `"already_installed"`,
    /// `"removed"`, `"nothing_to_remove"` or `"refused"`.
    pub outcome: String,
    /// One sentence saying what happened, as the UI shows it.
    pub message: String,
    /// The command that does it by hand: what Roost refused, or what it
    /// left — a link it could not change or remove.
    #[serde(default)]
    pub command: Option<String>,
    /// The line that puts the link's directory on `PATH`, when the
    /// caller's `PATH` lacks it.
    #[serde(default)]
    pub path_line: Option<String>,
}

/// `app.notification_activate` request: a click on the desktop banner for
/// `tab_id`, put where a real click lands, carrying `token` as the
/// notification server's spec 1.2 `ActivationToken` would. Gated on
/// `ROOST_TEST_MODE=1`; a test seam, not a surface.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppNotificationActivateParams {
    pub tab_id: WireTabRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// `app.last_activation` request — nullary envelope (`{}`). Gated like
/// `app.notification_activate`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppLastActivationParams {}

/// What the window raise a banner click asked for came to (#351).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ActivationOutcome {
    /// `xdg_activation_v1.activate(token, surface)` was sent.
    Activated,
    /// A Wayland window, and a compositor that offers no
    /// `xdg_activation_v1`.
    NoGlobal,
    /// Not a Wayland window: X11, or macOS.
    NotWayland,
    /// The click carried no activation token to spend.
    NoToken,
    /// The compositor could not be asked: the registry did not answer in
    /// time, or the connection failed.
    Failed,
}

/// What `app.last_activation` answers: the last banner click whose raise
/// has settled. Every field is `null` until one has.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppLastActivationResult {
    pub outcome: Option<ActivationOutcome>,
    /// The token the click carried.
    pub token: Option<String>,
    /// Whether the compositor's registry lists `xdg_activation_v1`, or
    /// `null` when it was not asked or did not answer.
    pub activation_global: Option<bool>,
}

/// `tab.expand_selection_at` response: the committed selection's
/// bounds, mirroring `WordSpan`. `text` is the extracted selection
/// content (same path `selection.dump` uses), or `None` when the
/// span turned out to be a single-cell selection that the renderer
/// reports as empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabExpandSelectionAtResult {
    pub col0: u16,
    pub col1: u16,
    pub text: Option<String>,
}

/// `tab.dump_resolved` response: post-resolver per-cell view of the
/// terminal grid. Fg/bg are `#RRGGBB` to keep the JSON human-readable
/// for test assertions. `has_explicit_bg` tracks whether the bg came
/// from an SGR cell vs the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabDumpResolvedResult {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<ResolvedCell>,
    /// The Kitty image placements the terminal would draw, in draw
    /// order. Absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ResolvedImage>,
}

/// One Kitty image placement on the visible grid, as libghostty's
/// render state resolves it. Pixel values are the terminal's cell pixels;
/// `col`/`row` are viewport-relative and negative when the placement
/// starts above or left of the view. The image's generation is not on
/// the wire: it is process-local, so a session and its mirror differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedImage {
    pub image_id: u32,
    /// The program's placement id, or 0 when it gave none.
    pub placement_id: u32,
    pub layer: ResolvedImageLayer,
    pub z: i32,
    pub col: i32,
    pub row: i32,
    pub grid_cols: u32,
    pub grid_rows: u32,
    pub offset_x: u32,
    pub offset_y: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// The part of the image shown, in image pixels.
    pub source: ResolvedImageSource,
    /// 0 × 0 while the image's pixels have not arrived.
    pub image_width: u32,
    pub image_height: u32,
}

/// Where a [`ResolvedImage`] draws relative to the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum ResolvedImageLayer {
    BelowBackground,
    BelowText,
    AboveText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedImageSource {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedCell {
    pub row: u32,
    pub col: u16,
    pub text: String,
    /// `#RRGGBB`.
    pub fg: String,
    /// `#RRGGBB`.
    pub bg: String,
    pub has_explicit_bg: bool,
    pub bold: bool,
    pub italic: bool,
    pub inverse: bool,
}

/// `tab.memory_usage` request: what one tab's terminal holds (plan 082
/// D6.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabMemoryUsageParams {
    /// Bare engine id, or the `h<host>.<id>` wire spelling for a host tab
    /// (UI socket only).
    pub tab_id: WireTabRef,
}

/// `tab.memory_usage` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabMemoryUsageResult {
    /// The ref exactly as the caller sent it — a bare id stays bare even
    /// where a UI socket under `local-backend = session` answered it from
    /// the slot.
    pub tab_id: WireTabRef,
    /// The tab's authoritative terminal: the session's for a host tab,
    /// the UI's own for an in-process one.
    pub terminal: MemoryUsage,
    /// A UI's client-side copy of a host tab's terminal, when the window
    /// holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<MemoryUsage>,
}

/// One libghostty terminal's memory, per screen, plus the two totals a
/// budget is written against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MemoryUsage {
    pub compression_supported: bool,
    pub primary: ScreenMemory,
    /// All zero until a program first switches to the alternate screen.
    pub alternate: ScreenMemory,
    /// `primary.resident_bytes + alternate.resident_bytes`.
    pub resident_bytes: u64,
    /// `primary.virtual_bytes + alternate.virtual_bytes`.
    pub virtual_bytes: u64,
}

impl MemoryUsage {
    /// The totals are derived here, once, so no producer can send a pair
    /// that disagrees with its screens.
    pub fn new(
        compression_supported: bool,
        primary: ScreenMemory,
        alternate: ScreenMemory,
    ) -> Self {
        Self {
            compression_supported,
            primary,
            alternate,
            resident_bytes: primary
                .resident_bytes
                .saturating_add(alternate.resident_bytes),
            virtual_bytes: primary
                .virtual_bytes
                .saturating_add(alternate.virtual_bytes),
        }
    }
}

/// One screen's figures. Image bytes are not part of `resident_bytes`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenMemory {
    pub pages: u64,
    pub virtual_bytes: u64,
    pub resident_bytes: u64,
    pub compressed_pages: u64,
    pub compressed_bytes: u64,
    pub image_bytes: u64,
}

// ============================================================================
// Project lifecycle
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectCreateParams {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectCreateResult {
    pub project: Project,
}

/// `project.ensure`: find the project with this exact name, or create it.
/// `cwd` is read only on the create path, so a caller that knows the
/// project exists may omit it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectEnsureParams {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectEnsureResult {
    pub project: Project,
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectRenameParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectDeleteParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
}

// ============================================================================
// Reorder
// ============================================================================

/// Both reorder ops take the **whole** new order, and on a UI socket
/// both accept the host-qualified spelling: `{"project_id": "h3.4",
/// "tab_ids": ["h3.7", "h3.9"]}` reorders that host's tabs through its
/// session instead of the local workspace (plan 044 §3.1 d6). Every ref
/// in one request must name the same instance — see `docs/reference/
/// ipc.md` for the routing matrix. Bare ids decode to `Local` and
/// serialize bare, so local traffic is byte-identical to what it was
/// before the qualified form existed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabReorderParams {
    pub project_id: WireProjectRef,
    pub tab_ids: Vec<WireTabRef>,
}

/// See [`TabReorderParams`] for the host-qualified form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectReorderParams {
    pub project_ids: Vec<WireProjectRef>,
}

// ============================================================================
// Control
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabFocusParams {
    /// Bare engine id for a local tab, or the `h<host>.<id>` spelling to
    /// select (and attach) a connected host's tab — the op form of the
    /// sidebar click, which is what makes the attach path drivable from
    /// a test or `roostctl` (plan 037 §3.4's wire spelling, §7's
    /// ops-parity rule).
    pub tab_id: WireTabRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabFocusResult {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub previous_project_id: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub previous_tab_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSetTitleParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSetStateParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub state: TabState,
}

/// [`ops::TAB_CLEAR_NOTIFICATION`] params: take a tab's pending
/// notification down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabClearNotificationParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    /// The [`NotificationFiredEvent::generation`] this clear
    /// acknowledges, or `None` for "take it down whatever it is".
    ///
    /// Two different callers, two different meanings. A person clicking
    /// the tab, or `roostctl tab clear-notification`, is answering the
    /// tab and omits this: whatever is up comes down. A client clearing
    /// *automatically* because it is already reading the tab (#474) is
    /// answering one raise, and names it — otherwise the race is real:
    /// A fires, the viewing client acknowledges A, B fires, and A's
    /// acknowledgement lands afterwards and erases a notification
    /// nobody has seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// [`ops::TAB_CLEAR_NOTIFICATION`] reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabClearNotificationResult {
    /// Whether this call is what took a pending notification down.
    ///
    /// `false` for a clear on a tab with nothing pending and for one
    /// whose `generation` names a raise that has been superseded — both
    /// are ordinary answers, not errors. Two clients looking at the
    /// same tab both acknowledge the same raise; the second is told it
    /// arrived second.
    pub cleared: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSetHookActiveParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub active: bool,
}

/// `tab.agent_report` reply. The params live in
/// [`crate::agent::TabAgentReportParams`] alongside the state machine
/// that consumes them.
///
/// `accepted` is false when the report lost the ownership check (plan
/// §3.3) — the tab is then returned unchanged. Callers get the post-
/// report `Tab` back so an adapter never needs a follow-up `tab.list`
/// to see what its report did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabAgentReportResult {
    pub accepted: bool,
    pub tab: Tab,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationCreateParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub title: String,
    #[serde(default)]
    pub body: String,
}

// ============================================================================
// Events subscribe
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventsSubscribeParams {
    /// Restrict to a single tab. `"0"` (or absent) means all events.
    ///
    /// Not implemented: a non-zero value is rejected rather than
    /// silently ignored — a filter the server does not apply is a
    /// contract lie, and a client that believes it is filtered would
    /// mis-attribute every other tab's events. HS-2 scope.
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub tab_id_filter: i64,
    /// Resume instead of starting fresh: *the client already has
    /// everything at or below this revision* — the same sentence
    /// [`EventsSubscribeResult::revision`] already means, which is why
    /// the ack echoes this value back and the first batch is still
    /// `revision + 1`.
    ///
    /// Served out of a bounded replay ring behind the fence, so the
    /// answer depends on what the session still retains: `0` means "I
    /// have nothing, replay from 1" and is valid exactly while the whole
    /// history is retained; a value equal to the current revision is a
    /// valid resume with an empty replay; anything older than the ring
    /// is refused `replay-expired`, and anything this session never
    /// produced `revision-ahead`. Absent → a fresh subscribe at the
    /// current revision.
    ///
    /// Plain `u64` like [`EventBatch::revision`] — revisions are
    /// in-process counters, not ids, so the string-int64 convention does
    /// not apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_revision: Option<u64>,
    /// The incarnation the client fenced against —
    /// [`SessionIdentify::session_id`].
    ///
    /// A resume must name it (`from_revision` without it is
    /// `invalid-param`) and a value that is not this session's is
    /// refused `session-mismatch`: revisions restart at 0 in every
    /// process, so a fence carried across a session restart would
    /// otherwise replay a *different* history that still passes the
    /// client's gap check. Accepted without `from_revision` too — a
    /// client may always state who it thinks it is talking to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// `events.subscribe` ack — the last request/response frame on the
/// connection, which becomes a one-way [`EventBatch`] stream after it.
///
/// `revision` is the commit the subscription starts from: the client
/// already has everything up to and including it (whatever it last
/// pulled at this revision or later), and the first batch it receives is
/// `revision + 1`. Plain `u64`, matching [`EventBatch::revision`] —
/// revisions are in-process counters, not ids, so the string-int64
/// convention does not apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EventsSubscribeResult {
    pub revision: u64,
    /// The incarnation answering — [`SessionIdentify::session_id`].
    ///
    /// Required: a subscribe's two legs can be two dials, and a client
    /// that identified one incarnation and subscribed to another would
    /// fence a fresh history against a stale revision. Naming it on the
    /// ack is what lets the client refuse that pair.
    pub session_id: String,
}

/// `app.activate` carries no params. Declared (empty + strict) so the
/// handler validates the envelope like every other op rather than
/// ACK-ing arbitrary payloads (#80).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppActivateParams {}

/// `app.screenshot` request. `scale` is the pixel multiplier — `1`
/// renders at logical window size (the default; already the resolution
/// a vision model consumes after its own downsample), `2` super-samples
/// for a human zooming in. The UI rejects anything outside `1..=2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotParams {
    #[serde(default = "default_screenshot_scale")]
    pub scale: u32,
}

fn default_screenshot_scale() -> u32 {
    1
}

impl Default for ScreenshotParams {
    fn default() -> Self {
        Self {
            scale: default_screenshot_scale(),
        }
    }
}

/// `app.screenshot` response. `png` is the raw PNG bytes (base64 on the
/// wire); `width`/`height` are the pixel dimensions actually rendered
/// (== logical size × `scale`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenshotResult {
    #[serde(with = "bytes_base64")]
    #[schemars(with = "String")]
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub scale: u32,
}

/// `app.window_metrics` request — nullary envelope (`{}`). The struct
/// is empty but `deny_unknown_fields` rejects strays so a typo in the
/// client surfaces immediately, matching every other op's contract.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowMetricsParams {}

/// `app.window_metrics` response — logical (point) measurements of the
/// running UI's window + sidebar. Used by the sidebar layout regression
/// tests to assert the sidebar holds its width across window resizes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WindowMetricsResult {
    pub window_width: f64,
    pub window_height: f64,
    pub sidebar_width: f64,
    pub sidebar_collapsed: bool,
    /// Application-owned top edge of the terminal viewport, when the UI can
    /// report it exactly. Optional so older and native-toolkit adapters keep
    /// their existing response shape until they expose equivalent geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_top: Option<f64>,
    /// Renderer-resolved terminal family, when the adapter can report it.
    /// This is diagnostic state rather than a config echo: fallback chains
    /// report the installed family actually used by the live terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_font_family: Option<String>,
    /// Left edge of the terminal viewport in the window content (logical
    /// points), so a driver that clicks a cell computes its origin rather
    /// than inferring it from the sidebar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_left: Option<f64>,
    /// Inset of the cell grid inside the terminal viewport, on every side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_padding: Option<f64>,
    /// The live grid's cell size (logical points): the active tab's applied
    /// metrics, else the UI's current ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_height: Option<f64>,
    /// The window's device pixels per logical point. A terminal's cells
    /// are `round(cell_width × scale_factor)` by `round(cell_height ×
    /// scale_factor)` device px, the size its PTY winsize and size
    /// reports state and the size this window advertises to a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_factor: Option<f32>,
    /// The window focus the UI acts on: the last native focus event, or a
    /// later `app.set_window_focus`. A selection auto-scroll runs only
    /// while it is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_focused: Option<bool>,
    /// How many times the OS has taken focus from the window since launch.
    /// `app.set_window_focus` never counts, so a test that forces focus can
    /// tell a native focus loss from its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_focus_losses: Option<u64>,
    /// How many of the active host tab's mirror rows sit above the view:
    /// the row offset its grid is drawn at when it is taller than the
    /// window fits (another client sizes it). `0` when it fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grid_offset_rows: Option<u32>,
    /// The active host tab's mirror grid, which is the tab's PTY grid —
    /// not the window's. Absent for an in-process tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_grid: Option<WindowMetricsGrid>,
    /// Who sizes the active host tab, as its attach last heard it.
    /// Absent when nobody does, or for an in-process tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_owner: Option<WindowSizeOwner>,
}

/// A grid, in cells: `app.window_metrics.mirror_grid`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WindowMetricsGrid {
    pub cols: u16,
    pub rows: u16,
}

/// `app.window_metrics.size_owner`: the [`SizeOwner`] plus whether it is
/// this window's own client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WindowSizeOwner {
    pub client_id: String,
    pub label: String,
    pub is_me: bool,
}

/// `app.sidebar_dump` request — nullary envelope (`{}`), matching
/// `WindowMetricsParams`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SidebarDumpParams {}

/// One agent row as actually rendered under a project in the sidebar
/// (plan 007 §3.8), plus whether it is the active tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpAgentRow {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub name: String,
    pub lifecycle: AgentLifecycle,
    pub status_text: String,
    pub time_text: String,
    pub is_active: bool,
}

/// One project's rendered agent rows, in sidebar order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpProject {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    pub agents: Vec<SidebarDumpAgentRow>,
}

/// One tab of a host project, as the sidebar lists it.
///
/// `key` is the `h<incarnation>.<id>` spelling every host-qualified
/// UI-socket op takes, so a caller that read this dump can focus or
/// reorder the row without probing for the incarnation first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpHostTab {
    pub key: String,
    pub title: String,
}

/// One project of a host section, with its tabs in the mirror's order.
/// `key` is the host-qualified spelling, as on [`SidebarDumpHostTab`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpHostProject {
    pub key: String,
    pub name: String,
    pub tabs: Vec<SidebarDumpHostTab>,
}

/// One host section of the sidebar (plan 044 §3.1 d7).
///
/// `id` is the saved host's stable id — what a `host.*` verb is
/// addressed to — and `state` is the section's own wire spelling, the
/// same string `host.status` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpHost {
    pub id: String,
    pub label: String,
    pub state: String,
    pub projects: Vec<SidebarDumpHostProject>,
}

/// One band of the sidebar's section strip, in sidebar order — the
/// **presence-derived** rendering of plan 063 §D2, which is what makes
/// "which local backend is on screen, and is it up?" answerable from
/// the wire.
///
/// `role` tells the three kinds of band apart: `local` is the in-process
/// workspace's, `session` is the local band under `local-backend =
/// session` (the slot's own band wearing the local label, or a
/// placeholder while no slot is saved yet), `host` is an ordinary saved
/// host below it. `saved_id` is the **only** pairing between a band and
/// a saved host: under `session` the leading band is itself a host, so
/// position says nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpSection {
    /// `"local"` | `"session"` | `"host"`.
    pub role: String,
    /// The band's header text, as drawn — `LOCAL`, `PROJECTS`, or the
    /// saved label uppercased.
    pub label: String,
    /// The same wire spelling `host.status` reports.
    pub state: String,
    /// `"connected"` | `"pending"` | `"offline"`.
    pub dot: String,
    /// The saved host this band renders. Absent for the in-process band
    /// and for the session placeholder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_id: Option<String>,
    /// Whether the band's state offers the inline ↻ Reconnect row. The
    /// row is addressed to `saved_id`, so a band without one has the
    /// offer and nothing to point it at — the transient §D2 row 4.
    pub reconnect_row: bool,
    /// `"update"` | `"restart"` | `"manual"` — the reduced-fidelity
    /// pill's action, absent when the band draws no pill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fidelity: Option<String>,
    /// `"needs update"` | `"update Roost"` — the band's must-act pill
    /// (plan 076 D6), absent when it draws none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_pill: Option<String>,
}

/// `app.sidebar_dump` response — the sidebar's **last-rendered** agent
/// rows, read from the same per-project cache the sidebar paints from
/// (`RenderedAgentRow` on both UIs), not re-derived from the workspace
/// snapshot. That makes a missed refresh a wire-visible test failure
/// instead of an invisible one. `agents_visible` is the config/feature
/// toggle only; `projects[].agents` stays populated when the toggle is
/// off or mid-drag — those are transient UI state, not part of this
/// contract. All projects appear, in sidebar order, including ones
/// with zero agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpResult {
    pub agents_visible: bool,
    pub projects: Vec<SidebarDumpProject>,
    /// The host sections below LOCAL, in sidebar order — the
    /// **authoritative** order the mirror holds, never the drag preview
    /// the sidebar may be drawing for a moment. A dimmed section is
    /// listed with the rows it retained; a host that has never
    /// connected has no projects.
    ///
    /// `default` + `skip_serializing_if` because a reply from before
    /// host sessions carries no `hosts`: it has to keep decoding into
    /// this type, and a UI with no host sections stays byte-identical to
    /// that shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<SidebarDumpHost>,
    /// Every band of the section strip, in sidebar order, including the
    /// local one (plan 063 §D2) — where `hosts` lists only the saved
    /// hosts and their rows.
    ///
    /// Empty, and so omitted, when the sidebar draws its classic single
    /// sticky `PROJECTS` header instead of a strip: `in-process` with no
    /// saved hosts, which is also every reply from before the strip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<SidebarDumpSection>,
    /// The sidebar's Agents panel (plan 080 D10). Omitted by a UI from
    /// before the panel, so its replies keep decoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_panel: Option<SidebarDumpAgentPanel>,
}

/// The sidebar's Agents panel: every agent the sidebar draws, on every
/// host, in the order the panel's sort puts them. Derived from the same
/// row cache the panel paints from, like `projects[].agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SidebarDumpAgentPanel {
    /// The `show-sidebar-agents` toggle, as `agents_visible`. `entries`
    /// stays populated while the panel is hidden.
    pub visible: bool,
    /// `"grouped"` | `"priority"` | `"recent"` — `agent-panel-sort`.
    pub sort: String,
    /// The panel's share of the split, in thousandths: the dragged value
    /// mid-drag, else the remembered one. The floors that keep both halves
    /// usable clamp only how a share is drawn, so a remembered or op-set
    /// value is kept as given; where the sidebar is too short for both, the
    /// project list keeps its own. A drag publishes the share drawn at each
    /// move, and its release commits the last one.
    pub fraction_permille: u16,
    pub entries: Vec<SidebarDumpPanelEntry>,
}

/// One line of the Agents panel. Every text field is the full string,
/// never the width-elided one drawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SidebarDumpPanelEntry {
    /// A `grouped` head for one (host, project), with how many agent
    /// entries follow it.
    Group { label: String, count: u32 },
    Agent {
        /// The tab in the wire spelling the tab ops take: `"7"` in this
        /// UI's own workspace, `"h3.7"` on a host.
        tab: String,
        name: String,
        /// The agent's display name, as the agents palette shows it.
        agent: String,
        lifecycle: AgentLifecycle,
        /// `[host › ]project`, the row's location; `""` under `grouped`,
        /// where the head above the row says it.
        location_text: String,
        status_text: String,
        time_text: String,
        is_active: bool,
        /// A disconnected host's last-known agent: listed, not pressable.
        dimmed: bool,
    },
}

/// `app.render_stats` request — read the running UI's render-path
/// counters. `reset` zeroes them *after* the read, so a caller can
/// read-reset, run a workload, then read the delta directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppRenderStatsParams {
    #[serde(default)]
    pub reset: bool,
}

/// `app.render_stats` response — running totals since process start
/// (or the last `reset: true`).
///
/// Every counter is string-wrapped: the nanosecond accumulators pass
/// 2^53 after roughly 104 days of measured render time, and a JSON
/// number would silently lose precision in any JS client. The
/// remaining counters ride the same convention so the shape is
/// uniform rather than half-and-half.
///
/// Permissive (no `deny_unknown_fields`) like every other result
/// struct, so a newer UI can add counters without breaking older
/// clients.
///
/// `view_calls`/`view_nanos`/`elide_calls`/`elide_nanos` carry `default`
/// on top of `string_int64`: a UI from before them doesn't send them, so
/// a decode against that response must still succeed (same tolerance
/// pattern as `TabOpenParams.project_id`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AppRenderStatsResult {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub refresh_calls: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub refresh_nanos: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub rows_rebuilt: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub cells_walked: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub draw_calls: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub draw_nanos: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub fill_text_calls: i64,
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub view_calls: i64,
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub view_nanos: i64,
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub elide_calls: i64,
    #[serde(with = "string_int64", default)]
    #[schemars(with = "String")]
    pub elide_nanos: i64,
}

/// `window.resize` request — programmatically set the window's logical
/// size. Test-mode only (gated by `ROOST_TEST_MODE=1`); see the op
/// const comment block below for the rationale.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowResizeParams {
    pub width: f64,
    pub height: f64,
}

/// `sidebar.set_width` request — programmatically set the projects
/// sidebar's logical width. The UI clamps through the workspace to
/// `SIDEBAR_MIN_WIDTH..=SIDEBAR_MAX_WIDTH`, so an out-of-band value
/// lands at the nearest bound rather than being rejected. Test-mode
/// only (gated by `ROOST_TEST_MODE=1`); see the op const comment block
/// below for the rationale.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SidebarSetWidthParams {
    pub width: f64,
}

/// `sidebar.set_agents_fraction` request — programmatically set the
/// sidebar's Agents panel share (plan 080 D8). The UI clamps through the
/// workspace to `AGENTS_PANEL_MIN_FRACTION..=AGENTS_PANEL_MAX_FRACTION`;
/// the floors that keep both halves usable clamp only what is drawn.
/// Test-mode only; see the op const comment block below.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SidebarSetAgentsFractionParams {
    pub fraction: f64,
}

// ============================================================================
// Event data types
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabOpenedEvent {
    pub tab: Tab,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabClosedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabStateChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub state: TabState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabTitleChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabCwdChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabNotificationEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub has_pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectCreatedEvent {
    pub project: Project,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectRenamedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectDeletedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActiveChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// `tabs.reordered` — the full post-reorder display order for one
/// project, not a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabsReorderedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub project_id: i64,
    #[serde(with = "vec_string_int64")]
    #[schemars(with = "Vec<String>")]
    pub tab_ids: Vec<i64>,
}

/// `projects.reordered` — the full post-reorder sidebar order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProjectsReorderedEvent {
    #[serde(with = "vec_string_int64")]
    #[schemars(with = "Vec<String>")]
    pub project_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HookActiveChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub active: bool,
}

/// `tab.password_input` — [`Tab::password_input`] changed. Workspace
/// state like any other tab field, so it is replayed into a resume, and a
/// client that reconnects reads the standing value off `tab.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabPasswordInputEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub password_input: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NotificationFiredEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Which raise on this tab this is — a per-tab counter the engine
    /// bumps every time a notification actually fires (#474).
    ///
    /// It exists so an acknowledgement can name the thing it answers.
    /// A client that clears on its own behalf sends this value back in
    /// [`TabClearNotificationParams::generation`], and a clear that
    /// names a superseded raise is refused rather than erasing the
    /// newer one it never saw.
    ///
    /// Defaulted for the same reason every other additive field is, and
    /// **`0` is the absence, not a raise**: the counter is bumped before
    /// it stamps, so a real generation counts from one. A peer that does
    /// not send the field has given the acknowledgement nothing to name,
    /// and the answer is then the unconditional one
    /// ([`TabClearNotificationParams::generation`] omitted). Sending `0`
    /// back would ask for a match that can never come — the clear would
    /// take nothing down while the acknowledging window stopped painting
    /// the dot anyway, leaving the raise up on every other client
    /// forever.
    #[serde(default)]
    pub generation: u64,
}

/// `agent_report.changed` — the full agent record after an accepted
/// report or shell mark.
///
/// `TabStateChangedEvent` and `HookActiveChangedEvent` still fire for
/// their (derived) slices so existing consumers keep working; this
/// carries what those two projections lose — which lifecycle, whose
/// session, and the shell axis underneath.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentReportChangedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    #[serde(default)]
    pub shell_state: ShellState,
    #[serde(default)]
    pub agent_lifecycle: AgentLifecycle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ownership: Option<Ownership>,
    /// `Tab.state` after this change (the composed lifecycle's
    /// projection), so a subscriber never re-derives it.
    pub state: TabState,
    pub hook_active: bool,
    /// `Tab.program_status` after this change. Absent means the tab has no
    /// records any more, so a mirror assigns it unconditionally.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_program_status"
    )]
    pub program_status: Option<ProgramStatusSummary>,
    /// `Tab.process` after this change. Absent means no process is stamped
    /// any more, so a mirror assigns it unconditionally.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_process"
    )]
    pub process: Option<TabProcess>,
}

// ============================================================================
// Host sessions
// ============================================================================

/// Version of the host-session protocol: the `session.*` handshake, the
/// attach handshake, and the binary data-plane framing.
///
/// Deliberately separate from [`crate::PROTOCOL_VERSION`], which
/// versions the request/response wire format every client already
/// speaks. A host-session change must not force every `roostctl` build
/// to be re-gated, and vice versa.
///
/// # The contract at `6`
///
/// Every same-UID connection to a session is **symmetric**. There is no
/// owner, no lease and no foreground: reading, typing, attaching and
/// every `session.set_*` op are open to all of them, last writer wins.
/// [`ops::EVENT_TAB_EFFECT`] fans out to every subscriber, and each
/// client decides what to do with it. So does
/// [`ops::EVENT_NOTIFICATION_FIRED`]: a session suppresses nothing,
/// because only a client knows what its own window is showing, and the
/// client already reading the tab answers for all of them with a
/// generation-checked [`ops::TAB_CLEAR_NOTIFICATION`] (#474). At `6` the
/// PTY is sized by whoever interacted with it last; `7` replaces that
/// with size ownership, below.
/// [`ops::SESSION_SET_AGENT_HOOKS`] is a **raise, never a lower**: a
/// client widens the host's own `agent-hooks` key with its own
/// allow-list and can only ever add to it (plan 064 §3.3).
///
/// # The contract at `7`
///
/// Everything above, plus program status (OSC 7501). A session tab's
/// terminal answers the program-status probe and keeps the tab's records;
/// `Tab.program_status` and `agent_report.changed`'s `program_status`
/// carry what they compose to, and `Tab.state` /
/// `AgentReportChangedEvent.state` are that composed lifecycle's
/// projection rather than the hook layer's alone. `agent_lifecycle`,
/// `shell_state` and `ownership` stay the hook layer's.
/// `DroppedReport.reason` gains `program_status` and `foreign_app`, which
/// a closed enum makes a break. An `agent_report.changed` without
/// `program_status` means the tab has no records: a mirror clears its
/// copy.
///
/// And **tab size ownership** in place of "the last interactor sizes the
/// PTY": a tab has at most one owning attachment, whose grid is the
/// PTY's. An attach takes it only when it says `take` (or nobody owns the
/// tab); deliberate input, a focused `RESIZE` and `TAKE` take it;
/// watching never does. The owner leaving hands it on. Every change is
/// announced in band (`GRID`) and as [`ops::EVENT_TAB_RESIZED`], and a
/// background [`ops::TAB_RESIZE`] on an owned tab is refused `owned`.
/// Clients name themselves with [`ops::CLIENT_HELLO`] and on every
/// attach handshake (`client_id`). The data plane's preamble is
/// `ROOSTDP3`.
///
/// # The versioning rule
///
/// **A session-socket change bumps this when a pre-bump peer could not
/// refuse it meaningfully**, in either direction. The rule is scoped to
/// this protocol's own sockets: a UI-socket op like
/// [`ops::TAB_SEND_FILE`] moves [`crate::PROTOCOL_VERSION`]'s story,
/// not this one. A new *event* name inside an existing batch does not
/// bump — a client with no name for it ignores it.
///
/// A client compares this number against the session's
/// [`SessionIdentify::session_protocol`] for **equality** and refuses
/// anything else, so the integer is the whole negotiation. What each
/// generation changed is `CHANGELOG.md`'s to tell.
pub const SESSION_PROTOCOL_VERSION: u32 = 7;

/// What a host session can encode a tab's attach payload as.
///
/// An open string, not a closed enum: a client must be able to read a
/// newer host's `payload_kinds` list, preserve the values it doesn't
/// recognize, and negotiate on the ones it does. A closed enum would
/// make an unknown kind a decode error and turn "one extra kind" into
/// a hard incompatibility.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct AttachPayloadKind(pub String);

impl AttachPayloadKind {
    /// libghostty's own terminal-state snapshot. Requires an exact
    /// `libghostty_build` match between host and client.
    pub const GHOSTTY_SNAPSHOT: &str = "ghostty-snapshot";
    /// A VT byte stream the client replays into its own terminal.
    pub const VT: &str = "vt";

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for AttachPayloadKind {
    fn from(s: &str) -> Self {
        AttachPayloadKind(s.to_string())
    }
}

impl From<String> for AttachPayloadKind {
    fn from(s: String) -> Self {
        AttachPayloadKind(s)
    }
}

impl std::fmt::Display for AttachPayloadKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The offline identity of a `roost-session` **binary** — what
/// `roost-session identify` prints, before that binary has ever bound a
/// socket or hydrated a workspace.
///
/// Deliberately a different type from [`SessionIdentify`], not a subset
/// reused via `Default`: `SessionIdentify` describes a *running*
/// session (six required fields, three of which — `payload_kinds`,
/// `session_id`, `started_at` — only exist once a process has actually
/// started serving) and answers `session.identify` over the wire. This
/// type describes a binary sitting on disk and answers a plain CLI
/// invocation with no process, no socket, and no side effects; the
/// bootstrap probe (plan 039) execs a candidate with `identify` and
/// compares this triple against the client's own before ever streaming
/// bytes at it. `roost-ipc` stays free of a `roost-vt` dependency
/// because of this split — it is a plain data carrier, and the
/// `libghostty_build` value is constructed by producers (`roost-session`
/// for its own build, `roost-iced` for the client's expected value) that
/// already depend on `roost-vt` for other reasons.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionBinaryIdentity {
    pub app_version: String,
    pub session_protocol: u32,
    pub libghostty_build: String,
    /// Built outside the release workflow (plan 076 D2). Absent on the
    /// wire for a release build, and from every binary that predates it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dev: bool,
    /// The commit this binary was built from, 7 hex characters, when
    /// the build could read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
}

/// `session.identify` result — the first thing a client asks a host
/// session for, so every incompatibility is caught on stable JSON
/// before any binary frame exists.
///
/// `libghostty_build` is the pinned Ghostty build identity; it must
/// match exactly for [`AttachPayloadKind::GHOSTTY_SNAPSHOT`] to be
/// negotiable. `started_at` is an RFC3339 timestamp, carried as a
/// string so the wire stays human-readable and free of a date-time
/// dependency on either side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionIdentify {
    pub app_version: String,
    pub session_protocol: u32,
    pub payload_kinds: Vec<AttachPayloadKind>,
    pub libghostty_build: String,
    pub session_id: String,
    pub started_at: String,
    /// Why the last attempt to write `state.json` failed, absent while
    /// the layout is landing (#481). The standing value behind the
    /// live-only [`DurabilityChangedEvent`], read here at connect and
    /// again after a resync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    /// The ops this session would dispatch right now — `identify.ops`,
    /// for this socket. Absent from an older session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ops: Option<Vec<String>>,
    /// As [`SessionBinaryIdentity::dev`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dev: bool,
    /// As [`SessionBinaryIdentity::git_sha`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    /// The daemon's own executable, canonicalised once when it started,
    /// and absent when that did not resolve. A path a peer supplied:
    /// clients run it only for a session on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
}

/// `session.identify` params — empty today, a struct (not a bare
/// `Value`) so the op rejects unknown fields the same way every other
/// op does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionIdentifyParams {}

/// `session.stop` params — empty: stop takes no options. A future
/// deadline override lands here rather than in a new op.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionStopParams {}

/// `session.stop` result — how every tab that was live when the stop
/// began was accounted for. The three lists partition that id set, and
/// each is sorted.
///
/// * `reaped` — hung up and reaped without a direct kill.
/// * `killed` — still live at the soft deadline, so it was SIGKILLed.
/// * `abandoned` — still unreaped after the post-kill tail; the session
///   stopped waiting for it.
///
/// Tab ids are string-encoded like every other id on this wire, so a
/// JavaScript client can't round them through a lossy `Number`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionStopResult {
    #[serde(with = "vec_string_int64")]
    #[schemars(with = "Vec<String>")]
    pub reaped: Vec<i64>,
    #[serde(with = "vec_string_int64")]
    #[schemars(with = "Vec<String>")]
    pub killed: Vec<i64>,
    #[serde(with = "vec_string_int64")]
    #[schemars(with = "Vec<String>")]
    pub abandoned: Vec<i64>,
}

/// [`ops::CLIENT_HELLO`] params: who is on the other end of this control
/// connection.
///
/// `client_id` is opaque and stable for the client process's lifetime,
/// across its reconnects: 1–64 bytes of `[A-Za-z0-9._-]`. `label` is for
/// display only: 1–64 characters once trimmed, no control characters.
/// [`Self::validate`] is the one place both rules live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClientHelloParams {
    pub client_id: String,
    pub label: String,
}

/// The longest `client_id` and `label` [`ClientHelloParams`] admits.
pub const MAX_CLIENT_FIELD: usize = 64;

impl ClientHelloParams {
    /// The params as the session records them, with the label trimmed,
    /// or why they are refused.
    pub fn validate(self) -> Result<Self, String> {
        validate_client_id(&self.client_id)?;
        // On the label as sent: a trim would otherwise quietly drop a
        // leading tab or a trailing newline instead of refusing it.
        if self.label.chars().any(char::is_control) {
            return Err("label must not contain control characters".to_string());
        }
        let label = self.label.trim();
        let chars = label.chars().count();
        if chars == 0 || chars > MAX_CLIENT_FIELD {
            return Err(format!(
                "label must be 1-{MAX_CLIENT_FIELD} characters after trimming, got {chars}"
            ));
        }
        Ok(Self {
            label: label.to_string(),
            client_id: self.client_id,
        })
    }
}

/// The one `client_id` rule, for a hello and an attach handshake alike:
/// 1–64 bytes of `[A-Za-z0-9._-]`.
pub fn validate_client_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_CLIENT_FIELD {
        return Err(format!(
            "client_id must be 1-{MAX_CLIENT_FIELD} bytes, got {}",
            id.len()
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("client_id must be [A-Za-z0-9._-] only".to_string());
    }
    Ok(())
}

/// [`ops::CLIENT_HELLO`] result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientHelloResult {
    /// Whether this connection arrived through a `client-bridge` that
    /// announced itself with a [`BridgePreamble`].
    pub bridged: bool,
}

/// [`ops::TAB_TAKE_SIZE`] params. On a session the tab id is bare; the
/// `h<host>.<id>` spelling is a UI socket's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabTakeSizeParams {
    pub tab_id: WireTabRef,
}

/// [`ops::TAB_TAKE_SIZE`] result: the tab's grid once the caller's
/// client owns it. A UI socket asked about an in-process tab answers that
/// tab's own grid: it always follows the window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabTakeSizeResult {
    pub cols: u16,
    pub rows: u16,
}

/// [`ops::TAB_RELEASE_SIZE`] params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabReleaseSizeParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// [`ops::TAB_FAIL_NEXT_RESIZE`] params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabFailNextResizeParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// [`ops::TAB_DROP_DATA_CONNS`] params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabDropDataConnsParams {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
}

/// [`ops::EVENT_TAB_RESIZED`] data: a session tab's grid or size owner
/// changed. The same fact a `GRID` frame carries in band, for clients
/// with no attachment to the tab; `owner` is always present, `null` when
/// nobody owns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabResizedEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub cols: u16,
    pub rows: u16,
    pub owner: Option<SizeOwner>,
}

/// The one line a `client-bridge` writes toward a session before it
/// relays anything: where the bridged connection came from.
///
/// Recognised only by a session socket, and only as a connection's first
/// line: a JSON object whose sole key is `bridge`. The session answers
/// [`BRIDGE_ACCEPTED`] and then reads the next line as if it were the
/// first. Advisory, not a credential: every peer of that socket is
/// already the session's own uid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgePreamble {
    pub bridge: BridgeOrigin,
}

/// The bridge's own `SSH_CONNECTION` / `SSH_CLIENT`, each `None` when
/// unset. Unknown keys are ignored so a later bridge can say more.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeOrigin {
    pub ssh_connection: Option<String>,
    pub ssh_client: Option<String>,
}

/// The session's answer to a [`BridgePreamble`], newline excluded.
pub const BRIDGE_ACCEPTED: &str = r#"{"bridge":"accepted"}"#;

/// The longest [`BridgePreamble`] line a session accepts, newline
/// excluded.
pub const MAX_BRIDGE_PREAMBLE: usize = 4096;

/// One atomic push on the events connection.
///
/// A single workspace commit can publish several events under the same
/// `revision`, so a per-envelope revision cannot detect loss mid-commit.
/// Batching the envelopes that share a revision makes the client's gap
/// check ("did I skip a revision?") sufficient: a client that sees a
/// jump re-pulls `tab.list` rather than trying to reconstruct what it
/// missed.
///
/// A commit that produced no events is pushed as an **empty** batch
/// rather than skipped, so a gap on the wire always means loss.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventBatch {
    pub revision: u64,
    #[serde(default)]
    pub events: Vec<EventEnvelope>,
}

/// The first line of a data connection: not a request envelope, which
/// is exactly how the server tells the two apart (an object with
/// `attach` and no `op`).
///
/// The whole negotiation rides this line — there is no control-plane
/// half and no ticket. `attach` names the tab as a `string_int64` like
/// every other id on this wire, and [`AttachHandshake::terms`] carries
/// what the connection is offering to be served.
///
/// Permissive on decode — a newer client may carry fields this build
/// has never heard of, and refusing the whole handshake over one would
/// turn an additive change into a hard incompatibility. Every session
/// *params* struct is `deny_unknown_fields`; this handshake is the one
/// permissive request on the wire, which is exactly what makes a future
/// handshake field additive instead of a generation. The resume
/// triple is all-or-nothing in practice: `resume_from_seq` without a
/// matching `server_epoch` + `tab_generation` falls back to snapshot
/// mode rather than erroring.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawAttachHandshake", into = "RawAttachHandshake")]
pub struct AttachHandshake {
    /// The tab, as a `string_int64`.
    pub attach: String,
    pub protocol_version: u32,
    pub terms: AttachHandshakeTerms,
    pub resume_from_seq: Option<u64>,
    pub server_epoch: Option<u64>,
    pub tab_generation: Option<u64>,
}

/// What the handshake negotiates, decoded as a unit: either all of it
/// is there or the line is a `parse-error` naming the field that is
/// missing.
///
/// `session_id` is the value [`ops::SESSION_IDENTIFY`] reported. It is
/// required because it is what binds an attach to the session the
/// client negotiated with: without it a dial released after a drop
/// could land on a **replacement** session listening at the same socket
/// path and stream a tab the client never asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttachHandshakeTerms {
    pub session_id: String,
    /// The client's preference order; the server serves the first entry
    /// that is both advertised and eligible.
    pub kinds: Vec<AttachPayloadKind>,
    pub cols: u16,
    pub rows: u16,
    /// Zero from a headless client, which has no cell metrics.
    pub cell_w_px: u16,
    pub cell_h_px: u16,
    pub libghostty_build: String,
    /// Whether this attach takes the tab's size: an explicit tab switch
    /// says `true`, and the tab is resized to `cols`/`rows` before the
    /// snapshot is encoded. `false` is an automatic attach (a restore, a
    /// reconnect), which takes only a tab nobody owns — otherwise its
    /// grid is advisory and the tab keeps its owner's size.
    pub take: bool,
    /// Which client this attachment belongs to: the id it said
    /// [`ops::CLIENT_HELLO`] with, in [`ClientHelloParams::client_id`]'s
    /// format. Ownership, reclaim and handoff are all decided per client.
    pub client_id: String,
}

impl AttachHandshake {
    /// A fresh attach: the tab, the terms, and a full snapshot stream
    /// behind them. No round trip — the data connection is the whole
    /// negotiation.
    pub fn snapshot(tab_id: i64, terms: AttachHandshakeTerms) -> Self {
        AttachHandshake {
            attach: tab_id.to_string(),
            protocol_version: SESSION_PROTOCOL_VERSION,
            terms,
            ..AttachHandshake::default()
        }
    }

    /// Ask for the stream from `from_seq` on instead of a new snapshot.
    ///
    /// The identity triple is what makes a stale stream unresumable by
    /// construction, so it is not optional here even though serde
    /// tolerates its absence: a miss on any of the three is answered
    /// with `mode: "snapshot"` in the same reply, never an error.
    pub fn resume(
        tab_id: i64,
        terms: AttachHandshakeTerms,
        from_seq: u64,
        server_epoch: u64,
        tab_generation: u64,
    ) -> Self {
        AttachHandshake {
            resume_from_seq: Some(from_seq),
            server_epoch: Some(server_epoch),
            tab_generation: Some(tab_generation),
            ..AttachHandshake::snapshot(tab_id, terms)
        }
    }
}

/// Flat mirror of [`AttachHandshake`] — the terms ride the same JSON
/// object as the rest of the line, and "all of them or none of them" is
/// a rule serde cannot state on a nested struct while still naming the
/// field that is missing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
struct RawAttachHandshake {
    attach: String,
    protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kinds: Option<Vec<AttachPayloadKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell_w_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cell_h_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    libghostty_build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    take: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume_from_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab_generation: Option<u64>,
}

impl TryFrom<RawAttachHandshake> for AttachHandshake {
    type Error = String;

    fn try_from(raw: RawAttachHandshake) -> Result<Self, String> {
        let terms = AttachHandshakeTerms {
            session_id: raw
                .session_id
                .ok_or("an attach handshake is missing `session_id`")?,
            kinds: raw.kinds.ok_or("an attach handshake is missing `kinds`")?,
            cols: raw.cols.ok_or("an attach handshake is missing `cols`")?,
            rows: raw.rows.ok_or("an attach handshake is missing `rows`")?,
            // A headless client has no cell metrics to report, so these
            // two are the only terms a handshake may leave out.
            cell_w_px: raw.cell_w_px.unwrap_or(0),
            cell_h_px: raw.cell_h_px.unwrap_or(0),
            libghostty_build: raw
                .libghostty_build
                .ok_or("an attach handshake is missing `libghostty_build`")?,
            take: raw.take.ok_or("an attach handshake is missing `take`")?,
            client_id: raw
                .client_id
                .ok_or("an attach handshake is missing `client_id`")?,
        };
        Ok(AttachHandshake {
            attach: raw.attach,
            protocol_version: raw.protocol_version,
            terms,
            resume_from_seq: raw.resume_from_seq,
            server_epoch: raw.server_epoch,
            tab_generation: raw.tab_generation,
        })
    }
}

impl JsonSchema for AttachHandshake {
    fn schema_name() -> Cow<'static, str> {
        "AttachHandshake".into()
    }

    /// [`RawAttachHandshake`]'s derived schema, with `required` replaced
    /// to match [`TryFrom<RawAttachHandshake>`] exactly: every terms
    /// field the conversion `ok_or`s on, plus the two top-level fields
    /// that are never optional. `cell_w_px`/`cell_h_px` stay out —
    /// they default to 0 for a headless client — and so does the
    /// all-or-nothing resume triple, which falls back to snapshot mode
    /// rather than erroring. A required field is also not nullable: the
    /// conversion refuses a `null` exactly as it refuses a missing field.
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        const REQUIRED: [&str; 9] = [
            "attach",
            "protocol_version",
            "session_id",
            "kinds",
            "cols",
            "rows",
            "libghostty_build",
            "take",
            "client_id",
        ];
        let mut schema = RawAttachHandshake::json_schema(generator);
        if let Some(properties) = schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            for name in REQUIRED {
                let Some(ty) = properties.get_mut(name).and_then(|p| p.get_mut("type")) else {
                    continue;
                };
                if let serde_json::Value::Array(types) = ty {
                    types.retain(|t| t != "null");
                    if let [only] = types.as_slice() {
                        *ty = only.clone();
                    }
                }
            }
        }
        schema.insert("required".to_string(), json!(REQUIRED));
        schema
    }
}

impl From<AttachHandshake> for RawAttachHandshake {
    fn from(h: AttachHandshake) -> Self {
        let t = h.terms;
        RawAttachHandshake {
            attach: h.attach,
            protocol_version: h.protocol_version,
            session_id: Some(t.session_id),
            kinds: Some(t.kinds),
            cols: Some(t.cols),
            rows: Some(t.rows),
            cell_w_px: Some(t.cell_w_px),
            cell_h_px: Some(t.cell_h_px),
            libghostty_build: Some(t.libghostty_build),
            take: Some(t.take),
            client_id: Some(t.client_id),
            resume_from_seq: h.resume_from_seq,
            server_epoch: h.server_epoch,
            tab_generation: h.tab_generation,
        }
    }
}

/// How the server chose to serve an accepted handshake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AttachMode {
    /// Full snapshot stream, then live frames. The fallback for every
    /// resume that cannot be honored.
    #[default]
    Snapshot,
    /// Replay from the tab's ring, then live frames — no snapshot.
    Resume,
}

/// The accepted arm of an [`AttachHandshakeReply`].
///
/// `seq` is the fence: the client has everything up to and including
/// it, and the next `PTY` frame carries `seq + 1`. Snapshot mode fences
/// at the snapshot's own encode point; resume mode fences at
/// `resume_from_seq - 1`.
///
/// `snapshot_cols`/`snapshot_rows` are the geometry the bytes that
/// follow were written for: in snapshot mode what the payload was
/// actually encoded at, in resume mode the tab's own grid at the
/// handoff. A `vt` client builds its terminal at the attach geometry, so
/// replaying a payload encoded at another width there wraps lines and
/// misplaces absolute cursor moves; it hydrates at this size and resizes
/// afterwards. A resuming client replays the ring into the terminal it
/// kept, which has the same problem for the same reason.
///
/// Sent on **every** accepted reply — both modes, taking or not. An
/// attach that took the tab did resize it to its own geometry, and a
/// resuming client did leave one behind — but another client can take
/// the tab in between, so "the client asked for it" is not evidence of
/// what the bytes say. When the two agree the fields are a no-op.
/// Never absent: under protocol equality every session that answers an
/// accepted handshake states the geometry its bytes were written for.
///
/// `snapshot_cell_w_px`/`snapshot_cell_h_px` are the session
/// terminal's cell size at that same instant (0 until a client has
/// stated one). A client's copy of the tab is sized with them, not with
/// its own font: libghostty derives a Kitty image's cell span — and so
/// the cursor's move past it — from the terminal's cell size.
///
/// `owner` is the tab's size owner at that same instant (`None`: nobody
/// owns it), read in the tab task's turn that encoded the snapshot or
/// cut the resume, so the grid and the owner describe one moment.
/// Anything that changes either afterwards reaches the client as a
/// `GRID` frame.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AttachAccepted {
    pub kind: AttachPayloadKind,
    pub mode: AttachMode,
    pub seq: u64,
    pub server_epoch: u64,
    pub tab_generation: u64,
    pub snapshot_cols: u16,
    pub snapshot_rows: u16,
    pub snapshot_cell_w_px: u16,
    pub snapshot_cell_h_px: u16,
    pub owner: Option<SizeOwner>,
}

/// Which client sizes a tab: the client id its owning attachment was
/// made with, and the label that attachment carried. The label is
/// display only — two windows on one host share it, the id tells them
/// apart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SizeOwner {
    pub client_id: String,
    pub label: String,
}

/// A `GRID` frame's JSON payload: the tab's grid, the session
/// terminal's cell size (as [`AttachAccepted::snapshot_cell_w_px`]) and
/// the size owner as of PTY frame `seq`, applied after that frame and
/// before `seq + 1`. Several may share one `seq`; they apply in arrival
/// order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridFrame {
    pub seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub cell_w_px: u16,
    pub cell_h_px: u16,
    pub owner: Option<SizeOwner>,
}

/// A key that has to be on the wire even when its value is `null`:
/// `Some(None)` is a present `null`, `None` an absent key.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The one JSON line a data connection gets back before the wire turns
/// binary — or the only line it gets, if the handshake is refused.
///
/// The `ok` flag is the discriminant, mirroring [`Response`]'s shape so
/// a client reads both the same way. `u64`s ride as bare JSON numbers
/// (the [`EventBatch::revision`] precedent): these are counters, not
/// ids, and the string-int64 convention does not apply to them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawAttachHandshakeReply", into = "RawAttachHandshakeReply")]
pub enum AttachHandshakeReply {
    Accepted(AttachAccepted),
    /// Written, then the connection closes. Codes: `protocol-mismatch`,
    /// `parse-error`, `session-mismatch`, `not-found`,
    /// `unsupported-kind`, `build-mismatch`, `invalid-param`,
    /// `shutting-down`, `too-many-attaches`, `snapshot-failed`,
    /// `internal`.
    Rejected(ResponseError),
}

impl AttachHandshakeReply {
    pub fn rejected(code: impl Into<String>, message: impl Into<String>) -> Self {
        AttachHandshakeReply::Rejected(ResponseError {
            code: code.into(),
            message: message.into(),
        })
    }
}

/// Flat mirror of [`AttachHandshakeReply`] — serde has no bool-tagged
/// enum representation, and a hand-written `Deserialize` would be a lot
/// of code to say "look at `ok`".
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
struct RawAttachHandshakeReply {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<AttachPayloadKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<AttachMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tab_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_cell_w_px: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_cell_h_px: Option<u16>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    owner: Option<Option<SizeOwner>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ResponseError>,
}

impl TryFrom<RawAttachHandshakeReply> for AttachHandshakeReply {
    type Error = String;

    fn try_from(raw: RawAttachHandshakeReply) -> Result<Self, String> {
        if raw.ok {
            Ok(AttachHandshakeReply::Accepted(AttachAccepted {
                kind: raw
                    .kind
                    .ok_or("accepted handshake reply is missing `kind`")?,
                mode: raw
                    .mode
                    .ok_or("accepted handshake reply is missing `mode`")?,
                seq: raw.seq.ok_or("accepted handshake reply is missing `seq`")?,
                server_epoch: raw
                    .server_epoch
                    .ok_or("accepted handshake reply is missing `server_epoch`")?,
                tab_generation: raw
                    .tab_generation
                    .ok_or("accepted handshake reply is missing `tab_generation`")?,
                snapshot_cols: raw
                    .snapshot_cols
                    .ok_or("accepted handshake reply is missing `snapshot_cols`")?,
                snapshot_rows: raw
                    .snapshot_rows
                    .ok_or("accepted handshake reply is missing `snapshot_rows`")?,
                snapshot_cell_w_px: raw
                    .snapshot_cell_w_px
                    .ok_or("accepted handshake reply is missing `snapshot_cell_w_px`")?,
                snapshot_cell_h_px: raw
                    .snapshot_cell_h_px
                    .ok_or("accepted handshake reply is missing `snapshot_cell_h_px`")?,
                owner: raw
                    .owner
                    .ok_or("accepted handshake reply is missing `owner`")?,
            }))
        } else {
            Ok(AttachHandshakeReply::Rejected(
                raw.error
                    .ok_or("rejected handshake reply is missing `error`")?,
            ))
        }
    }
}

impl JsonSchema for AttachHandshakeReply {
    fn schema_name() -> Cow<'static, str> {
        "AttachHandshakeReply".into()
    }

    /// Two arms over [`RawAttachHandshakeReply`]'s properties, matching
    /// `TryFrom<RawAttachHandshakeReply>` field for field: `ok: true`
    /// requires everything [`AttachAccepted`] carries, `ok: false`
    /// requires only `error`. A single flat `required` list (what the
    /// derive would produce) cannot state that — it would either demand
    /// the accepted fields on a rejection or leave them all optional.
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let raw = RawAttachHandshakeReply::json_schema(generator);
        let properties = raw
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .expect("RawAttachHandshakeReply schema has properties");

        let mut accepted_properties = properties.clone();
        accepted_properties.insert("ok".to_string(), json!({"const": true}));
        let accepted = json_schema!({
            "type": "object",
            "properties": accepted_properties,
            "required": [
                "ok",
                "kind",
                "mode",
                "seq",
                "server_epoch",
                "tab_generation",
                "snapshot_cols",
                "snapshot_rows",
                "snapshot_cell_w_px",
                "snapshot_cell_h_px",
                "owner",
            ],
        });

        let mut rejected_properties = properties;
        rejected_properties.insert("ok".to_string(), json!({"const": false}));
        let rejected = json_schema!({
            "type": "object",
            "properties": rejected_properties,
            "required": ["ok", "error"],
        });

        json_schema!({"oneOf": [accepted, rejected]})
    }
}

impl From<AttachHandshakeReply> for RawAttachHandshakeReply {
    fn from(reply: AttachHandshakeReply) -> Self {
        match reply {
            AttachHandshakeReply::Accepted(a) => RawAttachHandshakeReply {
                ok: true,
                kind: Some(a.kind),
                mode: Some(a.mode),
                seq: Some(a.seq),
                server_epoch: Some(a.server_epoch),
                tab_generation: Some(a.tab_generation),
                snapshot_cols: Some(a.snapshot_cols),
                snapshot_rows: Some(a.snapshot_rows),
                snapshot_cell_w_px: Some(a.snapshot_cell_w_px),
                snapshot_cell_h_px: Some(a.snapshot_cell_h_px),
                owner: Some(a.owner),
                error: None,
            },
            AttachHandshakeReply::Rejected(error) => RawAttachHandshakeReply {
                ok: false,
                error: Some(error),
                ..RawAttachHandshakeReply::default()
            },
        }
    }
}

// ============================================================================
// Host registry (client-side saved hosts, host-sessions HS-2)
// ============================================================================

/// A saved host, as the UI socket's `host.*` ops carry it. Mirrors
/// `roost-engine`'s `persistence::HostSnapshot` field-for-field; kept as
/// a separate type because this crate does not depend on `roost-engine`
/// (the wire is the shared vocabulary, not the storage struct).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Host {
    pub id: String,
    pub label: String,
    pub target: String,
    #[serde(default)]
    pub last_connected: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostAddParams {
    pub label: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostAddResult {
    pub host: Host,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostRemoveParams {
    pub id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostListParams {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostListResult {
    pub hosts: Vec<Host>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostConnectParams {
    pub id: String,
    /// `ROOST_TEST_MODE=1` only: route this connect through the same
    /// `RequestOrigin::User` a sidebar or palette click carries, instead
    /// of `host.connect`'s ordinary `Ipc` origin (plan 039 §3.5's
    /// never-a-modal-at-a-machine rule). Ignored outside test mode, so
    /// it can never let a real `roostctl`/IPC caller raise a consent
    /// dialog. The `tools/roosttest` harness is IPC-only and has no
    /// other way to reach the bootstrap offer or the remote-restart
    /// prompt, which are both gated on a *person* having asked.
    ///
    /// `skip_serializing_if` rather than a bare default: this is a test
    /// seam, and a production `host.connect` frame should not carry it
    /// at all. (It is no longer load-bearing for `roostctl host
    /// disconnect` — that op is sent its own `HostDisconnectParams`.)
    #[serde(default, skip_serializing_if = "is_false")]
    pub test_user_origin: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn lenient_dropped_reports<'de, D>(deserializer: D) -> Result<Option<DroppedReports>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_value(value).ok()))
}

/// An unknown state, kind or `decided_by` reads the whole summary as
/// absent: the shape and its enums are open (ipc-compatibility.md).
fn lenient_program_status<'de, D>(deserializer: D) -> Result<Option<ProgramStatusSummary>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_value(value).ok()))
}

/// An unknown `state` reads the whole object as absent: the value is open
/// (ipc-compatibility.md).
fn lenient_process<'de, D>(deserializer: D) -> Result<Option<TabProcess>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.and_then(|value| serde_json::from_value(value).ok()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostDisconnectParams {
    pub id: String,
}

/// What `host.connect` / `host.disconnect` answer: the saved host and
/// the connection state the request left it in.
///
/// The state is what the client asked *for*, not the far end's verdict:
/// `host.connect` starts an attempt and answers `connecting`, because
/// waiting for a dial, an identify and a subscribe before replying would
/// block the caller on a remote round trip it can watch on the events
/// stream instead. A caller that wants the settled answer polls
/// [`host.status`](HostStatus) — which reports the connection state the
/// sidebar's band is drawn from, not the state a request asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostConnectionResult {
    pub host: Host,
    /// One of [`host_state`]'s spellings.
    pub state: String,
}

/// `host.status` request: every saved host, or just the one named.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostStatusParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// [`ops::HOST_SIZE_TRACE`] request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostSizeTraceParams {
    /// The host tab, as `h<host>.<id>` (or a bare id meaning the local
    /// session's, under `local-backend = session`).
    pub tab_id: WireTabRef,
}

/// One size-ownership action a window took for a host tab, in the order
/// it took them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum SizeTraceAction {
    /// An attach handshake went out, asking to take the size or not.
    AttachSent { take: bool },
    /// The session accepted an attach handshake, resuming the stream or
    /// with a fresh snapshot.
    AttachAccepted { resumed: bool },
    /// A copy captured its text off the mirror.
    CopyCaptured,
    /// A `TAKE` frame was queued.
    TakeSent,
    /// A `DETACH` frame was queued.
    DetachSent,
    /// A `RESIZE` frame was queued, focused or not.
    ResizeSent { focused: bool },
    /// A `GRID` resized the mirror.
    GridApplied { cols: u16, rows: u16 },
}

/// [`ops::HOST_SIZE_TRACE`] result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostSizeTraceResult {
    pub actions: Vec<SizeTraceAction>,
    /// How many `tab.resize` ops the background resize wave sent the tab.
    pub wave_sends: u32,
    /// Whether the wave has parked the tab on an `owned` refusal.
    pub parked: bool,
}

/// `host.update` / `host.restart` request.
///
/// `confirm` has to be `true`: both act on a host's software or end its
/// shells, and a caller that left it out is refused rather than obeyed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HostActionParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub confirm: bool,
}

/// What `host.update` / `host.restart` answer: the action was started.
/// Its outcome is `host.status.update.action`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostActionResult {
    pub accepted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostStatusResult {
    pub hosts: Vec<HostStatus>,
}

/// One saved host's connection state, as the sidebar's band reads it
/// (plan 042 §3.1).
///
/// The registry fields come first and verbatim from [`Host`], so a
/// caller correlating state with a saved host needs no second op.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostStatus {
    pub id: String,
    pub label: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_connected: Option<String>,
    /// Which connection attempt this host is on — bumped once per
    /// attempt *started* (an explicit `host.connect`, a launch
    /// auto-reconnect, or one rung of the ssh retry ladder), `0` before
    /// the first, and kept across a disconnect.
    ///
    /// **The monotonic edge a poller waits on.** Two consecutive
    /// attempts can fail with byte-identical reasons, so "disconnected
    /// with a reason" cannot tell attempt N from N−1; reading this
    /// before a connect and waiting for it to advance can. It counts
    /// attempts rather than connections precisely so a host whose ssh
    /// handshake never succeeds still moves it.
    pub generation: u64,
    /// One of [`host_state`]'s spellings — the same vocabulary
    /// `host.connect` answers with, produced by the same classifier the
    /// band's dot reads.
    pub state: String,
    /// The connection's own one-line reason, untruncated. This is the
    /// band's *input*; [`Self::rollup`] is what it renders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The long form behind [`Self::reason`], when there is one the
    /// band has no room for.
    ///
    /// One thing fills it today: a **localhost session that could not be
    /// started**, where [`Self::reason`] is the ≤45-character band line
    /// (`"cannot find roost-session"`, `"roost-session failed to
    /// start"`) and this is what actually happened — the launch ladder's
    /// three rungs verbatim, the exec error, or the daemon's own
    /// verdict. Such a host also carries no [`Self::retry`]: nothing a
    /// retry could do would find a binary, so it settles and waits for
    /// ↻ Reconnect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The band's *output*: the sidebar reducer's own rollup string,
    /// verbatim. For a **connected** host that is the agent count
    /// (`"3 agents"`), not state text; absent when the band shows no
    /// rollup at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollup: Option<String>,
    /// The retry waiting to fire, absent when nothing will happen until
    /// the user asks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetrySchedule>,
    /// What the last attach this client accepted on this host is being
    /// decoded as — one of [`AttachPayloadKind`]'s spellings.
    ///
    /// `"vt"` is the fallback a libghostty build skew lands on, and the
    /// only way to see it from outside: a host on it connects normally,
    /// with no dot and no dialog, at that payload's documented fidelity.
    /// Absent until a tab has actually attached over the live
    /// connection — it reports what is being decoded, never what could
    /// be — and it goes when that connection does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_kind: Option<String>,
    /// What this host's live connection established about the session
    /// behind it. Absent unless the connection is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<HostConnectStatus>,
    /// How many tab rows this host's sidebar section is listing right
    /// now — the "5 tabs" a person reads, and the observable a caller
    /// polls to see that a reconnect never blanked the section.
    ///
    /// Always present, `0` included: a reader watching it across a
    /// reconnect needs a number every time it asks, not a key that
    /// comes and goes.
    #[serde(default)]
    pub tabs: usize,
    /// Whether this host's session is up to date with this client, and
    /// what a restart would run (plan 076 D7). Present whenever the
    /// session's identity is known — connected, or refused at the gate
    /// (`needs-restart`) — and absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<HostUpdateStatus>,
}

/// The `update` object on [`HostStatus`] (plan 076 D7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostUpdateStatus {
    /// One of [`host_update_state`]'s spellings.
    pub state: String,
    /// Present only for `session-newer`: `true` when the session refused
    /// this client, which then has to be updated to connect at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    /// The running session's build.
    pub session: BuildStatus,
    /// This client's build, as the comparison read it.
    pub client: BuildStatus,
    /// The newer build already in place on an ssh host — this client's
    /// own install, or one a probe found — whether or not a restart can
    /// run it (`restart` says). Absent when nothing newer is installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<BuildStatus>,
    pub restart: HostRestartStatus,
    /// The latest install, restart or update started on this host, kept
    /// across reconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<HostActionStatus>,
}

/// One install, restart or update, as `host.status` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostActionStatus {
    /// One of [`host_action_kind`]'s spellings.
    pub kind: String,
    /// One of [`host_action_phase`]'s spellings.
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One build, as `host.status` names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BuildStatus {
    pub version: String,
    /// As [`SessionBinaryIdentity::dev`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dev: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
}

/// Whether Restart Session is offered for a host, and onto what.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostRestartStatus {
    pub offered: bool,
    /// Why it is not offered when no binary a restart could run is
    /// usable: `missing`, `unreadable`, `older`, `incompatible` or
    /// `override`. Absent when it is offered, and when the state alone
    /// rules a restart out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The binary a restart would run, once it has been identified.
    /// Absent while it has not been checked yet; the confirm resolves it
    /// afresh either way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<RestartTargetStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RestartTargetStatus {
    pub version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dev: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// `bundled`, `running`, `override` or `installed`.
    pub source: String,
}

/// What one connect attempt established about the session it reached
/// (plan 056 §3.1) — the `connect` object on [`HostStatus`].
///
/// Facts about a live connection, so the whole object goes when the
/// connection does. Everything here is settled during the prologue,
/// before any tab has attached, which is what makes
/// [`Self::reduced_fidelity`] readable earlier than
/// [`HostStatus::payload_kind`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostConnectStatus {
    /// The session's own id, as `session.identify` reports it.
    pub session_id: String,
    /// This client and the session pin different libghostty builds and
    /// the connection fell back to the `vt` payload: links, the
    /// inactive screen and soft wrapping are off until the session runs
    /// a matching build.
    pub reduced_fidelity: bool,
    /// The connection replayed the events it missed instead of taking a
    /// fresh `tab.list`. Describes the **prologue** only.
    pub resumed: bool,
    /// The revision the replay resumed from, as the session's subscribe
    /// ack attested it. Absent unless [`Self::resumed`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_revision: Option<u64>,
}

/// An armed auto-reconnect: what was scheduled, not what is left.
///
/// `delay_ms` is the delay the timer was armed with; `armed_at` is when,
/// so a caller that wants a countdown can compute one. Only the ssh
/// ladder carries an `attempt`/`budget` pair and a [`Self::reason`] — a
/// localhost retry is the connection task's own backoff and its counter
/// never leaves the task, so those four are absent there and `delay_ms`
/// is the whole story.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetrySchedule {
    pub delay_ms: u64,
    /// The 1-based attempt number the band shows in `(3/10)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub armed_at: Option<String>,
    /// **Why** this rung was armed: the classified copy of the failure
    /// that caused it, in the same words the give-up line uses for it
    /// (plan 044 §3.3, #399). Not always the same *value* as a
    /// give-up's, though: that one names the drop which exhausted the
    /// ladder, which may carry no family at all.
    ///
    /// It lives here rather than in [`HostStatus::reason`] because that
    /// field is the band's *input* and [`HostStatus::rollup`] is derived
    /// from it: while a rung is armed the band has to read
    /// `reconnecting in 8s (3/10)`, so the family needs its own slot or
    /// it is unreadable until the attempt settles.
    ///
    /// Absent when the drop carried no family — a bare bridge EOF, which
    /// is the usual shape of the **first** rung of an outage (the live
    /// connection dying), so a `retry` with no `reason` is ordinary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The wire spellings of a host's connection state, shared by
/// `host.connect`, `host.disconnect`, and anything that reports one.
///
/// Kebab-case to match the error codes beside them on this wire
/// (`build-mismatch`).
pub mod host_state {
    pub const DISCONNECTED: &str = "disconnected";
    pub const CONNECTING: &str = "connecting";
    pub const CONNECTED: &str = "connected";
    pub const STOPPED: &str = "stopped";
    pub const NEEDS_RESTART: &str = "needs-restart";
}

/// [`HostUpdateStatus::state`]'s spellings.
pub mod host_update_state {
    pub const UP_TO_DATE: &str = "up-to-date";
    pub const AVAILABLE: &str = "available";
    pub const STAGED: &str = "staged";
    pub const REQUIRED: &str = "required";
    pub const SESSION_NEWER: &str = "session-newer";
    pub const UNORDERED: &str = "unordered";
    pub const UNKNOWN: &str = "unknown";
}

/// [`HostRestartStatus::why`]'s spellings.
pub mod host_restart_why {
    pub const MISSING: &str = "missing";
    pub const UNREADABLE: &str = "unreadable";
    pub const OLDER: &str = "older";
    pub const INCOMPATIBLE: &str = "incompatible";
    pub const OVERRIDE: &str = "override";
}

/// [`HostActionStatus::kind`]'s spellings.
pub mod host_action_kind {
    pub const INSTALL: &str = "install";
    pub const RESTART: &str = "restart";
    pub const UPDATE: &str = "update";
}

/// [`HostActionStatus::phase`]'s spellings.
pub mod host_action_phase {
    pub const RUNNING: &str = "running";
    pub const DONE: &str = "done";
    pub const FAILED: &str = "failed";
}

/// [`RestartTargetStatus::source`]'s spellings.
pub mod host_restart_source {
    pub const BUNDLED: &str = "bundled";
    pub const RUNNING: &str = "running";
    pub const OVERRIDE: &str = "override";
    pub const INSTALLED: &str = "installed";
}

// ============================================================================
// HS-2 server-side additions: effects envelopes + theme reseed
// ============================================================================
//
// Both are additive (plan 037 §3.6), and both are the kind of addition
// that does NOT move `SESSION_PROTOCOL_VERSION` under the rule stated
// on that constant: an old client ignores an event name it does not
// know, and an old session never sees an op the client only sends to a
// newer one. Neither leaves a peer unable to refuse meaningfully, so
// the number stayed where it was.

/// Which client-directed effect a [`TabEffectEvent`] carries.
///
/// An open string, not a closed enum (#188, #364): a client must be
/// able to decode an envelope naming an effect it predates, and a
/// closed enum would turn "one more effect" into a decode error instead
/// of the inert no-op an unhandled effect should be. HS-2 ships
/// **bell** and **OSC 52 clipboard writes** only — every other
/// client-local OSC effect (pointer shape, today) stays dropped +
/// debug-logged in the tab task rather than added to this envelope —
/// but a future addition costs a new constant, not a protocol
/// generation. A client that receives a value it has no handler for
/// debug-logs and ignores it.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct TabEffect(pub String);

impl TabEffect {
    /// A BEL byte reached the tab's terminal outside any escape
    /// sequence. Carries no `data`.
    pub const BELL: &str = "bell";
    /// An OSC 52 clipboard write. `data` is the decoded payload,
    /// base64-encoded per the wire's bytes convention.
    pub const CLIPBOARD_WRITE: &str = "clipboard-write";

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for TabEffect {
    fn from(s: &str) -> Self {
        TabEffect(s.to_string())
    }
}

impl From<String> for TabEffect {
    fn from(s: String) -> Self {
        TabEffect(s)
    }
}

impl std::fmt::Display for TabEffect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which selection a [`TabEffect::CLIPBOARD_WRITE`] targets. Mirrors
/// `roost_osc::ClipboardTarget`: OSC 52's `c` selector (and the empty
/// default) is [`System`](Self::System), `p`/`s` is
/// [`Selection`](Self::Selection).
///
/// Stays closed: a two-value set with no growth pressure, unlike
/// [`TabEffect`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardEffectTarget {
    #[default]
    System,
    Selection,
}

/// `tab.effect` event data — one client-local effect a session's tab
/// produced, for the attached client to apply.
///
/// `data` is present only for [`TabEffect::CLIPBOARD_WRITE`], where it
/// carries the decoded clipboard text base64-encoded (standard
/// alphabet, like every other bytes field). The server caps it at
/// [`CLIPBOARD_EFFECT_MAX_BYTES`] decoded and drops anything larger, so
/// a client never has to bound it a second time. **The payload is user
/// data: never log it.**
///
/// `target` is present on clipboard writes too, so a primary-selection
/// write does not land on the system clipboard. Absent means
/// [`ClipboardEffectTarget::System`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabEffectEvent {
    #[serde(with = "string_int64")]
    #[schemars(with = "String")]
    pub tab_id: i64,
    pub effect: TabEffect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ClipboardEffectTarget>,
}

/// Decoded-size cap on a [`TabEffect::CLIPBOARD_WRITE`] payload. The
/// OSC 52 scanner already bounds a body at 1 MiB; this is the smaller,
/// policy bound on what a session will fan out to a client
/// (architecture §6's bounded-size rule). Oversized writes are dropped
/// and debug-logged by size, never by content.
pub const CLIPBOARD_EFFECT_MAX_BYTES: usize = 256 * 1024;

/// `workspace.durability_changed` event data — the session's ability to
/// write `state.json` changed (#481).
///
/// `error` is the write's message while it is failing and `null` the
/// moment one lands again; the field is always present, because "no
/// error" is the news half the time. Emitted on a change of value only,
/// so a session on a full disk says it once, not once per mutation.
///
/// Live-only: it rides the event stream and is never replayed. The
/// standing value is [`SessionIdentify::persist_error`], which is what a
/// client re-reads after a resync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DurabilityChangedEvent {
    pub error: Option<String>,
}

/// One full terminal palette, as the client's theme states it.
///
/// Colors ride as `#rrggbb` strings, the spelling `tab.dump_resolved`
/// already uses, so a theme is readable in a wire trace. `palette` is
/// exactly 256 entries — a short or long one is `invalid-param` rather
/// than a partially applied theme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OscColorsParams {
    pub foreground: String,
    pub background: String,
    pub cursor: String,
    pub palette: Vec<String>,
}

/// [`ops::SESSION_SET_THEME`] params: seed every tab's server terminal
/// with the attached client's palette.
///
/// Open to every same-UID connection, last writer wins. Applies to the
/// tabs that exist now **and** is remembered for tabs the session opens
/// later, so a client sends it once on connecting (before it dials its
/// first data connection) and again whenever its theme changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSetThemeParams {
    pub osc_colors: OscColorsParams,
}

/// [`ops::SESSION_SET_THEME`] result: how many live tabs were reseeded.
/// Zero is a success — a session with no tabs still records the theme
/// for the ones it opens next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionSetThemeResult {
    pub tabs: u32,
}

/// [`ops::SESSION_SET_AGENT_HOOKS`] params: raise the host's `agent-hooks`
/// key to (at least) the connected client's own allow-list.
///
/// Open to every same-UID connection, last writer... no — **widest
/// writer** wins, and that is the whole of plan 064 §3.3's contentious
/// half, pinned on the wire: a client may only ever *raise* the host's
/// own `agent-hooks` key in that machine's `config.conf`, never lower
/// it. There is no way to spell "off" or "narrow this" here — a client
/// whose own `agent-hooks` is `off`, or unanswered (`ask`), sends this
/// op **not at all**, because there is nothing for it to ask the host to
/// widen. `roostctl agent ensure`/`uninstall`, run by hand on the host
/// itself, are the only way to take entries back out.
///
/// The client sends it on **every** connect with its own `agent-hooks`
/// value, because the op is idempotent and a config change made since
/// the last connect has no other way to reach the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionSetAgentHooksParams {
    /// The agents the client's own `agent-hooks` key allows. Never
    /// empty, and no element blank — both are `invalid-param` refusals
    /// the server validates. A name the *host* does not recognise is
    /// not: it comes back in `skipped` with reason `"unknown"`, and the
    /// rest of the list is wired.
    pub agents: Vec<String>,
    /// Who is asking, for the host's state record and its log. Required:
    /// the record's `by` exists so two clients that disagree about
    /// `agent-hooks` are tellable apart, and a guessed value would be
    /// worse than none.
    pub client: String,
}

/// One agent an [`ops::SESSION_SET_AGENT_HOOKS`] or
/// [`ops::AGENT_SET_HOOKS`] run did not act on, and why.
///
/// `reason` is a free string for the client to show or log verbatim,
/// not a code to match on. Two reach a client: `"not allowed"` (the
/// machine's own consent did not name the agent) and `"unknown"` (the
/// answering binary has no adapter for the name the client sent, plan
/// 065 §3.1) — the two-mode-era `"skip-list"` spelling this field used
/// to carry is gone with the mode it named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentHooksSkipped {
    pub agent: String,
    pub reason: String,
}

impl AgentHooksSkipped {
    /// `names` as the `"unknown"` skips both ops answer a name the
    /// receiving binary has no adapter for with.
    ///
    /// Here rather than in either op, because the two are implemented in
    /// different crates (`roost-session` for the host, `roost-iced` for
    /// the local one) and a client that groups a reply by reason has
    /// only this string to group on.
    pub fn unknown(names: &[String]) -> Vec<AgentHooksSkipped> {
        names
            .iter()
            .map(|name| AgentHooksSkipped {
                agent: name.clone(),
                reason: "unknown".to_string(),
            })
            .collect()
    }
}

/// One agent the host tried and failed to wire. Reported, never
/// swallowed — and never fatal to the connection that asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentHooksFailed {
    pub agent: String,
    pub error: String,
}

/// What one agent-hooks install did to one machine's files — the shape
/// [`ops::SESSION_SET_AGENT_HOOKS`] answers with directly, and
/// [`AgentSetHooksResult::local`] carries for the same machine's own
/// `agent.set_hooks` (the name says both: an outcome of an install, not
/// a particular op's reply).
///
/// `wired` is the **toast list** — the agents this host has wired and
/// never announced to any client — not merely the ones this call
/// happened to write. That is what keeps the sentence "Roost wired agent
/// hooks on ‹host›" at most once per agent per host: the session flips
/// the record's `noticed` for exactly what it reports here, so the next
/// client to connect hears nothing (plan 046 §3.3).
///
/// `removed` is always empty from [`ops::SESSION_SET_AGENT_HOOKS`]: a
/// raise only ever widens, so there is nothing for that op to take out.
/// The field stays on the shared shape because `agent.set_hooks` (an
/// explicit local `set_hooks`, not a raise) can still populate it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentHooksOutcome {
    pub wired: Vec<String>,
    pub refreshed: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<AgentHooksSkipped>,
    pub errors: Vec<AgentHooksFailed>,
}

/// [`ops::AGENT_SET_HOOKS`]'s `agents`: the client's new `agent-hooks`
/// value, spelled the way `config.conf` itself would — either an
/// explicit allow-list or the literal word `off`.
///
/// A hand-rolled `(De)serialize` rather than a two-variant
/// `#[serde(untagged)]` enum: untagged would decode *any* JSON string
/// into the "off" shape (a typo like `"ofF"` or a stray `"none"` would
/// silently become `Off` instead of failing to parse), where this field
/// means exactly one string. A list, of any length including empty, is
/// always the list shape — `[]` is a value this type carries; whether it
/// is a valid one is the server's call (`invalid-param`), not the wire
/// format's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSetHooksAgents {
    List(Vec<String>),
    Off,
}

impl Serialize for AgentSetHooksAgents {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self {
            AgentSetHooksAgents::List(agents) => agents.serialize(ser),
            AgentSetHooksAgents::Off => ser.serialize_str("off"),
        }
    }
}

impl<'de> Deserialize<'de> for AgentSetHooksAgents {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            List(Vec<String>),
            Str(String),
        }
        match Raw::deserialize(de)? {
            Raw::List(agents) => Ok(AgentSetHooksAgents::List(agents)),
            Raw::Str(word) if word == "off" => Ok(AgentSetHooksAgents::Off),
            Raw::Str(other) => Err(serde::de::Error::custom(format!(
                "agents must be a list of agent names or \"off\", not {other:?}"
            ))),
        }
    }
}

impl JsonSchema for AgentSetHooksAgents {
    fn schema_name() -> Cow<'static, str> {
        "AgentSetHooksAgents".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                {"const": "off"},
                {"type": "array", "items": {"type": "string"}},
            ]
        })
    }
}

/// [`ops::AGENT_SET_HOOKS`] params: set *this* client's own `agent-hooks`
/// key — the UI-socket twin of [`SessionSetAgentHooksParams`], for the
/// machine the UI is running on rather than a connected host.
///
/// Unlike the session op this one can lower as well as raise: it is the
/// wire path behind the consent dialog and `roostctl agent set`, both of
/// which the user drives directly on their own machine, where
/// [`SessionSetAgentHooksParams`]'s raise-only rule exists only because
/// nobody is at the far end's keyboard to ask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentSetHooksParams {
    pub agents: AgentSetHooksAgents,
}

/// One connected host's answer to the [`ops::AGENT_SET_HOOKS`] raise
/// this UI pushed on to it, or why it could not be asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AgentSetHooksHostOutcome {
    Result {
        host: String,
        result: AgentHooksOutcome,
    },
    Error {
        host: String,
        error: String,
    },
}

/// [`ops::AGENT_SET_HOOKS`] result: what changed on this machine, and
/// what every connected non-localhost host reported back once its own
/// `agent-hooks` key was raised to match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentSetHooksResult {
    /// Where this machine's `agent-hooks` key now lives, for the
    /// confirmation surface to name.
    pub config_path: String,
    pub local: AgentHooksOutcome,
    /// One entry per connected non-localhost host, in stable connection
    /// order.
    pub hosts: Vec<AgentSetHooksHostOutcome>,
}

// ============================================================================
// Files across a host boundary (plan 047)
// ============================================================================
//
// Two ops, one gesture. [`ops::TAB_SEND_FILE`] is what every surface
// drives — a drop, a clipboard image paste, `roostctl tab send-file` —
// and it is served by the **UI** socket, which owns the files and the
// tab. [`ops::SESSION_PUT_FILE`] is the leg underneath it: one file,
// one frame, from that client to the **session** socket, answering with
// the host path the client then pastes.

/// Raw-byte cap on one [`ops::SESSION_PUT_FILE`] upload, shared by the
/// client's preflight and the server's check so the two cannot
/// disagree about which file is too big.
///
/// 10 MiB base64-encodes to ~13.4 MiB, which still fits a 16 MiB frame
/// with the envelope around it — that headroom is why the op needs no
/// chunking. The engine checks the *encoded* length before it decodes
/// (the frame already exists by then; what the early check spares is
/// the decoded `Vec<u8>`) and the decoded length again afterwards.
pub const MAX_PUT_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// [`ops::SESSION_PUT_FILE`] params: one file's bytes, for the session
/// to land somewhere its own shells can read.
///
/// `name` is the **client's** basename and is validated identically by
/// both ends: 1–128 bytes of `[A-Za-z0-9._-]`, not `.` or `..`, not
/// starting with `-`. Anything else is `invalid-param` — never repaired
/// and never escaped, because the path this op returns has to be
/// pasteable **bare**, which is the one spelling every agent unquotes
/// the same way. `data` is over [`MAX_PUT_FILE_BYTES`] → `too-large`.
///
/// Open to every same-UID connection — each one's uploads land in their
/// own private directory — and in the session's mutating set: a
/// `session.stop` racing an upload waits for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionPutFileParams {
    pub name: String,
    /// Raw bytes encoded as base64. See `bytes_base64`.
    #[serde(with = "bytes_base64")]
    #[schemars(with = "String")]
    pub data: Vec<u8>,
}

/// [`ops::SESSION_PUT_FILE`] result: where the file landed, and how
/// much of it did.
///
/// `path` is absolute, matches `^/[A-Za-z0-9._/-]+$`, and its final
/// component is exactly the `name` that was sent — the session
/// guarantees all three (falling back to a `/tmp` root when the cache
/// path it resolved is not in that grammar), and the client re-checks
/// all three plus `bytes` before pasting. A malformed or hostile reply
/// must never become typed input.
///
/// The path stays valid until the session stops cleanly or starts
/// again: nothing evicts it, because it may sit unsubmitted in an
/// agent's composer for an hour. A store with no room answers
/// `store-full` and deletes nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionPutFileResult {
    pub path: String,
    pub bytes: u64,
}

/// [`ops::TAB_SEND_FILE`] params: send these files to this tab.
///
/// `tab` takes the same spelling [`TabFocusParams`] does — a bare
/// engine id, or `h<host>.<id>` for a connected host's tab. It is a
/// plain string here because an unresolvable ref is answered
/// `not-found` by the handler that resolves it, not as a decode
/// failure.
///
/// `paths` must be non-empty and every entry **absolute** (relative →
/// `invalid-param`); duplicates are dropped first-seen. They are read
/// in the **UI process's** filesystem namespace. That is not a new
/// security boundary: the socket is same-uid 0700, and `tab.write` /
/// `tab.open` already let the same caller type or run anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TabSendFileParams {
    pub tab: String,
    pub paths: Vec<String>,
}

/// [`ops::TAB_SEND_FILE`] result: what was pasted, what crossed the
/// boundary, and what did not.
///
/// The reply is sent when the paste has been **queued** client-side —
/// what `tab.capture_pty_input` sees. Not host receipt, and not agent
/// attachment: the data plane has no acknowledgement.
///
/// `uploads` is empty for a local tab, where `pasted` is the escaped
/// local path and nothing crossed a boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TabSendFileResult {
    pub pasted: String,
    pub uploads: Vec<SentFile>,
    pub skipped: Vec<SkippedFile>,
}

/// One file that crossed to the host: where it came from, the basename
/// it kept, where it landed, and its size.
///
/// `name` survives the crossing because the agents show it in their
/// chips — `design.pdf` stays `design.pdf`, and the random directory
/// above it is what keeps two drops of one name from colliding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SentFile {
    pub source: String,
    pub name: String,
    pub path: String,
    pub bytes: u64,
}

/// One path [`ops::TAB_SEND_FILE`] did not send, and why.
///
/// `reason` is one of the stable strings `directory`, `missing`,
/// `unreadable`, `not-regular`, `over-cap` — the planner's `SkipReason`
/// serialized. A `String` rather than an enum for the same reason
/// [`AgentHooksSkipped::reason`] is one: a result a client cannot
/// decode at all is worse than one carrying a reason it has no name
/// for, and the planner that mints these lives a crate away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
}

// ============================================================================
// Operation name constants — used by client + server dispatcher
// ============================================================================

pub mod ops {
    pub const IDENTIFY: &str = "identify";
    pub const TAB_OPEN: &str = "tab.open";
    pub const TAB_CLOSE: &str = "tab.close";
    pub const TAB_LIST: &str = "tab.list";
    pub const TAB_WRITE: &str = "tab.write";
    pub const TAB_RESIZE: &str = "tab.resize";
    pub const TAB_DUMP: &str = "tab.dump";
    pub const PROJECT_CREATE: &str = "project.create";
    pub const PROJECT_ENSURE: &str = "project.ensure";
    pub const PROJECT_RENAME: &str = "project.rename";
    pub const PROJECT_DELETE: &str = "project.delete";
    pub const TAB_REORDER: &str = "tab.reorder";
    pub const PROJECT_REORDER: &str = "project.reorder";
    pub const TAB_FOCUS: &str = "tab.focus";
    pub const TAB_SET_TITLE: &str = "tab.set_title";
    pub const TAB_SET_STATE: &str = "tab.set_state";
    pub const TAB_CLEAR_NOTIFICATION: &str = "tab.clear_notification";
    pub const TAB_SET_HOOK_ACTIVE: &str = "tab.set_hook_active";
    /// The single op every agent adapter writes through: ownership
    /// claim/preserve/release + lifecycle + attention, applied under
    /// session scoping. Params + state machine live in
    /// [`crate::agent`].
    pub const TAB_AGENT_REPORT: &str = "tab.agent_report";
    /// Send local files to a tab: upload them if the tab lives on a
    /// host, then paste the resulting path(s). The one op every
    /// surface routes a drop or an image paste through — the native
    /// drop handler calls the same function this does, so a drop *is*
    /// this op minus the window event. Served by the UI socket,
    /// ungated; answers once the paste is queued.
    pub const TAB_SEND_FILE: &str = "tab.send_file";
    pub const NOTIFICATION_CREATE: &str = "notification.create";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    /// Host-session handshake: version + identity + what the session can
    /// encode an attach payload as. Served only by a socket that carries
    /// session info; a UI socket answers `unknown-op`, which is how a
    /// client tells the two apart.
    pub const SESSION_IDENTIFY: &str = "session.identify";
    /// Stop the host session: refuse further mutations, flush the
    /// workspace, tear every PTY down, reply with the reap report, and
    /// only then run the process-level shutdown tail.
    pub const SESSION_STOP: &str = "session.stop";
    /// Seed every tab's server terminal with the attached client's
    /// theme palette, and remember it for the tabs opened next.
    /// Last-writer-wins between concurrent clients.
    pub const SESSION_SET_THEME: &str = "session.set_theme";
    /// Bring the host's agent hook entries in line with the connected
    /// client's `agent-hooks` configuration — wiring them, refreshing
    /// them, or taking them back out. Served only by a session that was
    /// built with an install callback: the engine decodes it,
    /// `roost-session` does the work.
    pub const SESSION_SET_AGENT_HOOKS: &str = "session.set_agent_hooks";
    /// Take one file's bytes and land them somewhere the session's own
    /// shells can read, answering with a paste-safe absolute host path.
    /// Mutating; a session built without a file store answers
    /// `not-supported`, and a UI socket `unknown-op` like every other
    /// session op. The leg underneath [`TAB_SEND_FILE`].
    pub const SESSION_PUT_FILE: &str = "session.put_file";
    /// Name the client on this control connection (`client_id`, `label`)
    /// and learn whether the connection came through a bridge. Only as
    /// the connection's first request; session-only.
    pub const CLIENT_HELLO: &str = "client.hello";
    /// Make the caller's client the size owner of a tab it is attached
    /// to — its newest attachment's grid applies. On a session the
    /// connection must have said [`CLIENT_HELLO`]; on a UI socket the UI
    /// asks its tab's session for its own client and answers with the
    /// session's reply.
    pub const TAB_TAKE_SIZE: &str = "tab.take_size";
    /// Give up the caller's client's size ownership of a tab: it is
    /// handed on at once, never back to that client. A no-op when the
    /// client does not own it. Session-only; needs [`CLIENT_HELLO`].
    pub const TAB_RELEASE_SIZE: &str = "tab.release_size";
    /// Test-only (`ROOST_TEST_MODE=1`): the tab's next server-terminal
    /// resize fails before it changes anything. Session-only.
    pub const TAB_FAIL_NEXT_RESIZE: &str = "tab.fail_next_resize";
    /// Test-only (`ROOST_TEST_MODE=1`): close the tab's data connections
    /// from the server side with no `DETACH` — what a network drop looks
    /// like. Session-only.
    pub const TAB_DROP_DATA_CONNS: &str = "tab.drop_data_conns";
    /// Raise + focus the running UI window. Sent by a second launch
    /// that loses the single-instance flock; takes no params (#6).
    pub const APP_ACTIVATE: &str = "app.activate";
    /// Render the running UI's whole window (sidebar + tabs + active
    /// terminal) to a PNG, in-process. Returns the bytes base64-encoded
    /// so an agent can `see` the live UI without OS screen capture.
    pub const SCREENSHOT: &str = "app.screenshot";
    /// Logical (point) measurements of the running UI's window + sidebar.
    /// Used by the sidebar-holds-width regression tests; always available
    /// (no test-mode gate — it's read-only).
    pub const WINDOW_METRICS: &str = "app.window_metrics";
    /// The sidebar's last-rendered agent rows, per project, plus the
    /// agents-visible toggle. Read-only, ungated: it reads the same
    /// per-project cache the sidebar paints from, so a missed refresh
    /// is a wire-visible test failure rather than an invisible one
    /// (plan 007 §3.8).
    pub const SIDEBAR_DUMP: &str = "app.sidebar_dump";
    /// Read the running UI's render-path counters (refresh + draw call
    /// counts, elapsed nanos, rows/cells walked, `fill_text` calls),
    /// optionally zeroing them after the read. Ungated for the same
    /// reason as `tab.dump_resolved`: reading counters mutates nothing
    /// a user can see. The draw-side numbers only exist in a running
    /// app — `TerminalWidget::draw` needs a live renderer, which unit
    /// tests can't construct — so this op is the only way to measure
    /// the real draw path.
    pub const APP_RENDER_STATS: &str = "app.render_stats";

    /// Command-palette overlay: open a root frame, read the current
    /// frame's rows, set the filter, activate a row (same dispatch as its
    /// keybind), and dismiss. Each replies with the resulting palette
    /// state. UI-only — routed through the UI seam, not the workspace.
    pub const PALETTE_OPEN: &str = "palette.open";
    pub const PALETTE_STATE: &str = "palette.state";
    pub const PALETTE_QUERY: &str = "palette.query";
    pub const PALETTE_ACTIVATE: &str = "palette.activate";
    pub const PALETTE_DISMISS: &str = "palette.dismiss";
    /// Open the palette on a caller-supplied list and block until the
    /// user picks a row or dismisses. The programmatic twin of the
    /// command palette: a script or a Roost provider hands Roost the
    /// rows and gets back the chosen id. UI-only — routed through the
    /// UI seam, not the workspace.
    pub const PALETTE_PRESENT: &str = "palette.present";

    /// Selection + clipboard test ops — drive selection state and
    /// read/seed the host clipboard end-to-end. See module docs above
    /// the corresponding param structs for the contract.
    pub const SELECTION_SET: &str = "selection.set";
    pub const SELECTION_CLEAR: &str = "selection.clear";
    pub const SELECTION_DUMP: &str = "selection.dump";
    pub const CLIPBOARD_DUMP: &str = "clipboard.dump";
    pub const CLIPBOARD_WRITE: &str = "clipboard.write";
    /// Test-only: copied files onto the system clipboard, for the paste
    /// tests (plan 073 D2). Gated by `ROOST_TEST_MODE=1`; the iced UI
    /// only.
    pub const CLIPBOARD_WRITE_FILES: &str = "clipboard.write_files";

    /// Test-only PTY drain ops — drive bytes through the OSC scanner,
    /// libghostty, and the input-reply path. Gated behind
    /// `ROOST_TEST_MODE=1` (set in CI for the iced and mac E2E lanes)
    /// because injecting arbitrary PTY output and observing keystroke
    /// bytes is something only a test harness should do.
    pub const TAB_FEED_PTY_BYTES: &str = "tab.feed_pty_bytes";
    pub const TAB_CAPTURE_PTY_INPUT: &str = "tab.capture_pty_input";
    /// Test-only IME driver. Same gate as `tab.feed_pty_bytes`; drives
    /// the production `ime_preedit` / `ime_commit` /
    /// `ime_session_boundary` path so the e2e suite can pin composed
    /// text (CJK, emoji, accents) without a real input method.
    pub const TAB_FEED_IME: &str = "tab.feed_ime";
    /// Programmatically resize the running UI's window. Gated for the
    /// same reason as the PTY drain ops: harness-only driver for the
    /// sidebar layout regression suite (`tools/roosttest`); a real user
    /// resizes the window themselves.
    pub const WINDOW_RESIZE: &str = "window.resize";
    /// Programmatically set the projects sidebar's width. Gated for the
    /// same reason as `window.resize`: harness-only driver for the
    /// sidebar resize e2e (`tools/roosttest`); a real user drags the
    /// seam. The width is clamped by the workspace, not by the wire.
    pub const SIDEBAR_SET_WIDTH: &str = "sidebar.set_width";
    /// Programmatically set the sidebar's Agents panel share. Gated like
    /// `sidebar.set_width`, for the same reason: a real user drags the
    /// divider. The fraction is clamped by the workspace, not by the wire.
    pub const SIDEBAR_SET_AGENTS_FRACTION: &str = "sidebar.set_agents_fraction";
    /// Ungated companion: a richer read of the same render state
    /// `tab.dump` already exposes. Pins the resolver call site
    /// (theme bold-color → `resolve_cell_colors`) end-to-end.
    pub const TAB_DUMP_RESOLVED: &str = "tab.dump_resolved";
    /// A tab's terminal memory, from libghostty (plan 082 D6). Ungated:
    /// a read, served by a session from its own terminal and by the iced
    /// UI.
    pub const TAB_MEMORY_USAGE: &str = "tab.memory_usage";
    /// Test-only word/line selection driver. Same gate as
    /// `tab.feed_pty_bytes`; runs the production `handle_click_count`
    /// dispatch on both UIs so the e2e suite can pin word/line
    /// expansion without synthetic mouse events.
    pub const TAB_EXPAND_SELECTION_AT: &str = "tab.expand_selection_at";
    /// Test-only synthetic mouse event. Drives the same
    /// `routeMouseEvent` helper a real NSEvent / GestureClick uses,
    /// so the e2e suite can pin button-event and motion encoding
    /// without a window manager. Gated by `ROOST_TEST_MODE=1`.
    pub const TAB_DISPATCH_MOUSE_EVENT: &str = "tab.dispatch_mouse_event";
    /// Test-only focus-state driver. Drives the same route a real
    /// window focus change takes — the window-opened pass and then the
    /// focus-tracking emit — so the e2e suite can pin mode 1004
    /// `\x1b[I` / `\x1b[O`, and the once-per-process latches that hang
    /// off a focus change, without taking real OS focus from the test
    /// runner. Gated by `ROOST_TEST_MODE=1`.
    pub const APP_SET_WINDOW_FOCUS: &str = "app.set_window_focus";
    /// Ungated read of the active tab's current W3C cursor name —
    /// the latest OSC 22 payload, or `"default"` if none has landed.
    /// Used by the e2e suite to assert OSC 22 actually applied.
    pub const APP_CURSOR_SHAPE: &str = "app.cursor_shape";
    /// Ungated read of whether the active tab's terminal owns the UI's
    /// logical keyboard route. This is independent of native toplevel or
    /// compositor focus and becomes false while an in-app overlay owns input.
    pub const APP_ACTIVE_TERMINAL_FOCUSED: &str = "app.active_terminal_focused";

    /// Test-only read of the macOS Dock tile's badge label. Same gate
    /// as `tab.feed_pty_bytes`; the e2e suite drives a notification and
    /// asserts the badge AppKit actually holds, which no unit test can
    /// observe. macOS iced only — every other UI answers
    /// `not-implemented`.
    pub const APP_DOCK_BADGE: &str = "app.dock_badge";

    /// `app.selected_tab_id` — the active project's on-screen selected
    /// tab id (UI truth), for asserting the core and the displayed tab
    /// agree. Implemented by the Rust UI adapters; read-only, not gated.
    pub const APP_SELECTED_TAB_ID: &str = "app.selected_tab_id";

    /// Test-only read of the macOS iced UI's live native menu bar —
    /// walks `NSApp.mainMenu` (not the keybind table), so the e2e suite
    /// can prove table↔menu agreement. Same gate as `app.dock_badge`;
    /// macOS iced only.
    pub const APP_MENU_DUMP: &str = "app.menu_dump";
    /// Test-only dispatch into the live native menu bar by title path
    /// (e.g. `["File", "New Tab"]`), through the same
    /// `performActionForItemAtIndex:` a real click takes. Same gate and
    /// platform restriction as `app.menu_dump`.
    pub const APP_MENU_ACTIVATE: &str = "app.menu_activate";

    /// Test-only read of the macOS iced UI's Sparkle updater state —
    /// whether the framework loaded, whether the updater started, and
    /// the outcome of the last completed check. Same gate and platform
    /// restriction as `app.menu_dump`.
    pub const APP_UPDATE_STATUS: &str = "app.update_status";
    /// Test-only non-interactive update check (`checkForUpdateInformation`
    /// — no UI, no download). Results are read back through
    /// `app.update_status`. Same gate and platform restriction.
    pub const APP_UPDATE_CHECK: &str = "app.update_check";

    /// Test-only read of the macOS iced UI's `UNUserNotificationCenter`
    /// backend state — whether the delegate installed and the user's
    /// authorization answer. Same gate and platform restriction as
    /// `app.menu_dump`.
    pub const APP_NOTIFICATION_STATUS: &str = "app.notification_status";

    /// Test-only click on a tab's desktop banner, with or without the
    /// server's activation token, and the read of what the window raise
    /// it asked for came to (#351). Same gate as `tab.feed_pty_bytes`,
    /// on every platform.
    pub const APP_NOTIFICATION_ACTIVATE: &str = "app.notification_activate";
    pub const APP_LAST_ACTIVATION: &str = "app.last_activation";

    /// Test-only read of the host modal on screen — which one, what it
    /// says, and what its buttons are labelled. Same gate as
    /// `tab.feed_pty_bytes`. It exists so the IPC-only pytest harness
    /// can assert the ssh bootstrap's consent copy (plan 039 §3.5);
    /// it is not a production surface and `roostctl` has no verb for it.
    pub const APP_DIALOG_DUMP: &str = "app.dialog_dump";
    /// Test-only press of the visible host modal's primary button, or a
    /// dismiss — the same two routes a click and Enter/Escape take.
    /// Same gate and the same "test seam, not a surface" rule as
    /// `app.dialog_dump`.
    pub const APP_DIALOG_ANSWER: &str = "app.dialog_answer";

    /// Test-only dispatch of a named keybind-table action through the
    /// production dispatcher. Same gate and "test seam, not a surface"
    /// rule as `app.dialog_dump` — it exists because the paste
    /// accelerator (issue #376's regression) has no other IPC seam.
    pub const APP_KEYBIND_DISPATCH: &str = "app.keybind_dispatch";

    /// What the window is telling the user: the terminal area's notice
    /// and the bottom-right line, as rendered strings (plan 072 §D7b).
    /// Read-only, ungated, like `app.sidebar_dump`.
    pub const APP_NOTICE_DUMP: &str = "app.notice_dump";
    /// Test-only press of an action on the terminal notice
    /// `app.notice_dump` returned, named by its kind, subject and
    /// generation. Same gate and the same "test seam, not a surface"
    /// rule as `app.dialog_answer`.
    pub const APP_NOTICE_ANSWER: &str = "app.notice_answer";

    /// Test-only key press into the window, through the same handler a
    /// real one reaches (plan 072 §D2). Same gate and the same "test
    /// seam, not a surface" rule as `app.dialog_answer`.
    pub const APP_KEY_EVENT: &str = "app.key_event";

    /// Test-only read of Secure Keyboard Entry's state (plan 074 §D3):
    /// the owner's inputs, what they ask for, what it holds and whether
    /// the lock is drawn. Same gate as `app.dialog_answer`; the iced UI
    /// answers on every OS, all `false` off macOS.
    pub const APP_SECURE_INPUT: &str = "app.secure_input";

    /// Read, make or remove the `roostctl` link in `/usr/local/bin` or
    /// `~/.local/bin` (#261) — the first op that writes outside Roost's
    /// own directories, and only that one symlink.
    pub const APP_CLI_LINK: &str = "app.cli_link";

    /// Test-only reads and presses of a row's right-click menu (plan 073
    /// D9): list it, run one item through the dispatcher a click
    /// reaches, or show it on screen. Same gate and the same "test seam,
    /// not a surface" rule as `app.dialog_answer`.
    pub const APP_CONTEXT_MENU_DUMP: &str = "app.context_menu_dump";
    pub const APP_CONTEXT_MENU_ACTIVATE: &str = "app.context_menu_activate";
    pub const APP_CONTEXT_MENU_OPEN: &str = "app.context_menu_open";

    /// Set *this* machine's own `agent-hooks` key — the consent
    /// dialog's Apply and `roostctl agent set`'s wire path — and raise
    /// every connected non-localhost host to at least the same
    /// allow-list. Served by the UI socket; a session socket answers
    /// `unknown-op`, same as any other UI-only op (plan 064 §3.4). No
    /// server implementation ships until plan 064 C6 (iced) and C8
    /// (Mac); until then a UI answers whatever its `unknown op` shape
    /// is.
    pub const AGENT_SET_HOOKS: &str = "agent.set_hooks";

    pub const EVENT_TAB_OPENED: &str = "tab.opened";
    pub const EVENT_TAB_CLOSED: &str = "tab.closed";
    pub const EVENT_TAB_STATE_CHANGED: &str = "tab.state_changed";
    pub const EVENT_TAB_TITLE_CHANGED: &str = "tab.title_changed";
    pub const EVENT_TAB_CWD_CHANGED: &str = "tab.cwd_changed";
    pub const EVENT_TAB_NOTIFICATION: &str = "tab.notification";
    pub const EVENT_PROJECT_CREATED: &str = "project.created";
    pub const EVENT_PROJECT_RENAMED: &str = "project.renamed";
    pub const EVENT_PROJECT_DELETED: &str = "project.deleted";
    pub const EVENT_ACTIVE_CHANGED: &str = "active.changed";
    pub const EVENT_HOOK_ACTIVE_CHANGED: &str = "hook_active.changed";
    /// A tab's PTY entered or left a password prompt
    /// ([`crate::messages::Tab::password_input`]). A new name inside the
    /// existing batch, so no protocol bump: an older client skips it.
    pub const EVENT_TAB_PASSWORD_INPUT: &str = "tab.password_input";
    pub const EVENT_NOTIFICATION_FIRED: &str = "notification.fired";
    pub const EVENT_AGENT_REPORT_CHANGED: &str = "agent_report.changed";
    /// Plural subjects: the event names the *set* that was reordered,
    /// not a member of it. `tabs.reordered` carries the project whose
    /// tabs moved plus the full post-reorder order.
    pub const EVENT_TABS_REORDERED: &str = "tabs.reordered";
    pub const EVENT_PROJECTS_REORDERED: &str = "projects.reordered";
    /// One client-local effect a session tab produced — bell, or an
    /// OSC 52 clipboard write. A session has no view of its own, so
    /// these only mean anything to an attached client;
    /// [`crate::messages::TabEffectEvent`] is the payload.
    pub const EVENT_TAB_EFFECT: &str = "tab.effect";
    /// A session tab's grid or size owner changed —
    /// [`crate::messages::TabResizedEvent`]. Live-only: a window drag
    /// would otherwise fill the replay ring, and an attached client
    /// recovers the same state from its handshake reply and `GRID`.
    pub const EVENT_TAB_RESIZED: &str = "tab.resized";
    /// The session could not write `state.json`, or can again (#481).
    /// Carried on the session event stream only — a UI socket serves no
    /// subscription, and the in-process UI reads the same change off its
    /// own workspace. [`crate::messages::DurabilityChangedEvent`] is the
    /// payload.
    pub const EVENT_WORKSPACE_DURABILITY_CHANGED: &str = "workspace.durability_changed";

    /// Client-side saved-host registry and its connections
    /// (host-sessions HS-2, plan 037 §3.5). Every palette host verb has
    /// its equivalent here, so the UI, `roostctl` and future Lua all
    /// drive one path.
    pub const HOST_ADD: &str = "host.add";
    pub const HOST_REMOVE: &str = "host.remove";
    pub const HOST_LIST: &str = "host.list";
    /// Start a connection to a saved host — the palette's
    /// `Connect Host: <label>` and the sidebar's ↻ Reconnect. It
    /// reconnects whatever the host's current state, and may start a
    /// localhost session that is not running.
    pub const HOST_CONNECT: &str = "host.connect";
    /// Drop a saved host's connection. Never Stop: the session keeps
    /// running and its shells with it (roadmap D8).
    pub const HOST_DISCONNECT: &str = "host.disconnect";
    /// Read every saved host's connection state — the read-side twin of
    /// [`HOST_CONNECT`]'s reply, and the surface a harness asserts
    /// through instead of scraping the log (plan 042 §3.1).
    pub const HOST_STATUS: &str = "host.status";
    /// Install this client's `roost-session` on an ssh host without
    /// restarting it (plan 076 D7). Answers at once; the outcome shows
    /// in `host.status.update.action`.
    pub const HOST_UPDATE: &str = "host.update";
    /// Restart a host's session onto the newest usable build (plan 076
    /// D4, D8). Answers at once, like [`HOST_UPDATE`].
    pub const HOST_RESTART: &str = "host.restart";
    /// Test-only (`ROOST_TEST_MODE=1`): the size-ownership actions this
    /// window took for one host tab, in order, plus what the background
    /// resize wave did with it.
    pub const HOST_SIZE_TRACE: &str = "host.size_trace";
}

// ============================================================================
// String-wrapped int64
// ============================================================================
//
// JSON numbers lose precision past 2^53; the proto schema used int64
// for tab/project ids. Encode as string on the wire.

pub mod string_int64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &i64, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<i64, D::Error> {
        parse(&String::deserialize(de)?)
    }

    pub(super) fn parse<E: serde::de::Error>(raw: &str) -> Result<i64, E> {
        raw.parse::<i64>()
            .map_err(|_| E::custom(format!("invalid int64 string: {raw}")))
    }
}

/// [`string_int64`] for an optional id: `None` is `null` (or, with
/// `skip_serializing_if`, an absent key), and a bare JSON number is
/// refused exactly as the required form refuses one.
pub mod opt_string_int64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<i64>, ser: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(id) => super::string_int64::serialize(id, ser),
            None => ser.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<i64>, D::Error> {
        Option::<String>::deserialize(de)?
            .map(|raw| super::string_int64::parse(&raw))
            .transpose()
    }
}

// ============================================================================
// Wire tab reference — bare id or host-qualified spelling
// ============================================================================

/// A wire-facing tab reference: the bare string-wrapped engine id every
/// existing caller sends (`"5"`), or the host-qualified `h<host>.<id>`
/// spelling the UI's keyed maps use (`"h3.7"`) — host-sessions plan 037
/// §3.4. The UI socket's dump/capture ops accept both, resolving the
/// qualified form to the client-side terminal of an attached host tab;
/// a session socket (whose ids are one bare id-space by design) narrows
/// with [`Self::local`] and answers `invalid-param` for a qualified ref.
///
/// The parser is canonical, mirroring `roost-ui-model`'s
/// `TabKey::from_wire`: `from(s)` round-trips to exactly `s`, so `h0.7`
/// (local is always bare), `+7`, and leading zeros are rejected rather
/// than normalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireTabRef {
    Local(i64),
    Host { host: u32, tab: i64 },
}

/// `Local(0)` — the same "no tab named" a defaulted string-wrapped id
/// decoded to before this type existed.
impl Default for WireTabRef {
    fn default() -> Self {
        Self::Local(0)
    }
}

impl WireTabRef {
    /// The bare engine id, or `None` for a host-qualified ref — the
    /// narrowing every host-unaware consumer applies.
    pub fn local(self) -> Option<i64> {
        match self {
            Self::Local(tab) => Some(tab),
            Self::Host { .. } => None,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let parsed = match text.strip_prefix('h') {
            Some(qualified) => {
                let (host, tab) = qualified.split_once('.')?;
                Self::Host {
                    host: host.parse().ok()?,
                    tab: tab.parse().ok()?,
                }
            }
            None => Self::Local(text.parse().ok()?),
        };
        if let Self::Host { host: 0, .. } = parsed {
            return None;
        }
        (parsed.to_string() == text).then_some(parsed)
    }
}

impl fmt::Display for WireTabRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(tab) => write!(f, "{tab}"),
            Self::Host { host, tab } => write!(f, "h{host}.{tab}"),
        }
    }
}

impl Serialize for WireTabRef {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for WireTabRef {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(de)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid tab reference: {raw}")))
    }
}

/// The grammar [`WireTabRef::parse`] and [`WireProjectRef::parse`] both
/// accept, as a JSON Schema `pattern`: canonical integers only (no `+`,
/// no leading zero, no `-0`), a non-zero host, and, because the ids are
/// `i64`, a negative id. Only the `i64`/`u32` ranges escape it.
const WIRE_REF_PATTERN: &str = r"^(0|-?[1-9][0-9]*|h[1-9][0-9]*\.(0|-?[1-9][0-9]*))$";

impl JsonSchema for WireTabRef {
    fn schema_name() -> Cow<'static, str> {
        "WireTabRef".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "pattern": WIRE_REF_PATTERN})
    }
}

/// [`WireTabRef`]'s project twin: the bare string-wrapped engine id
/// (`"4"`) or the host-qualified `h<host>.<id>` spelling (`"h3.4"`) —
/// plan 044 §3.1 d6, which gave the reorder ops their host form.
///
/// Everything the tab twin says applies here, including the canonical
/// parser: `parse(s)?.to_string() == s`, so `h0.4` (the local instance
/// is always bare), `+4` and leading zeros are rejected rather than
/// normalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireProjectRef {
    Local(i64),
    Host { host: u32, project: i64 },
}

/// `Local(0)` — the same "no project named" a defaulted string-wrapped
/// id decoded to before this type existed.
impl Default for WireProjectRef {
    fn default() -> Self {
        Self::Local(0)
    }
}

impl WireProjectRef {
    /// The bare engine id, or `None` for a host-qualified ref — the
    /// narrowing every host-unaware consumer applies.
    pub fn local(self) -> Option<i64> {
        match self {
            Self::Local(project) => Some(project),
            Self::Host { .. } => None,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let parsed = match text.strip_prefix('h') {
            Some(qualified) => {
                let (host, project) = qualified.split_once('.')?;
                Self::Host {
                    host: host.parse().ok()?,
                    project: project.parse().ok()?,
                }
            }
            None => Self::Local(text.parse().ok()?),
        };
        if let Self::Host { host: 0, .. } = parsed {
            return None;
        }
        (parsed.to_string() == text).then_some(parsed)
    }
}

impl fmt::Display for WireProjectRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(project) => write!(f, "{project}"),
            Self::Host { host, project } => write!(f, "h{host}.{project}"),
        }
    }
}

impl Serialize for WireProjectRef {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for WireProjectRef {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(de)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid project reference: {raw}")))
    }
}

impl JsonSchema for WireProjectRef {
    fn schema_name() -> Cow<'static, str> {
        "WireProjectRef".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "pattern": WIRE_REF_PATTERN})
    }
}

pub mod vec_string_int64 {
    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(values: &[i64], ser: S) -> Result<S::Ok, S::Error> {
        let mut seq = ser.serialize_seq(Some(values.len()))?;
        for v in values {
            seq.serialize_element(&v.to_string())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<i64>, D::Error> {
        Vec::<String>::deserialize(de)?
            .iter()
            .map(|raw| super::string_int64::parse(raw))
            .collect()
    }
}

// ============================================================================
// Bytes-as-base64
// ============================================================================
//
// Standard alphabet, no padding stripping. Binary-clean per the
// `tests/binary_fidelity.rs` roundtrip suite.

pub mod bytes_base64 {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &[u8], ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(&STANDARD.encode(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<u8>, D::Error> {
        let raw = String::deserialize(de)?;
        STANDARD
            .decode(raw.as_bytes())
            .map_err(|e| serde::de::Error::custom(format!("invalid base64: {e}")))
    }

    /// The same encoding, for a field that carries its base64 as a
    /// `String` rather than through a `#[serde(with = ...)]` hook —
    /// [`super::TabEffectEvent::data`], which is optional and minted
    /// engine-side. One alphabet, one place.
    #[must_use]
    pub fn encode(bytes: &[u8]) -> String {
        STANDARD.encode(bytes)
    }

    /// [`encode`]'s inverse, for the client applying such a field.
    pub fn decode(text: &str) -> Result<Vec<u8>, base64::DecodeError> {
        STANDARD.decode(text.as_bytes())
    }
}

/// [`bytes_base64`] for an optional field — same alphabet, same
/// errors, and an explicit `null` decodes as absent rather than as
/// empty bytes.
pub mod bytes_base64_opt {
    use super::bytes_base64;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<Vec<u8>>, ser: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => ser.serialize_str(&bytes_base64::encode(bytes)),
            None => ser.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Vec<u8>>, D::Error> {
        let Some(raw) = Option::<String>::deserialize(de)? else {
            return Ok(None);
        };
        bytes_base64::decode(&raw)
            .map(Some)
            .map_err(|e| serde::de::Error::custom(format!("invalid base64: {e}")))
    }
}

// ============================================================================
// Unit tests — schema sanity (round-trip serialize→deserialize)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<
        T: serde::Serialize + serde::de::DeserializeOwned + std::fmt::Debug + PartialEq,
    >(
        value: &T,
    ) {
        let json = serde_json::to_string(value).expect("serialize");
        let back: T = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(value, &back, "round-trip mismatch via {}", json);
    }

    fn hello(client_id: &str, label: &str) -> Result<ClientHelloParams, String> {
        ClientHelloParams {
            client_id: client_id.into(),
            label: label.into(),
        }
        .validate()
    }

    /// Plan 084 D1: `client_id` is 1-64 bytes of `[A-Za-z0-9._-]`; the
    /// label is 1-64 characters once trimmed, with no control characters,
    /// and is recorded trimmed.
    #[test]
    fn client_hello_validates_its_id_and_label() {
        let ok = hello("Ab.9_-x", "  laptop  ").expect("a valid hello");
        assert_eq!(ok.label, "laptop", "recorded trimmed");
        hello(&"a".repeat(64), &"é".repeat(64)).expect("both at the limit");

        for (client_id, label) in [
            ("", "l"),
            (&*"a".repeat(65), "l"),
            ("a b", "l"),
            ("a/b", "l"),
            ("é", "l"),
            ("a", ""),
            ("a", "   "),
            ("a", &*"é".repeat(65)),
            ("a", "tab\there"),
            ("a", "bell\u{7}"),
            ("a", "del\u{7f}"),
            ("a", "\tlaptop\n"),
            ("a", "laptop\r"),
        ] {
            assert!(
                hello(client_id, label).is_err(),
                "{client_id:?} / {label:?} must be refused"
            );
        }
        assert!(serde_json::from_value::<ClientHelloParams>(json!({
            "client_id": "a", "label": "l", "extra": true
        }))
        .is_err());
    }

    /// The context-menu ops' documented spellings (plan 073 D9): a target
    /// is a one-key object, and an entry is an item or a separator.
    #[test]
    fn context_menu_targets_and_entries_have_their_documented_shapes() {
        let params: AppContextMenuActivateParams = serde_json::from_value(json!({
            "target": {"tab_id": "h3.7"},
            "action": "close_tab",
        }))
        .unwrap();
        assert_eq!(
            params.target,
            AppContextMenuTarget::TabId(WireTabRef::Host { host: 3, tab: 7 })
        );
        for (wire, target) in [
            (
                json!({"project_id": "4"}),
                AppContextMenuTarget::ProjectId(WireProjectRef::Local(4)),
            ),
            (
                json!({"host": "3f9a"}),
                AppContextMenuTarget::Host("3f9a".into()),
            ),
        ] {
            assert_eq!(
                serde_json::from_value::<AppContextMenuTarget>(wire.clone()).unwrap(),
                target
            );
            assert_eq!(serde_json::to_value(&target).unwrap(), wire);
        }
        assert!(serde_json::from_value::<AppContextMenuTarget>(
            json!({"tab_id": "5", "host": "3f9a"})
        )
        .is_err());

        let dump = AppContextMenuDumpResult {
            entries: vec![
                AppContextMenuEntry::Item {
                    action: "close_tab".into(),
                    label: "Close Tab".into(),
                    enabled: true,
                },
                AppContextMenuEntry::Separator { separator: true },
                AppContextMenuEntry::Header {
                    header: "mini3 · Session 0.0.22 · up to date".into(),
                },
            ],
        };
        assert_eq!(
            serde_json::to_value(&dump).unwrap(),
            json!({"entries": [
                {"action": "close_tab", "label": "Close Tab", "enabled": true},
                {"separator": true},
                {"header": "mini3 · Session 0.0.22 · up to date"},
            ]})
        );
        round_trip(&dump);
    }

    /// The wire-form tab ref (plan 037 §3.4): bare stays byte-identical
    /// to the pre-keys wire, host-qualified round-trips, and only
    /// canonical spellings parse — an aliased spelling would let a
    /// crafted ref reach a tab its literal text never named.
    #[test]
    fn wire_tab_ref_parses_canonically() {
        assert_eq!(WireTabRef::parse("5"), Some(WireTabRef::Local(5)));
        assert_eq!(
            WireTabRef::parse("h3.7"),
            Some(WireTabRef::Host { host: 3, tab: 7 })
        );
        for rejected in ["", "h0.7", "+7", "07", "h3.07", "h3.", "h.7", "3.7", "h3x7"] {
            assert_eq!(WireTabRef::parse(rejected), None, "{rejected:?}");
        }
        round_trip(&WireTabRef::Local(5));
        round_trip(&WireTabRef::Host { host: 3, tab: 7 });
        assert_eq!(
            serde_json::to_string(&WireTabRef::Local(5)).unwrap(),
            "\"5\"",
            "bare refs stay byte-identical on the wire"
        );
        assert_eq!(
            serde_json::to_string(&WireTabRef::Host { host: 3, tab: 7 }).unwrap(),
            "\"h3.7\""
        );
        let params: TabDumpParams = serde_json::from_str(r#"{"tab_id": "h3.7"}"#).unwrap();
        assert_eq!(params.tab_id, WireTabRef::Host { host: 3, tab: 7 });
    }

    /// Every op that names a tab the UI can render takes the same
    /// reference type — the dumps, the capture, and `tab.focus`, which
    /// is what makes attaching a host tab drivable from a test or
    /// `roostctl` rather than only by clicking (plan 037 §7's
    /// ops-parity rule).
    #[test]
    fn the_tab_naming_ops_share_one_reference_type() {
        let bare = r#"{"tab_id": "5"}"#;
        let qualified = r#"{"tab_id": "h3.7"}"#;
        for raw in [bare, qualified] {
            let want = serde_json::from_str::<TabDumpParams>(raw).unwrap().tab_id;
            assert_eq!(
                serde_json::from_str::<TabFocusParams>(raw).unwrap().tab_id,
                want,
                "tab.focus reads {raw}"
            );
            assert_eq!(
                serde_json::from_str::<TabDumpResolvedParams>(raw)
                    .unwrap()
                    .tab_id,
                want
            );
            assert_eq!(
                serde_json::from_str::<TabCapturePtyInputParams>(raw)
                    .unwrap()
                    .tab_id,
                want
            );
            assert_eq!(
                serde_json::from_str::<TabMemoryUsageParams>(raw)
                    .unwrap()
                    .tab_id,
                want
            );
        }
    }

    #[test]
    fn tab_state_serializes_as_snake_case() {
        let json = serde_json::to_string(&TabState::NeedsInput).unwrap();
        assert_eq!(json, "\"needs_input\"");
        let back: TabState = serde_json::from_str("\"running\"").unwrap();
        assert_eq!(back, TabState::Running);
    }

    #[test]
    fn tab_round_trip() {
        let t = Tab {
            id: 12345,
            project_id: 67890,
            title: "shell".into(),
            cwd: "/home/me".into(),
            state: TabState::Running,
            has_notification: false,
            is_active: true,
            user_titled: false,
            position: 0,
            created_at: 1_700_000_000,
            last_active: 1_700_000_500,
            hook_active: false,
            shell_state: ShellState::ForegroundProcess,
            agent_lifecycle: AgentLifecycle::Inactive,
            ownership: None,
            password_input: false,
            dropped_reports: None,
            program_status: None,
            process: None,
        };
        round_trip(&t);
        let json = serde_json::to_string(&t).unwrap();
        assert!(
            json.contains("\"id\":\"12345\""),
            "id must be string: {json}"
        );
    }

    #[test]
    fn a_dropped_reports_record_this_build_cannot_read_leaves_the_tab_intact() {
        let tab_with = |dropped: &str| {
            format!(
                r#"{{"id":"5","project_id":"1","title":"zsh","cwd":"/tmp",
                "state":"running","has_notification":false,"is_active":true,
                "user_titled":false,"position":0,"created_at":1,"last_active":2,
                "hook_active":false,"dropped_reports":{dropped}}}"#
            )
        };
        let last = r#""source":"codex","session_id":"s","ownership_action":"release","at":9"#;
        let readable = tab_with(&format!(
            r#"{{"count":2,"last":{{{last},"reason":"not_owner","tab_had_owner":true}}}}"#
        ));
        let tab: Tab = serde_json::from_str(&readable).unwrap();
        assert_eq!(tab.dropped_reports.unwrap().count, 2);

        for unreadable in [
            format!(
                r#"{{"count":2,"last":{{{last},"reason":"later_reason","tab_had_owner":true}}}}"#
            ),
            format!(r#"{{"count":2,"last":{{{last},"reason":"not_owner"}}}}"#),
            "null".to_string(),
        ] {
            let tab: Tab = serde_json::from_str(&tab_with(&unreadable)).unwrap();
            assert_eq!(tab.dropped_reports, None, "{unreadable}");
            assert_eq!(tab.title, "zsh");
        }
    }

    /// The agent axes are additive: a `Tab` encoded by a pre-plan-002
    /// server still decodes, and every axis lands on its default.
    /// Non-negotiable while the two UIs ship in separate commits.
    #[test]
    fn tab_decodes_without_the_agent_axes() {
        let legacy = r#"{
            "id":"5","project_id":"1","title":"zsh","cwd":"/tmp",
            "state":"running","has_notification":false,"is_active":true,
            "user_titled":false,"position":0,"created_at":1,"last_active":2,
            "hook_active":false
        }"#;
        let tab: Tab = serde_json::from_str(legacy).unwrap();
        assert_eq!(tab.shell_state, ShellState::Unknown);
        assert_eq!(tab.agent_lifecycle, AgentLifecycle::Inactive);
        assert_eq!(tab.ownership, None);
        assert_eq!(tab.agent_state(), AgentTabState::default());
    }

    /// `roostctl doctor` decides whether a server predates the agent
    /// state model by looking for the raw `shell_state` **and**
    /// `agent_lifecycle` keys on the tab objects `tab.list` returns (plan
    /// 003 §3.5) — nothing else discriminates, since `PROTOCOL_VERSION`
    /// doesn't bump for additive changes. Adding `skip_serializing_if` to
    /// either would silently invert that check: doctor would present this
    /// struct's serde default as something the server said.
    #[test]
    fn tab_always_serializes_the_agent_axis_keys() {
        let tab = Tab {
            id: 1,
            project_id: 1,
            title: String::new(),
            cwd: String::new(),
            state: TabState::None,
            has_notification: false,
            is_active: false,
            user_titled: false,
            position: 0,
            created_at: 0,
            last_active: 0,
            hook_active: false,
            shell_state: ShellState::default(),
            agent_lifecycle: AgentLifecycle::default(),
            ownership: None,
            password_input: false,
            dropped_reports: None,
            program_status: None,
            process: None,
        };
        let value = serde_json::to_value(&tab).unwrap();
        for key in ["shell_state", "agent_lifecycle"] {
            assert!(
                value.get(key).is_some(),
                "{key} must serialize even at its default: {value}"
            );
        }
    }

    /// A `failed` tab must still decode on a client that only knows
    /// the four legacy states (plan §3.2 / AC 11): `TabState` is a
    /// closed enum, and an older client's copy of it has no `failed`.
    #[test]
    fn failed_lifecycle_projects_onto_the_legacy_state_enum() {
        #[derive(Debug, Deserialize, PartialEq, Eq)]
        #[serde(rename_all = "snake_case")]
        enum LegacyTabState {
            None,
            Running,
            NeedsInput,
            Idle,
        }
        let state = crate::agent::effective(&AgentTabState {
            shell: ShellState::AtPrompt,
            lifecycle: AgentLifecycle::Failed,
            ownership: Some(Ownership {
                source: "claude".into(),
                ..Ownership::default()
            }),
        });
        let encoded = serde_json::to_string(&state).unwrap();
        assert_eq!(
            serde_json::from_str::<LegacyTabState>(&encoded).unwrap(),
            LegacyTabState::NeedsInput
        );
    }

    #[test]
    fn agent_report_changed_event_round_trips() {
        let ev = AgentReportChangedEvent {
            tab_id: 3,
            shell_state: ShellState::AtPrompt,
            agent_lifecycle: AgentLifecycle::Waiting,
            ownership: Some(Ownership {
                source: "claude".into(),
                session_id: "abc123".into(),
                last_event_at: 1_700_000_000,
                detail: "permission_prompt".into(),
                metadata: Default::default(),
            }),
            state: TabState::NeedsInput,
            hook_active: true,
            program_status: None,
            process: None,
        };
        round_trip(&ev);
        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains("\"tab_id\":\"3\""), "got: {json}");
    }

    #[test]
    fn project_round_trip() {
        let p = Project {
            id: 1,
            name: "Roost".into(),
            cwd: "/Users/me/projects/roost".into(),
            position: 0,
            created_at: 1_700_000_000,
            tabs: vec![],
        };
        round_trip(&p);
    }

    #[test]
    fn raw_request_round_trip() {
        let raw = RawRequest {
            id: 42,
            op: "tab.open".into(),
            params: serde_json::json!({"project_id": "1", "cols": 100, "rows": 30}),
        };
        round_trip(&raw);
    }

    #[test]
    fn raw_request_rejects_unknown_envelope_fields() {
        let bad = r#"{"id":"1","op":"x","params":{},"extra":1}"#;
        assert!(serde_json::from_str::<RawRequest>(bad).is_err());
    }

    #[test]
    fn tab_open_params_reject_unknown() {
        let bad = r#"{"project_id":"1","cols":100,"rows":30,"badfield":true}"#;
        assert!(serde_json::from_str::<TabOpenParams>(bad).is_err());
    }

    /// #503: absent, `activate` leaves the request the bytes it always was.
    #[test]
    fn tab_open_activate_is_on_the_wire_only_when_set() {
        let mut params = TabOpenParams {
            project_id: 17,
            cwd: "/tmp".into(),
            argv: vec!["/bin/zsh".into()],
            cols: 120,
            rows: 30,
            title: String::new(),
            activate: None,
            cwd_from_tab: None,
            env: None,
            origin: None,
        };
        let before = r#"{"project_id":"17","cwd":"/tmp","argv":["/bin/zsh"],"cols":120,"rows":30,"title":""}"#;
        assert_eq!(serde_json::to_string(&params).unwrap(), before);
        assert_eq!(
            serde_json::from_str::<TabOpenParams>(before).unwrap(),
            params
        );

        params.activate = Some(false);
        let json = serde_json::to_string(&params).unwrap();
        assert!(json.ends_with(r#","title":"","activate":false}"#), "{json}");
        round_trip(&params);
    }

    /// `cwd_from_tab` rides as a string-wrapped id, and is off the wire
    /// entirely when unset — a server that predates it refuses the key.
    #[test]
    fn tab_open_cwd_from_tab_is_a_string_id_on_the_wire_only_when_set() {
        let mut params = TabOpenParams {
            project_id: 17,
            ..Default::default()
        };
        let json = serde_json::to_value(&params).unwrap();
        assert!(json.get("cwd_from_tab").is_none(), "{json}");

        for id in [7, 0, -3, i64::MAX, i64::MIN] {
            params.cwd_from_tab = Some(id);
            let json = serde_json::to_value(&params).unwrap();
            assert_eq!(json["cwd_from_tab"], id.to_string(), "{json}");
            round_trip(&params);
        }
    }

    /// Plan 085 D4: absent, `env` and `origin` leave the request the
    /// bytes it always was; set, each rides as its own key.
    #[test]
    fn tab_open_env_and_origin_are_on_the_wire_only_when_set() {
        let mut params = TabOpenParams {
            project_id: 3,
            ..Default::default()
        };
        let bare = r#"{"project_id":"3","cwd":"","argv":[],"cols":0,"rows":0,"title":""}"#;
        assert_eq!(serde_json::to_string(&params).unwrap(), bare);
        assert_eq!(serde_json::from_str::<TabOpenParams>(bare).unwrap(), params);

        params.env = Some(BTreeMap::new());
        assert!(
            serde_json::to_string(&params)
                .unwrap()
                .ends_with(r#","title":"","env":{}}"#),
            "an empty env is still stated"
        );
        params.env = Some(
            [("DISPLAY", ":1"), ("SSH_AUTH_SOCK", "")]
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .into(),
        );
        assert!(serde_json::to_string(&params)
            .unwrap()
            .ends_with(r#","env":{"DISPLAY":":1","SSH_AUTH_SOCK":""}}"#));
        round_trip(&params);

        params.env = None;
        params.origin = Some(TabOrigin {
            ssh_connection: Some("10.0.0.2 51000 10.0.0.1 22".into()),
            ssh_client: None,
        });
        assert!(serde_json::to_string(&params)
            .unwrap()
            .ends_with(r#","origin":{"ssh_connection":"10.0.0.2 51000 10.0.0.1 22"}}"#));
        round_trip(&params);

        let decoded: TabOpenParams = serde_json::from_str(
            r#"{"project_id":"3","env":null,"origin":{"ssh_client":"a b c"}}"#,
        )
        .unwrap();
        assert_eq!(decoded.env, None, "null is unset");
        assert_eq!(
            decoded.origin,
            Some(TabOrigin {
                ssh_connection: None,
                ssh_client: Some("a b c".into())
            })
        );
    }

    /// A misspelt `origin` key is refused rather than read as a remote
    /// opener with no values ([`BridgeOrigin`] is the open one).
    #[test]
    fn tab_origin_refuses_an_unknown_key() {
        let error = serde_json::from_str::<TabOpenParams>(
            r#"{"project_id":"1","origin":{"ssh_conection":"a b c d"}}"#,
        )
        .expect_err("an unknown origin key");
        assert!(
            error.to_string().contains("unknown field `ssh_conection`"),
            "{error}"
        );
        assert!(serde_json::from_str::<TabOrigin>(r#"{"ssh_tty":"/dev/pts/1"}"#).is_err());
        assert!(
            serde_json::from_str::<BridgeOrigin>(r#"{"ssh_tty":"/dev/pts/1"}"#).is_ok(),
            "the control: the preamble's origin stays open"
        );
    }

    /// Plan 085 D4: `env` and `origin` are objects or nothing, and a
    /// refused shape names the field, never the value it carried.
    #[test]
    fn tab_open_env_and_origin_refuse_any_other_shape_without_quoting_it() {
        const SECRET: &str = "100.99.88.77 54321 10.0.0.1 22";
        let shapes = [
            ("origin", "[]".to_string()),
            ("origin", format!(r#"["{SECRET}","{SECRET}"]"#)),
            ("origin", format!(r#""{SECRET}""#)),
            ("origin", "987654321".to_string()),
            ("origin", "true".to_string()),
            ("origin", r#"{"ssh_connection":987654321}"#.to_string()),
            ("origin", format!(r#"{{"ssh_client":["{SECRET}"]}}"#)),
            ("origin", format!(r#"{{"ssh_client":{{"x":"{SECRET}"}}}}"#)),
            ("env", "[]".to_string()),
            ("env", format!(r#"["{SECRET}"]"#)),
            ("env", format!(r#""{SECRET}""#)),
            ("env", "987654321".to_string()),
            ("env", r#"{"DISPLAY":987654321}"#.to_string()),
            ("env", format!(r#"{{"DISPLAY":["{SECRET}"]}}"#)),
            ("env", r#"{"DISPLAY":null}"#.to_string()),
        ];
        for (field, shape) in shapes {
            let text = format!(r#"{{"project_id":"1","{field}":{shape}}}"#);
            let message =
                serde_json::from_value::<TabOpenParams>(serde_json::from_str(&text).unwrap())
                    .expect_err(&text)
                    .to_string();
            assert!(
                message.starts_with(&format!("`{field}` must be an object")),
                "{text}: {message}"
            );
            assert!(
                !message.contains(SECRET) && !message.contains("987654321"),
                "{text}: {message}"
            );
        }

        let text = format!(r#"{{"project_id":"1","origin":{{"ssh_cliënt":"{SECRET}"}}}}"#);
        let message = serde_json::from_value::<TabOpenParams>(serde_json::from_str(&text).unwrap())
            .expect_err("an unknown origin key")
            .to_string();
        assert!(
            message.starts_with("unknown field `ssh_cliënt`"),
            "{message}"
        );
        assert!(!message.contains(SECRET), "{message}");

        let decoded: TabOpenParams = serde_json::from_str(
            r#"{"project_id":"1","origin":{"ssh_connection":null,"ssh_client":"a b c"}}"#,
        )
        .unwrap();
        assert_eq!(
            decoded.origin,
            Some(TabOrigin {
                ssh_connection: None,
                ssh_client: Some("a b c".into())
            }),
            "the control: an object with a null and a string decodes"
        );
    }

    #[test]
    fn tab_open_cwd_from_tab_decodes_a_string_id_and_treats_null_as_unset() {
        let decode = |cwd_from_tab: &str| {
            serde_json::from_str::<TabOpenParams>(&format!(
                r#"{{"project_id":"1","cwd_from_tab":{cwd_from_tab}}}"#
            ))
        };
        assert_eq!(decode(r#""7""#).unwrap().cwd_from_tab, Some(7));
        assert_eq!(
            decode(&format!(r#""{}""#, i64::MAX)).unwrap().cwd_from_tab,
            Some(i64::MAX)
        );
        assert_eq!(decode("null").unwrap().cwd_from_tab, None);
        assert_eq!(
            serde_json::from_str::<TabOpenParams>(r#"{"project_id":"1"}"#)
                .unwrap()
                .cwd_from_tab,
            None
        );
    }

    #[test]
    fn tab_open_cwd_from_tab_refuses_anything_but_an_int64_string() {
        for bad in [
            "7",
            "7.0",
            r#""""#,
            r#""seven""#,
            r#""7x""#,
            r#""9223372036854775808""#,
            "true",
            "[]",
        ] {
            let text = format!(r#"{{"project_id":"1","cwd_from_tab":{bad}}}"#);
            let error = serde_json::from_str::<TabOpenParams>(&text)
                .expect_err(&format!("{bad} must be refused"));
            let message = error.to_string();
            assert!(
                !message.contains("unknown field") && !message.contains("missing field"),
                "{bad} must surface as invalid-param, not {message}"
            );
        }
    }

    #[test]
    fn int64_max_round_trips_via_string_wrapper() {
        let raw = RawRequest {
            id: i64::MAX,
            op: "identify".into(),
            params: empty_object(),
        };
        let json = serde_json::to_string(&raw).unwrap();
        assert!(json.contains(&format!("\"{}\"", i64::MAX)));
        let back: RawRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, i64::MAX);
    }

    #[test]
    fn vec_string_int64_round_trips() {
        let p = TabsReorderedEvent {
            project_id: 1,
            tab_ids: vec![3, 2, 1],
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("[\"3\",\"2\",\"1\"]"), "got: {json}");
        round_trip(&p);
    }

    #[test]
    fn bytes_base64_round_trip() {
        let p = TabWriteParams {
            tab_id: 5,
            data: b"hello\n".to_vec(),
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"data\":\"aGVsbG8K\""), "got: {json}");
        round_trip(&p);
    }

    /// `tab.feed_pty_bytes` params: tab_id is the string-int64
    /// wrapper + data is base64 — same shape as `tab.write` so the
    /// existing round-trip helper covers it. Drift between this and
    /// the wire vector under `tests/ipc-vectors/` would be caught
    /// by the vector loader; pinning the struct's own shape too
    /// surfaces failures even closer to the source.
    #[test]
    fn tab_feed_pty_bytes_params_round_trip() {
        let p = TabFeedPtyBytesParams {
            tab_id: 5,
            data: b"\x1b]11;rgb:00/11/22\x07".to_vec(),
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"tab_id\":\"5\""), "got: {json}");
        // Wire format is base64; sanity-check that the payload is
        // not the raw escape sequence.
        assert!(!json.contains("\\x1b"), "got: {json}");
        round_trip(&p);
    }

    #[test]
    fn tab_expand_selection_at_params_round_trip() {
        let p = TabExpandSelectionAtParams {
            tab_id: 7,
            col: 2,
            row: 0,
            click_count: 2,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"tab_id\":\"7\""), "got: {json}");
        assert!(json.contains("\"click_count\":2"), "got: {json}");
        round_trip(&p);
    }

    #[test]
    fn tab_expand_selection_at_result_round_trip() {
        let r = TabExpandSelectionAtResult {
            col0: 4,
            col1: 15,
            text: Some("/tmp/foo.txt".to_string()),
        };
        round_trip(&r);
        let r_none = TabExpandSelectionAtResult {
            col0: 0,
            col1: 0,
            text: None,
        };
        round_trip(&r_none);
    }

    #[test]
    fn tab_feed_ime_params_round_trip() {
        let p = TabFeedImeParams {
            tab_id: 9,
            action: "preedit".to_string(),
            text: "こ".to_string(),
            cursor_start: Some(0),
            cursor_end: Some(3),
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"tab_id\":\"9\""), "got: {json}");
        assert!(json.contains("\"action\":\"preedit\""), "got: {json}");
        round_trip(&p);
    }

    /// `text` defaults to empty and both cursor fields default to
    /// `None` when omitted, matching the `"clear"` action's shape
    /// (no composed text, no cursor span).
    #[test]
    fn tab_feed_ime_params_defaults() {
        let p: TabFeedImeParams =
            serde_json::from_str(r#"{"tab_id":"9","action":"clear"}"#).unwrap();
        assert_eq!(p.tab_id, 9);
        assert_eq!(p.action, "clear");
        assert_eq!(p.text, "");
        assert_eq!(p.cursor_start, None);
        assert_eq!(p.cursor_end, None);
        round_trip(&p);
    }

    #[test]
    fn tab_feed_ime_params_reject_unknown_field() {
        let bad = r#"{"tab_id":"9","action":"commit","text":"a","extra":"x"}"#;
        assert!(serde_json::from_str::<TabFeedImeParams>(bad).is_err());
    }

    /// `tab.capture_pty_input` params: `drain` defaults to false
    /// (peek semantics) when omitted, matching the Mac side's
    /// `decodeIfPresent ?? false`. Tested explicitly because a
    /// silent default flip would break the test harness's
    /// drain-then-assert pattern.
    #[test]
    fn tab_capture_pty_input_params_default_drain_is_false() {
        let p: TabCapturePtyInputParams = serde_json::from_str(r#"{"tab_id":"5"}"#).unwrap();
        assert_eq!(p.tab_id, WireTabRef::Local(5));
        assert!(!p.drain);
        round_trip(&p);
    }

    /// Result struct's `data` field is base64 on the wire — same
    /// helper as the params side, separate test so a future schema
    /// change (e.g. dropping base64 in favor of escaped bytes)
    /// breaks loudly.
    #[test]
    fn tab_capture_pty_input_result_round_trips_base64() {
        let r = TabCapturePtyInputResult {
            data: b"\x00\x01\x02\xfe\xff".to_vec(),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"data\":\"AAEC/v8=\""), "got: {json}");
        round_trip(&r);
    }

    /// `deny_unknown_fields` on `TabDumpResolvedParams` rejects
    /// stray keys so a typo in a test client surfaces immediately
    /// rather than getting silently dropped.
    #[test]
    fn tab_dump_resolved_params_reject_unknown_field() {
        let bad = r#"{"tab_id":"5","extra":"x"}"#;
        assert!(serde_json::from_str::<TabDumpResolvedParams>(bad).is_err());
    }

    #[test]
    fn tab_memory_usage_params_reject_unknown_field() {
        let bad = r#"{"tab_id":"5","scrollback":1}"#;
        assert!(serde_json::from_str::<TabMemoryUsageParams>(bad).is_err());
    }

    #[test]
    fn memory_usage_totals_are_the_two_screens_summed() {
        let screen = |resident, virtual_bytes| ScreenMemory {
            resident_bytes: resident,
            virtual_bytes,
            ..ScreenMemory::default()
        };
        let usage = MemoryUsage::new(false, screen(3, 40), screen(5, 60));
        assert_eq!((usage.resident_bytes, usage.virtual_bytes), (8, 100));
        let saturated = MemoryUsage::new(false, screen(u64::MAX, 0), screen(1, 0));
        assert_eq!(saturated.resident_bytes, u64::MAX);
    }

    #[test]
    fn a_memory_usage_result_omits_an_absent_mirror() {
        let result = TabMemoryUsageResult {
            tab_id: WireTabRef::Host { host: 3, tab: 7 },
            terminal: MemoryUsage::default(),
            mirror: None,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["tab_id"], "h3.7");
        assert!(json.get("mirror").is_none(), "{json}");
        round_trip(&result);
    }

    /// Result struct's resolved-cell list is permissive (no
    /// `deny_unknown_fields` on `TabDumpResolvedResult`), so the
    /// server can add per-cell fields (underline, faint, …) without
    /// breaking older clients. Test the negative — extra fields
    /// must NOT fail.
    #[test]
    fn tab_dump_resolved_result_accepts_extra_fields() {
        let json = r#"{"cols":80,"rows":24,"cells":[],"future_field":42}"#;
        assert!(serde_json::from_str::<TabDumpResolvedResult>(json).is_ok());
    }

    #[test]
    fn screenshot_params_default_scale_is_one() {
        let p: ScreenshotParams = serde_json::from_str("{}").unwrap();
        assert_eq!(p.scale, 1);
        assert_eq!(ScreenshotParams::default().scale, 1);
        round_trip(&ScreenshotParams { scale: 2 });
    }

    #[test]
    fn tab_dump_round_trips_and_cursor_is_optional() {
        let p: TabDumpParams = serde_json::from_str(r#"{"tab_id":"7"}"#).unwrap();
        assert_eq!(p.tab_id, WireTabRef::Local(7));
        round_trip(&p);

        let with_cursor = TabDumpResult {
            cols: 80,
            rows: 24,
            cursor: Some(TabDumpCursor {
                row: 1,
                col: 14,
                visible: true,
            }),
            rows_text: vec!["/tmp $ echo hi".into(), "hi".into()],
            scrollback_rows: 2,
            scrollback_text: vec!["older".into(), "lines".into()],
            bracketed_paste: true,
        };
        round_trip(&with_cursor);

        // cursor omitted entirely when None (skip_serializing_if).
        let no_cursor = TabDumpResult {
            cols: 80,
            rows: 24,
            cursor: None,
            rows_text: vec![],
            scrollback_rows: 0,
            scrollback_text: vec![],
            bracketed_paste: false,
        };
        let json = serde_json::to_string(&no_cursor).unwrap();
        assert!(
            !json.contains("cursor"),
            "None cursor must be omitted: {json}"
        );
        round_trip(&no_cursor);
    }

    #[test]
    fn palette_round_trips_and_closed_state_is_minimal() {
        let open: PaletteOpenParams = serde_json::from_str(r#"{"kind":"launcher"}"#).unwrap();
        assert_eq!(open.kind, "launcher");
        round_trip(&open);
        // kind defaults to empty (the command palette) when omitted.
        round_trip(&PaletteOpenParams::default());
        round_trip(&PaletteQueryParams {
            query: "the".into(),
        });
        round_trip(&PaletteActivateParams {
            id: "new_tab".into(),
        });
        round_trip(&PaletteStateParams {});
        round_trip(&PaletteDismissParams {});
        // Nullary palette ops reject stray fields (strict envelope).
        assert!(serde_json::from_str::<PaletteStateParams>(r#"{"x":1}"#).is_err());

        let live = PaletteStateResult {
            open: true,
            frame: Some("commands".into()),
            query: "tab".into(),
            selection: 2,
            items: vec![
                PaletteItemView {
                    id: "new_tab".into(),
                    title: "New Tab".into(),
                    subtitle: None,
                    agent: None,
                },
                PaletteItemView {
                    id: "n:7".into(),
                    title: "Build done".into(),
                    subtitle: Some("exit 0".into()),
                    agent: None,
                },
            ],
            selected_in_view: Some(true),
        };
        round_trip(&live);

        // Closed: `frame` + `selected_in_view` omitted (skip_serializing_if),
        // defaults restore them.
        let closed = PaletteStateResult::default();
        let json = serde_json::to_string(&closed).unwrap();
        assert!(!json.contains("frame"), "closed state omits frame: {json}");
        assert!(
            !json.contains("selected_in_view"),
            "closed state omits selected_in_view: {json}"
        );
        assert_eq!(closed.selected_in_view, None);
        round_trip(&closed);
    }

    #[test]
    fn palette_present_round_trips() {
        let present = PalettePresentParams {
            title: "Open shed".into(),
            placeholder: "Pick a service…".into(),
            items: vec![
                PaletteItemView {
                    id: "web".into(),
                    title: "shed: web".into(),
                    subtitle: Some("../shed/web".into()),
                    agent: None,
                },
                PaletteItemView {
                    id: "api".into(),
                    title: "shed: api".into(),
                    subtitle: None,
                    agent: None,
                },
            ],
        };
        round_trip(&present);
        // Strict envelope: unknown top-level fields are rejected.
        assert!(serde_json::from_str::<PalettePresentParams>(r#"{"items":[],"bogus":1}"#).is_err());

        // A picked row carries `selected_id`, `dismissed` false.
        let picked = PalettePresentResult {
            selected_id: Some("api".into()),
            dismissed: false,
        };
        round_trip(&picked);
        // Dismissal omits `selected_id` on the wire.
        let dismissed = PalettePresentResult {
            selected_id: None,
            dismissed: true,
        };
        let json = serde_json::to_string(&dismissed).unwrap();
        assert!(
            !json.contains("selected_id"),
            "dismissal omits selected_id: {json}"
        );
        round_trip(&dismissed);
    }

    #[test]
    fn screenshot_result_round_trip() {
        let r = ScreenshotResult {
            png: b"\x89PNG\r\n\x1a\n".to_vec(),
            width: 2800,
            height: 1800,
            scale: 2,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"png\":\"iVBORw0KGgo=\""), "got: {json}");
        round_trip(&r);
    }

    #[test]
    fn window_metrics_result_round_trip() {
        round_trip(&WindowMetricsResult {
            window_width: 1100.0,
            window_height: 700.0,
            sidebar_width: 220.0,
            sidebar_collapsed: false,
            terminal_top: Some(34.0),
            terminal_font_family: Some("JetBrains Mono".to_string()),
            terminal_left: Some(220.0),
            terminal_padding: Some(0.0),
            cell_width: Some(7.8),
            cell_height: Some(15.6),
            scale_factor: Some(2.0),
            window_focused: Some(false),
            native_focus_losses: Some(2),
            grid_offset_rows: Some(6),
            mirror_grid: Some(WindowMetricsGrid {
                cols: 120,
                rows: 40,
            }),
            size_owner: Some(WindowSizeOwner {
                client_id: "a1".into(),
                label: "desk".into(),
                is_me: false,
            }),
        });
        let native = WindowMetricsResult {
            window_width: 1800.0,
            window_height: 700.0,
            sidebar_width: 0.0,
            sidebar_collapsed: true,
            terminal_top: None,
            terminal_font_family: None,
            terminal_left: None,
            terminal_padding: None,
            cell_width: None,
            cell_height: None,
            scale_factor: None,
            window_focused: None,
            native_focus_losses: None,
            grid_offset_rows: None,
            mirror_grid: None,
            size_owner: None,
        };
        let json = serde_json::to_string(&native).unwrap();
        for absent in [
            "terminal_top",
            "terminal_left",
            "terminal_padding",
            "cell_width",
            "cell_height",
            "scale_factor",
            "window_focused",
            "native_focus_losses",
            "grid_offset_rows",
            "mirror_grid",
            "size_owner",
        ] {
            assert!(
                !json.contains(absent),
                "None changed the old wire shape: {json}"
            );
        }
        round_trip(&native);

        let old: WindowMetricsResult = serde_json::from_str(
            r#"{"window_width":1100.0,"window_height":700.0,"sidebar_width":220.0,"sidebar_collapsed":false}"#,
        )
        .unwrap();
        assert_eq!(old.terminal_top, None);
        assert_eq!(old.terminal_font_family, None);
        assert_eq!(
            (
                old.terminal_left,
                old.terminal_padding,
                old.cell_width,
                old.cell_height
            ),
            (None, None, None, None)
        );
        assert_eq!((old.window_focused, old.native_focus_losses), (None, None));
        assert_eq!(old.scale_factor, None);
    }

    #[test]
    fn sidebar_dump_result_round_trip() {
        round_trip(&SidebarDumpResult {
            agents_visible: true,
            projects: vec![
                SidebarDumpProject {
                    project_id: 1,
                    agents: vec![SidebarDumpAgentRow {
                        tab_id: 7,
                        name: "slauth-refactor".to_string(),
                        lifecycle: AgentLifecycle::Waiting,
                        status_text: "Waiting for input".to_string(),
                        time_text: "2m".to_string(),
                        is_active: false,
                    }],
                },
                SidebarDumpProject {
                    project_id: 2,
                    agents: Vec::new(),
                },
            ],
            hosts: Vec::new(),
            sections: Vec::new(),
            agent_panel: None,
        });
    }

    #[test]
    fn sidebar_dump_result_round_trips_host_sections() {
        round_trip(&SidebarDumpResult {
            agents_visible: false,
            projects: Vec::new(),
            hosts: vec![
                SidebarDumpHost {
                    id: "hs-1".to_string(),
                    label: "workbench".to_string(),
                    state: "connected".to_string(),
                    projects: vec![SidebarDumpHostProject {
                        key: "h3.4".to_string(),
                        name: "roost".to_string(),
                        tabs: vec![SidebarDumpHostTab {
                            key: "h3.9".to_string(),
                            title: "zsh".to_string(),
                        }],
                    }],
                },
                // A host that has never connected: header only.
                SidebarDumpHost {
                    id: "hs-2".to_string(),
                    label: "laptop".to_string(),
                    state: "disconnected".to_string(),
                    projects: Vec::new(),
                },
            ],
            sections: Vec::new(),
            agent_panel: None,
        });
    }

    /// A reply from before host sessions never carries `hosts`, so it
    /// has to keep decoding, and a UI with no host sections has to stay
    /// byte-identical to that pre-plan-044 shape.
    #[test]
    fn sidebar_dump_result_hosts_is_absent_both_ways_when_empty() {
        let without: SidebarDumpResult =
            serde_json::from_str(r#"{"agents_visible":true,"projects":[]}"#).unwrap();
        assert!(without.hosts.is_empty());

        let encoded = serde_json::to_string(&SidebarDumpResult {
            agents_visible: true,
            projects: Vec::new(),
            hosts: Vec::new(),
            sections: Vec::new(),
            agent_panel: None,
        })
        .unwrap();
        assert_eq!(encoded, r#"{"agents_visible":true,"projects":[]}"#);
    }

    /// The band strip (plan 063 §D2) is additive in both directions: a
    /// reply that predates it still decodes, and an empty strip — the
    /// classic single sticky `PROJECTS` header — stays off the wire, so
    /// the pre-063 shape is byte-identical.
    #[test]
    fn sidebar_dump_result_round_trips_the_band_strip() {
        let without: SidebarDumpResult =
            serde_json::from_str(r#"{"agents_visible":true,"projects":[]}"#).unwrap();
        assert!(without.sections.is_empty());
        assert_eq!(
            serde_json::to_string(&without).unwrap(),
            r#"{"agents_visible":true,"projects":[]}"#,
            "an empty strip must stay off the wire, or every pre-063 reply changes shape"
        );

        let dump = SidebarDumpResult {
            agents_visible: true,
            projects: Vec::new(),
            hosts: Vec::new(),
            sections: vec![
                // The session-only band: the slot's own, wearing the
                // local label and offering ↻ because it is down.
                SidebarDumpSection {
                    role: "session".to_string(),
                    label: "PROJECTS".to_string(),
                    state: "disconnected".to_string(),
                    dot: "offline".to_string(),
                    saved_id: Some("hs-2f1c".to_string()),
                    reconnect_row: true,
                    fidelity: None,
                    update_pill: Some("needs update".to_string()),
                },
                SidebarDumpSection {
                    role: "host".to_string(),
                    label: "WORKBENCH".to_string(),
                    state: "connected".to_string(),
                    dot: "connected".to_string(),
                    saved_id: Some("hs-9d40".to_string()),
                    reconnect_row: false,
                    fidelity: Some("update".to_string()),
                    update_pill: None,
                },
            ],
            agent_panel: None,
        };
        round_trip(&dump);

        let encoded = serde_json::to_value(&dump).unwrap();
        let band = &encoded["sections"][0];
        assert_eq!(band["role"], "session");
        assert_eq!(band["saved_id"], "hs-2f1c");
        assert_eq!(band["reconnect_row"], true);
        assert!(
            band.get("fidelity").is_none(),
            "a band with no pill omits the key"
        );
        assert_eq!(band["update_pill"], "needs update");
        assert!(encoded["sections"][1].get("update_pill").is_none());
    }

    /// Plan 080 D10: the Agents panel is additive like the strip — a
    /// pre-080 reply (no panel) still decodes and re-encodes byte for
    /// byte — and its entries are tagged by `kind`, with the tab in the
    /// host-qualified spelling the tab ops take.
    #[test]
    fn sidebar_dump_result_round_trips_the_agents_panel() {
        let older: SidebarDumpResult =
            serde_json::from_str(r#"{"agents_visible":true,"projects":[]}"#).unwrap();
        assert_eq!(older.agent_panel, None);
        assert_eq!(
            serde_json::to_string(&older).unwrap(),
            r#"{"agents_visible":true,"projects":[]}"#
        );

        let dump = SidebarDumpResult {
            agents_visible: false,
            projects: Vec::new(),
            hosts: Vec::new(),
            sections: Vec::new(),
            agent_panel: Some(SidebarDumpAgentPanel {
                visible: false,
                sort: "grouped".to_string(),
                fraction_permille: 370,
                entries: vec![
                    SidebarDumpPanelEntry::Group {
                        label: "popos › craze".to_string(),
                        count: 1,
                    },
                    SidebarDumpPanelEntry::Agent {
                        tab: "h3.7".to_string(),
                        name: "slauth-refactor".to_string(),
                        agent: "Claude Code".to_string(),
                        lifecycle: AgentLifecycle::Waiting,
                        location_text: String::new(),
                        status_text: "Waiting for input".to_string(),
                        time_text: "2m".to_string(),
                        is_active: false,
                        dimmed: true,
                    },
                ],
            }),
        };
        round_trip(&dump);

        let encoded = serde_json::to_value(&dump).unwrap();
        let panel = &encoded["agent_panel"];
        assert_eq!(panel["fraction_permille"], 370);
        assert_eq!(panel["entries"][0]["kind"], "group");
        assert_eq!(panel["entries"][0]["count"], 1);
        let agent = &panel["entries"][1];
        assert_eq!(agent["kind"], "agent");
        assert_eq!(agent["tab"], "h3.7");
        assert_eq!(agent["lifecycle"], "waiting");
        assert_eq!(agent["location_text"], "");
        assert_eq!(agent["dimmed"], true);
    }

    #[test]
    fn sidebar_dump_params_reject_unknown_field() {
        round_trip(&SidebarDumpParams {});
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<SidebarDumpParams>(bad).is_err());
    }

    /// `reset` defaults to false so `{"op":"app.render_stats"}` with no
    /// params at all is a plain read — the common case. Same shape as
    /// `TabCapturePtyInputParams::drain`.
    #[test]
    fn app_render_stats_params_default_reset_is_false() {
        let p: AppRenderStatsParams = serde_json::from_str("{}").unwrap();
        assert!(!p.reset);
        assert!(!AppRenderStatsParams::default().reset);
        round_trip(&AppRenderStatsParams { reset: true });
        let bad = r#"{"reset":true,"extra":"x"}"#;
        assert!(serde_json::from_str::<AppRenderStatsParams>(bad).is_err());
    }

    /// Every counter is string-wrapped int64: nanosecond accumulators
    /// exceed JS's 2^53 safe range, and a mixed number/string shape
    /// would be the worst of both. Assert the *encoding*, not just the
    /// round-trip, so dropping `string_int64` from a field fails here.
    #[test]
    fn app_render_stats_result_counters_are_string_wrapped() {
        let r = AppRenderStatsResult {
            refresh_calls: 12,
            refresh_nanos: 9_007_199_254_740_993,
            rows_rebuilt: 288,
            cells_walked: 23_040,
            draw_calls: 30,
            draw_nanos: 4_500_000,
            fill_text_calls: 720,
            view_calls: 288,
            view_nanos: 3_100_000,
            elide_calls: 0,
            elide_nanos: 0,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains(r#""refresh_calls":"12""#), "got: {json}");
        assert!(
            json.contains(r#""refresh_nanos":"9007199254740993""#),
            "got: {json}"
        );
        assert!(json.contains(r#""rows_rebuilt":"288""#), "got: {json}");
        assert!(json.contains(r#""cells_walked":"23040""#), "got: {json}");
        assert!(json.contains(r#""draw_calls":"30""#), "got: {json}");
        assert!(json.contains(r#""draw_nanos":"4500000""#), "got: {json}");
        assert!(json.contains(r#""fill_text_calls":"720""#), "got: {json}");
        assert!(json.contains(r#""view_calls":"288""#), "got: {json}");
        assert!(json.contains(r#""view_nanos":"3100000""#), "got: {json}");
        assert!(json.contains(r#""elide_calls":"0""#), "got: {json}");
        assert!(json.contains(r#""elide_nanos":"0""#), "got: {json}");
        round_trip(&r);
    }

    /// Result structs stay permissive so a newer UI can add a counter
    /// without breaking older clients — the same contract
    /// `TabDumpResolvedResult` documents.
    #[test]
    fn app_render_stats_result_accepts_extra_fields() {
        let json = r#"{"refresh_calls":"1","refresh_nanos":"2","rows_rebuilt":"3",
                       "cells_walked":"4","draw_calls":"5","draw_nanos":"6",
                       "fill_text_calls":"7","view_calls":"8","view_nanos":"9",
                       "elide_calls":"10","elide_nanos":"11","gpu_nanos":"12"}"#;
        let r: AppRenderStatsResult = serde_json::from_str(json).expect("permissive decode");
        assert_eq!(r.fill_text_calls, 7);
        assert_eq!(r.view_calls, 8);
        assert_eq!(r.view_nanos, 9);
        assert_eq!(r.elide_calls, 10);
        assert_eq!(r.elide_nanos, 11);
    }

    /// A UI from before `view_*`/`elide_*` doesn't send them — those
    /// fields must default to 0 rather than fail the decode, the same
    /// tolerance `TabOpenParams.project_id` relies on.
    #[test]
    fn app_render_stats_result_defaults_missing_view_elide_fields() {
        let json = r#"{"refresh_calls":"1","refresh_nanos":"2","rows_rebuilt":"3",
                       "cells_walked":"4","draw_calls":"5","draw_nanos":"6",
                       "fill_text_calls":"7"}"#;
        let r: AppRenderStatsResult = serde_json::from_str(json).expect("permissive decode");
        assert_eq!(r.view_calls, 0);
        assert_eq!(r.view_nanos, 0);
        assert_eq!(r.elide_calls, 0);
        assert_eq!(r.elide_nanos, 0);
    }

    #[test]
    fn window_resize_params_reject_unknown_field() {
        round_trip(&WindowResizeParams {
            width: 1100.0,
            height: 700.0,
        });
        let bad = r#"{"width":1100.0,"height":700.0,"extra":"x"}"#;
        assert!(serde_json::from_str::<WindowResizeParams>(bad).is_err());
    }

    #[test]
    fn sidebar_set_width_params_reject_unknown_field() {
        round_trip(&SidebarSetWidthParams { width: 260.0 });
        let bad = r#"{"width":260.0,"extra":"x"}"#;
        assert!(serde_json::from_str::<SidebarSetWidthParams>(bad).is_err());
    }

    #[test]
    fn sidebar_set_agents_fraction_params_reject_unknown_field() {
        round_trip(&SidebarSetAgentsFractionParams { fraction: 0.6 });
        let bad = r#"{"fraction":0.6,"extra":"x"}"#;
        assert!(serde_json::from_str::<SidebarSetAgentsFractionParams>(bad).is_err());
    }

    #[test]
    fn tab_dispatch_mouse_event_params_round_trip() {
        let p = TabDispatchMouseEventParams {
            tab_id: WireTabRef::Local(11),
            kind: "press".into(),
            button: "left".into(),
            cell_x: 6,
            cell_y: 3,
            mods: 0,
            overshoot: 0,
        };
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"tab_id\":\"11\""), "got: {json}");
        assert!(json.contains("\"kind\":\"press\""), "got: {json}");
        round_trip(&p);

        // `mods` and `overshoot` default to 0 when omitted (most tests
        // carry neither).
        let no_mods: TabDispatchMouseEventParams = serde_json::from_str(
            r#"{"tab_id":"3","kind":"motion","button":"none","cell_x":1,"cell_y":1}"#,
        )
        .unwrap();
        assert_eq!(no_mods.mods, 0);
        assert_eq!(no_mods.overshoot, 0);

        let bad =
            r#"{"tab_id":"3","kind":"press","button":"left","cell_x":1,"cell_y":1,"extra":"x"}"#;
        assert!(serde_json::from_str::<TabDispatchMouseEventParams>(bad).is_err());
    }

    #[test]
    fn app_set_window_focus_params_round_trip() {
        round_trip(&AppSetWindowFocusParams { focus: true });
        round_trip(&AppSetWindowFocusParams { focus: false });
        let bad = r#"{"focus":true,"extra":"x"}"#;
        assert!(serde_json::from_str::<AppSetWindowFocusParams>(bad).is_err());
    }

    #[test]
    fn app_cursor_shape_round_trips_empty_params_and_result() {
        round_trip(&AppCursorShapeParams {});
        round_trip(&AppCursorShapeResult {
            shape: "pointer".into(),
        });
        round_trip(&AppCursorShapeResult {
            shape: "default".into(),
        });
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppCursorShapeParams>(bad).is_err());
    }

    #[test]
    fn app_active_terminal_focused_round_trips() {
        round_trip(&AppActiveTerminalFocusedParams {});
        round_trip(&AppActiveTerminalFocusedResult { focused: true });
        round_trip(&AppActiveTerminalFocusedResult { focused: false });
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppActiveTerminalFocusedParams>(bad).is_err());
    }

    #[test]
    fn app_dock_badge_round_trips() {
        round_trip(&AppDockBadgeParams {});
        round_trip(&AppDockBadgeResult {
            label: Some("3".into()),
        });
        round_trip(&AppDockBadgeResult { label: None });
        // The cleared badge is `null`, not an omitted or empty field —
        // the e2e distinguishes "no badge" from "a badge reading ''".
        let cleared = serde_json::to_string(&AppDockBadgeResult { label: None }).unwrap();
        assert_eq!(cleared, r#"{"label":null}"#);
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppDockBadgeParams>(bad).is_err());
    }

    #[test]
    fn app_cli_link_round_trips() {
        round_trip(&AppCliLinkParams {
            action: "install".into(),
        });
        round_trip(&AppCliLinkResult {
            state: "installed".into(),
            label: "Uninstall 'roostctl' Command".into(),
            link: Some("/usr/local/bin/roostctl".into()),
            target: None,
            source: Some("/Applications/Roost.app/Contents/Resources/bin/roostctl".into()),
            bundled: true,
            outcome: "created".into(),
            message: "Installed".into(),
            command: None,
            path_line: None,
        });
        assert!(serde_json::from_str::<AppCliLinkParams>(r#"{"action":"x","extra":1}"#).is_err());
    }

    #[test]
    fn app_secure_input_round_trips() {
        round_trip(&AppSecureInputParams {});
        round_trip(&AppSecureInputResult {
            desired: true,
            owned: true,
            indicator: true,
            manual: false,
            auto: true,
            app_active: true,
            password_input: true,
        });
        round_trip(&AppSecureInputResult::default());
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppSecureInputParams>(bad).is_err());
    }

    #[test]
    fn the_notification_raise_ops_round_trip_in_their_documented_spellings() {
        let with_token: AppNotificationActivateParams =
            serde_json::from_value(json!({"tab_id": "h3.7", "token": "t-1"})).unwrap();
        assert_eq!(with_token.tab_id, WireTabRef::Host { host: 3, tab: 7 });
        assert_eq!(with_token.token.as_deref(), Some("t-1"));
        let bare: AppNotificationActivateParams =
            serde_json::from_value(json!({"tab_id": "7"})).unwrap();
        assert_eq!(bare.token, None, "a click without a token omits it");
        assert_eq!(serde_json::to_value(&bare).unwrap(), json!({"tab_id": "7"}));
        assert!(serde_json::from_value::<AppNotificationActivateParams>(
            json!({"tab_id": "7", "extra": 1})
        )
        .is_err());

        assert_eq!(
            serde_json::to_value(AppLastActivationResult::default()).unwrap(),
            json!({"outcome": null, "token": null, "activation_global": null}),
            "nothing settled yet reads as nulls, never as missing keys"
        );
        for (outcome, spelling) in [
            (ActivationOutcome::Activated, "activated"),
            (ActivationOutcome::NoGlobal, "no-global"),
            (ActivationOutcome::NotWayland, "not-wayland"),
            (ActivationOutcome::NoToken, "no-token"),
            (ActivationOutcome::Failed, "failed"),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), json!(spelling));
            round_trip(&AppLastActivationResult {
                outcome: Some(outcome),
                token: Some("t-1".into()),
                activation_global: Some(false),
            });
        }
        round_trip(&AppLastActivationParams {});
    }

    #[test]
    fn app_menu_dump_round_trips() {
        round_trip(&AppMenuDumpParams {});
        round_trip(&AppMenuDumpResult {
            menus: vec![MenuDump {
                title: "File".into(),
                items: vec![
                    MenuItemDump {
                        title: "New Tab".into(),
                        key_equivalent: "t".into(),
                        modifiers: vec!["super".into()],
                        enabled: true,
                        state: "off".into(),
                        separator: false,
                        action: Some("new_tab".into()),
                    },
                    MenuItemDump {
                        title: String::new(),
                        key_equivalent: String::new(),
                        modifiers: vec![],
                        enabled: true,
                        state: "off".into(),
                        separator: true,
                        action: None,
                    },
                ],
            }],
        });
        round_trip(&AppMenuDumpResult::default());
        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppMenuDumpParams>(bad).is_err());
    }

    #[test]
    fn app_menu_activate_round_trips() {
        round_trip(&AppMenuActivateParams {
            path: vec!["File".into(), "New Tab".into()],
        });
        round_trip(&AppMenuActivateParams { path: vec![] });
        let bad = r#"{"path":["File"],"extra":"x"}"#;
        assert!(serde_json::from_str::<AppMenuActivateParams>(bad).is_err());
    }

    #[test]
    fn app_update_status_round_trips() {
        round_trip(&AppUpdateStatusParams {});
        round_trip(&AppUpdateCheckParams {});
        round_trip(&AppUpdateStatusResult {
            framework_loaded: true,
            updater: "started".into(),
            reason: None,
            check_id: 3,
            last_check: Some(UpdateCheckDump {
                outcome: "found".into(),
                version: Some("99.0.0".into()),
                detail: None,
            }),
        });
        round_trip(&AppUpdateStatusResult {
            framework_loaded: false,
            updater: "unavailable".into(),
            reason: Some("dlopen(...) failed".into()),
            check_id: 0,
            last_check: None,
        });
        round_trip(&AppUpdateStatusResult::default());

        // The bare-binary shape the e2e asserts on: `null` is how a
        // never-checked updater differs from one whose check reported
        // nothing, so the distinction has to survive the wire.
        let never_checked = serde_json::to_value(&AppUpdateStatusResult {
            framework_loaded: false,
            updater: "unavailable".into(),
            reason: Some("no framework".into()),
            check_id: 0,
            last_check: None,
        })
        .unwrap();
        assert_eq!(never_checked["last_check"], serde_json::Value::Null);

        for bad in [r#"{"extra":"x"}"#, r#"{"foo":1}"#] {
            assert!(serde_json::from_str::<AppUpdateStatusParams>(bad).is_err());
            assert!(serde_json::from_str::<AppUpdateCheckParams>(bad).is_err());
        }
    }

    #[test]
    fn app_notification_status_round_trips() {
        round_trip(&AppNotificationStatusParams {});
        // Deliberately never a fixture with `authorized: true` — CI's
        // TCC authorization state is unknowable, and this wire-format
        // test is the wrong place to normalize asserting it.
        let available = AppNotificationStatusResult {
            backend: "available".into(),
            reason: None,
            authorized: false,
        };
        round_trip(&available);
        // A `reason`-less status serializes the field as null, not an
        // omitted field — the wire shape ipc.md documents.
        assert_eq!(
            serde_json::to_value(&available).unwrap()["reason"],
            serde_json::Value::Null
        );
        round_trip(&AppNotificationStatusResult {
            backend: "unavailable".into(),
            reason: Some("not running from an app bundle".into()),
            authorized: false,
        });
        round_trip(&AppNotificationStatusResult::default());

        let bad = r#"{"extra":"x"}"#;
        assert!(serde_json::from_str::<AppNotificationStatusParams>(bad).is_err());
    }

    #[test]
    fn host_action_params_default_to_unconfirmed() {
        let bare: HostActionParams = serde_json::from_str(r#"{"id":"h"}"#).unwrap();
        assert!(!bare.confirm);
        let confirmed = HostActionParams {
            id: "h".into(),
            confirm: true,
        };
        round_trip(&confirmed);
        assert_eq!(
            serde_json::to_value(&confirmed).unwrap(),
            serde_json::json!({"id": "h", "confirm": true})
        );
        assert!(serde_json::from_str::<HostActionParams>(r#"{"id":"h","force":true}"#).is_err());
        round_trip(&HostActionResult { accepted: true });
    }

    #[test]
    fn host_status_round_trips() {
        round_trip(&HostStatusParams::default());
        round_trip(&HostStatusParams {
            id: Some("3f9a2b7c1d4e4f5a".into()),
        });
        // The all-hosts form is a bare `{}` on the wire, not
        // `{"id": null}` — the op's default is "every host".
        assert_eq!(
            serde_json::to_value(HostStatusParams::default()).unwrap(),
            serde_json::json!({})
        );

        let armed = HostStatus {
            id: "3f9a2b7c1d4e4f5a".into(),
            label: "workbox".into(),
            target: "ssh://workbox".into(),
            last_connected: Some("2026-09-01T17:40:02Z".into()),
            generation: 3,
            state: host_state::DISCONNECTED.into(),
            reason: Some("reconnecting in 8s (3/10)".into()),
            detail: None,
            rollup: Some("disconnected — reconnecting in 8s (3/10)".into()),
            retry: Some(RetrySchedule {
                delay_ms: 8_000,
                attempt: Some(3),
                budget: Some(10),
                armed_at: Some("2026-09-01T18:02:11Z".into()),
                reason: Some(
                    "connecting to workbox failed: ssh: connect to host workbox port 22: \
                     Connection refused"
                        .into(),
                ),
            }),
            payload_kind: None,
            connect: None,
            tabs: 0,
            update: None,
        };
        round_trip(&armed);
        // #399: `reason` says *why* the rung is armed while the band's
        // own `reason` says how long — the two are different sentences
        // in the same payload on purpose.
        assert_ne!(
            armed.reason.as_deref(),
            armed.retry.as_ref().unwrap().reason.as_deref()
        );
        round_trip(&HostStatusResult { hosts: vec![armed] });
        round_trip(&HostStatusResult::default());

        // Every optional is omitted rather than nulled, so a host that
        // has never connected is the registry fields, the counters and
        // the state — `tabs` among them, serialized at `0` rather than
        // dropped.
        let never = HostStatus {
            id: "a1b2c3d4e5f60718".into(),
            label: "shed".into(),
            target: "localhost".into(),
            state: host_state::DISCONNECTED.into(),
            ..HostStatus::default()
        };
        round_trip(&never);
        assert_eq!(
            serde_json::to_value(&never).unwrap(),
            serde_json::json!({
                "id": "a1b2c3d4e5f60718",
                "label": "shed",
                "target": "localhost",
                "generation": 0,
                "state": "disconnected",
                "tabs": 0,
            })
        );

        // A host attached in the `vt` fallback is the only place that
        // shows: the kind rides beside the state, and the never-attached
        // host above proves the key is omitted rather than nulled.
        let fallback = HostStatus {
            state: host_state::CONNECTED.into(),
            payload_kind: Some(AttachPayloadKind::VT.to_string()),
            ..never.clone()
        };
        round_trip(&fallback);
        assert_eq!(
            serde_json::to_value(&fallback).unwrap()["payload_kind"],
            AttachPayloadKind::VT
        );

        // `connect` is the whole live prologue, so the object is present
        // exactly while the connection is — the `never` host above
        // proves it is omitted, not nulled, when there is none.
        let resumed = HostStatus {
            state: host_state::CONNECTED.into(),
            connect: Some(HostConnectStatus {
                session_id: "5c1f0e2d3a4b5c6d".into(),
                reduced_fidelity: true,
                resumed: true,
                from_revision: Some(4_312),
            }),
            tabs: 5,
            ..never.clone()
        };
        round_trip(&resumed);
        assert_eq!(
            serde_json::to_value(&resumed).unwrap()["connect"],
            serde_json::json!({
                "session_id": "5c1f0e2d3a4b5c6d",
                "reduced_fidelity": true,
                "resumed": true,
                "from_revision": 4_312,
            })
        );

        // Plan 076 D7: `update` is omitted, never null, without identity
        // facts, and inside it every optional field is omitted too.
        assert!(serde_json::to_value(&resumed)
            .unwrap()
            .get("update")
            .is_none());
        let staged = HostStatus {
            update: Some(HostUpdateStatus {
                state: host_update_state::STAGED.into(),
                blocked: None,
                session: BuildStatus {
                    version: "0.0.21".into(),
                    ..BuildStatus::default()
                },
                client: BuildStatus {
                    version: "0.0.22".into(),
                    dev: true,
                    sha: Some("a1b2c3d".into()),
                },
                staged: None,
                restart: HostRestartStatus {
                    offered: true,
                    why: None,
                    target: Some(RestartTargetStatus {
                        version: "0.0.22".into(),
                        dev: false,
                        sha: None,
                        source: "bundled".into(),
                    }),
                },
                action: None,
            }),
            ..resumed.clone()
        };
        round_trip(&staged);
        assert_eq!(
            serde_json::to_value(&staged).unwrap()["update"],
            serde_json::json!({
                "state": "staged",
                "session": {"version": "0.0.21"},
                "client": {"version": "0.0.22", "dev": true, "sha": "a1b2c3d"},
                "restart": {
                    "offered": true,
                    "target": {"version": "0.0.22", "source": "bundled"},
                },
            })
        );
        // An ssh host's installed build rides beside a restart that
        // cannot run it.
        let installed = HostUpdateStatus {
            staged: Some(BuildStatus {
                version: "0.0.23".into(),
                ..BuildStatus::default()
            }),
            restart: HostRestartStatus {
                offered: false,
                why: Some("incompatible".into()),
                target: None,
            },
            ..staged.update.clone().unwrap()
        };
        round_trip(&installed);
        let wire = serde_json::to_value(&installed).unwrap();
        assert_eq!(wire["staged"], serde_json::json!({"version": "0.0.23"}));
        assert_eq!(
            wire["restart"],
            serde_json::json!({"offered": false, "why": "incompatible"})
        );
        let blocked = HostUpdateStatus {
            state: host_update_state::SESSION_NEWER.into(),
            blocked: Some(true),
            restart: HostRestartStatus {
                offered: false,
                why: Some("older".into()),
                target: None,
            },
            ..HostUpdateStatus::default()
        };
        round_trip(&blocked);
        let wire = serde_json::to_value(&blocked).unwrap();
        assert_eq!(wire["blocked"], true);
        assert!(wire.get("action").is_none());
        let acting = HostUpdateStatus {
            action: Some(HostActionStatus {
                kind: host_action_kind::RESTART.into(),
                phase: host_action_phase::FAILED.into(),
                message: Some("the session changed; check again".into()),
            }),
            ..blocked.clone()
        };
        round_trip(&acting);
        assert_eq!(
            serde_json::to_value(&acting).unwrap()["action"],
            serde_json::json!({
                "kind": "restart",
                "phase": "failed",
                "message": "the session changed; check again",
            })
        );
        assert_eq!(
            wire["restart"],
            serde_json::json!({"offered": false, "why": "older"})
        );

        // A fresh snapshot resumed from nothing, so the fence is omitted
        // rather than reported as a revision the session never attested.
        let fresh = HostConnectStatus {
            session_id: "5c1f0e2d3a4b5c6d".into(),
            reduced_fidelity: false,
            resumed: false,
            from_revision: None,
        };
        round_trip(&fresh);
        assert_eq!(
            serde_json::to_value(&fresh).unwrap(),
            serde_json::json!({
                "session_id": "5c1f0e2d3a4b5c6d",
                "reduced_fidelity": false,
                "resumed": false,
            })
        );

        // Localhost's own retry knows a delay and nothing else — the
        // new `reason` is omitted here exactly as the other three are.
        let local_retry = serde_json::to_value(RetrySchedule {
            delay_ms: 250,
            ..RetrySchedule::default()
        })
        .unwrap();
        assert_eq!(local_retry, serde_json::json!({"delay_ms": 250}));

        // An ssh rung armed by a bare EOF: the numbers without a family.
        // The first rung of an outage normally looks like this.
        let bare_eof = serde_json::to_value(RetrySchedule {
            delay_ms: 1_000,
            attempt: Some(1),
            budget: Some(10),
            armed_at: Some("2026-09-01T18:02:11Z".into()),
            reason: None,
        })
        .unwrap();
        assert_eq!(
            bare_eof,
            serde_json::json!({
                "delay_ms": 1_000, "attempt": 1, "budget": 10,
                "armed_at": "2026-09-01T18:02:11Z",
            })
        );

        for bad in [r#"{"extra":"x"}"#, r#"{"id":"a","extra":1}"#] {
            assert!(
                serde_json::from_str::<HostStatusParams>(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn app_selected_tab_id_round_trips() {
        round_trip(&AppSelectedTabIdParams {});
        round_trip(&AppSelectedTabIdResult { tab_id: 42 });
        round_trip(&AppSelectedTabIdResult { tab_id: 0 });
    }

    #[test]
    fn response_ok_and_err_envelopes_round_trip() {
        let ok = Response::ok(7, serde_json::json!({"status": "ok"}));
        round_trip(&ok);
        let err = Response::err(7, "unknown-op", "no such op: foo");
        round_trip(&err);
    }

    #[test]
    fn event_envelope_is_permissive_to_unknown_top_level_fields() {
        // EventEnvelope is server→client only; clients should ignore
        // unknown top-level fields so the server can add new fields
        // forward-compatibly. Server-side strictness lives on the
        // request path, not here.
        let extra = r#"{"event":"tab.opened","data":{},"extra":1}"#;
        let parsed: EventEnvelope = serde_json::from_str(extra).unwrap();
        assert_eq!(parsed.event, "tab.opened");
    }

    /// A server older than `local_backend` never sends it, and is always
    /// in-process. The client has to read that reply anyway, so both
    /// fields default rather than fail.
    #[test]
    fn an_identify_without_the_local_backend_fields_still_decodes() {
        let older = r#"{
            "socket_path": "/Users/me/Library/Caches/Roost/roost.sock",
            "pid": 12345,
            "active_project_id": "1",
            "active_tab_id": "3",
            "app_label": "Roost",
            "app_id": "ai.stridelabs.Roost",
            "ui_version": "0.7.0",
            "protocol_version": 1
        }"#;
        let parsed: IdentifyResult = serde_json::from_str(older).expect("decode");
        assert_eq!(parsed.local_backend, LocalBackendMode::InProcess);
        assert_eq!(parsed.local_session_socket, None);
        // Re-encoding adds `local_backend` but still omits the socket:
        // an in-process reply is the older shape plus one field a
        // client ignores, which is the additive direction the matrix in
        // `docs/reference/ipc-compatibility.md` allows for free.
        let json = serde_json::to_value(&parsed).unwrap();
        assert_eq!(json["local_backend"], "in-process");
        assert!(json.get("local_session_socket").is_none());
        // Same rule for the switch phase: an idle UI's reply is the
        // older shape, so a recorded vector stays byte-identical.
        assert_eq!(parsed.local_backend_switch, None);
        assert!(json.get("local_backend_switch").is_none());
        // And for plan 066's two: absent, not empty.
        assert_eq!(parsed.ops, None);
        assert_eq!(parsed.instance_id, None);
        assert!(json.get("ops").is_none());
        assert!(json.get("instance_id").is_none());
    }
}
