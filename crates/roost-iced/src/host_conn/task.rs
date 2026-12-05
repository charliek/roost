//! The connection owner: one task per connected host, running on the
//! app's engine runtime.
//!
//! It holds three things a UI thread must never hold — a control
//! `IpcClient`, a subscribed `EventStream`, and the authoritative
//! workspace mirror it fences against — and publishes onto the engine
//! feed. Nothing here touches libghostty or Iced; per CLAUDE.md's
//! threading table a background task only moves data.
//!
//! The order of the prologue is the wire contract, not a preference
//! (`ipc.md` #session-sockets): `session.identify` → the compatibility
//! gate → `session.set_theme` → subscribe → `tab.list`. The theme lands
//! **before any attach** (plan 037 §3.6) — see
//! [`super::queue::HostOps::attach_permit`] for how a dial that has no
//! control leg of its own still lands behind it — and the snapshot is
//! taken **after** the subscribe so the ack's revision is a floor the
//! snapshot can be fenced against.
//!
//! ## The seam C5 fills
//!
//! Attaching a tab is a *fourth* connection per attached tab: a
//! [`roost_ipc::client::DataConnection`] that negotiates itself, taking
//! only a place in this task's queue on the way
//! ([`super::queue::HostOps::attach_permit`]). C4 deliberately builds
//! none of it: the decoder is main-thread-only, so the data path's shape
//! is C5's to choose. What C4 guarantees it is a live control client, an
//! ordered queue to take that place in, and a mirror that already knows
//! which tabs exist.

use std::path::{Path, PathBuf};

use roost_ipc::session_version::BuildId;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use roost_ipc::client::{ClientError, EventFrame, EventStream, IpcClient, ServerCode};
use roost_ipc::messages::{
    ops, ClientHelloParams, EventBatch, OscColorsParams, SessionIdentify, SessionIdentifyParams,
    SessionSetThemeParams, TabListResult,
};
use roost_ipc::session_launch::{self, FirstProject};
use roost_ui_model::keys::HostId;
use tokio::sync::mpsc;

use super::mirror::{HostMirror, SharedMirror};
use super::queue::{self, HostIntent, HostOpError, OpFault};
use super::state::{
    check_compatibility, ConnectFacts, HostConnState, HostStateMachine, HostTransport, ResumeFacts,
};
use super::upload::Uploads;
use super::{HostIdMinter, HostWorkspaceEvent};
use crate::engine_feed::{EngineFeed, EngineFeedSender};
pub(crate) use roost_client::task::{scale, Shutdown};

/// How an attempt treats a socket that is not there.
///
/// A daemon is started by an explicit Connect, and — since plan 063 §D5
/// — by the launch-time dial of *the slot* under `local-backend =
/// session`, which is not a host the user opted into but where this
/// window's own tabs live. Launch-time auto-reconnect for every other
/// host is connect-if-present (plan 037 §3.2). The mode is consumed by
/// the first attempt: every retry after it is a plain dial, except the
/// slot's [`Self::Respawn`] when its session is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectMode {
    /// Probe; an absent socket is a plain disconnected state, no daemon.
    IfPresent,
    /// Probe; an absent socket runs the shared spawn ladder.
    SpawnIfMissing,
    /// [`Self::SpawnIfMissing`], except the daemon it starts is told
    /// **not** to seed itself a first project
    /// ([`session_launch::FirstProject::Withheld`], plan 063 §D8 phase
    /// 1).
    ///
    /// A separate mode rather than a flag beside one, because it is the
    /// same question this enum already answers — what this attempt does
    /// about an absent socket — and the only caller is a switch whose
    /// replay lands on that session a moment later: the forward switch,
    /// or §D5's launch-time migration, which is that same replay run at
    /// startup. Every other spawn seeds, including a launch-time dial of
    /// the very same slot with no migration to run.
    SpawnUnseeded,
    /// A retry of the slot whose session went away without a word — a
    /// crash, a `kill -9` — and left nothing listening: start it again
    /// from the launch ladder, seeded as a launch is, so it reopens its
    /// saved layout as fresh shells. Never chosen by a caller; only
    /// [`Respawns::retry`] picks it. A restart's [`SpawnPin`] does not
    /// apply: it is lifted when the restart ends, and no respawn is
    /// allowed while one is running ([`RespawnSlot`]).
    Respawn,
    /// Dial straight away. What a non-localhost host always does — there
    /// is no local socket to probe and nothing this client could spawn.
    Dial,
}

/// Which saved host's session this window starts again when a
/// connection to it is lost without a word.
///
/// The app names the slot here while it may do that
/// (`App::sync_session_respawn`), and every connection task reads it
/// when it decides how to retry — so a backend switch, a Restart Session
/// or a change of slot takes effect at a running task's next retry, not
/// only at its next connect.
#[derive(Debug, Clone, Default)]
pub(crate) struct RespawnSlot(Arc<Mutex<Option<String>>>);

impl RespawnSlot {
    /// Name `host`, or nobody. `true` when that changed the answer.
    pub(crate) fn set(&self, host: Option<&str>) -> bool {
        let mut named = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if named.as_deref() == host {
            return false;
        }
        *named = host.map(str::to_string);
        true
    }

    fn names(&self, host: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_deref()
            == Some(host)
    }
}

/// How many times in a row the slot's session is started again before
/// the task stops and says so, rather than restarting one that cannot
/// stay up for ever.
const MAX_RESPAWNS: u32 = 3;

/// How long a session has to stay connected for its loss to start the
/// count over: one that dies once a day is started again every time.
const RESPAWN_STABLE: Duration = Duration::from_secs(60);

/// What the next retry of a lost connection does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Dial,
    Respawn,
    /// The session was started again [`MAX_RESPAWNS`] times and none of
    /// them stayed up: settle, so the window says it cannot start it.
    GiveUp,
}

/// The respawns one connection task has spent.
#[derive(Debug, Default)]
struct Respawns {
    spent: u32,
}

impl Respawns {
    /// A connection that reached a session ended after `served`.
    fn served(&mut self, served: Duration) {
        if served >= RESPAWN_STABLE {
            self.spent = 0;
        }
    }

    /// The next retry, given whether this window may start the session
    /// again and whether something already answers its socket.
    ///
    /// A socket that answers is dialed whoever is behind it — a session
    /// started by hand, or one still coming up — and costs nothing: only
    /// a respawn is counted, so a hung session is redialed as any other
    /// drop is rather than spending the count on attempts that start
    /// nothing. The launch ladder's own locks are what keep a respawn
    /// from starting a second session beside a live one.
    fn retry(&mut self, allowed: bool, socket_live: bool) -> Retry {
        if !allowed || socket_live {
            return Retry::Dial;
        }
        if self.spent >= MAX_RESPAWNS {
            return Retry::GiveUp;
        }
        self.spent += 1;
        Retry::Respawn
    }
}

/// The band line and detail a task that gave up respawning settles on.
fn respawns_exhausted(last_loss: &str) -> (String, String) {
    let bin = session_launch::BIN_NAME;
    (
        format!("{bin} could not be restarted"),
        format!(
            "{bin} was started again {MAX_RESPAWNS} times and none of them stayed up for {}s; \
             the last loss: {last_loss}",
            RESPAWN_STABLE.as_secs()
        ),
    )
}

/// Where a reconnect picks a session's event stream back up: the
/// session it was fenced against, and the mirror holding that fence.
///
/// The fence itself is deliberately **not** a field. It is
/// `mirror.read().revision` read at the moment the resume is offered —
/// a number copied when the checkpoint was made could be behind by
/// however much the mirror's writer applied in between, and asking a
/// session to replay commits the mirror already has is how a batch gets
/// applied twice.
pub(crate) struct Resume {
    pub(crate) session_id: String,
    pub(crate) mirror: Arc<SharedMirror>,
}

impl Resume {
    /// The same checkpoint, on a handle nobody else can write.
    ///
    /// **A checkpoint handed to a task that does not exist yet must be
    /// frozen.** A replaced connection is only *signalled* to stop
    /// (`HostConn::drop` notifies and aborts asynchronously), so it can
    /// still apply commit `N+1` to the handle it holds after the
    /// replacement has read the fence `N`. Were that the same handle,
    /// the session's replay of `N+1` would arrive at a mirror already
    /// past it, [`SharedMirror::apply_batch`] would discard it as
    /// already applied, and the envelopes it carried — a
    /// `notification.fired` from the gap — would never be published.
    /// A frozen copy cannot be advanced by the writer that is leaving.
    ///
    /// The copy is the workspace mirror, projects and tab rows, which is
    /// cheap by construction.
    pub(crate) fn freeze(&self) -> Resume {
        Resume {
            session_id: self.session_id.clone(),
            mirror: self.mirror.detached(),
        }
    }
}

/// Takes the mirror's `password_input` down on every exit from
/// `Connected` (plan 074 §D2): a `Drop`, for the same reason the upload
/// lane is — the loop's future can be dropped by [`run`]'s grace timer,
/// and that runs no code after the `await`.
struct SuspendsPasswordInput(Arc<SharedMirror>);

impl Drop for SuspendsPasswordInput {
    fn drop(&mut self) {
        self.0.read().suspend_password_input();
    }
}

/// Everything one connection task needs, fixed for its lifetime.
pub(crate) struct ConnectionConfig {
    /// The saved host's stable id (`HostSnapshot.id`), for logs.
    pub(crate) host: String,
    pub(crate) label: String,
    pub(crate) socket: PathBuf,
    /// How this host is reached. Gates the spawn ladder and the
    /// auto-retry policy (both localhost-only), and decides what the
    /// build-mismatch dialog can offer.
    pub(crate) transport: HostTransport,
    /// Which of the saved host's connections this task is. Every
    /// incarnation it mints is registered under it, so the app can tell
    /// this task's publications from a replaced task's.
    pub(crate) generation: u64,
    /// The incarnation an explicit reconnect displaced, if any — seeds
    /// the first attempt's `Connecting { previous }` so consumers purge
    /// the dead incarnation's state exactly as they do for this task's
    /// own later retries.
    pub(crate) supersedes: Option<HostId>,
    pub(crate) mode: ConnectMode,
    /// Where this host's last connection left the event stream, if it
    /// reached one — seeded by the set for **every** cause, because
    /// what it describes is the session rather than who asked to dial
    /// it. `None` until some connection has reached a session.
    ///
    /// Frozen by [`Resume::freeze`] on the way in; see why there.
    pub(crate) resume: Option<Resume>,
    /// This session's pinned libghostty identity, compared exactly.
    pub(crate) client_build: String,
    /// What [`open_control`] says `client.hello` with.
    pub(crate) client: ClientHelloParams,
    /// The client's terminal palette, re-read on every (re)connect so a
    /// theme changed while disconnected is the one the session gets.
    pub(crate) theme: Arc<Mutex<OscColorsParams>>,
    /// The UI's handle on this host's upload lane. Filled at every
    /// `Connected` edge and emptied on every way out of one — see
    /// [`Uploads::open`] and [`serve`].
    pub(crate) uploads: Uploads,
    /// What fences a granted attach permit once the worker has moved on.
    /// Held open across exactly the same edge as the lane above — see
    /// [`queue::Serving`].
    pub(crate) serving: queue::Serving,
    /// A restart's target (plan 076 D8): when set, every spawn this task
    /// makes runs exactly this binary, re-identified right before it
    /// runs, and a missing or changed one fails the attempt instead of
    /// falling back to the launch ladder.
    pub(crate) spawn_bin: Option<SpawnPin>,
    /// Whether this host's session may be started again when it is lost;
    /// read at every retry. Only ever names a localhost slot.
    pub(crate) respawn: RespawnSlot,
}

/// The binary a restart agreed to run, and the build it identified as.
#[derive(Debug, Clone)]
pub(crate) struct SpawnPin {
    pub(crate) path: PathBuf,
    pub(crate) identity: BuildId,
    pub(crate) launches: LaunchGate,
}

/// The launches a restart's pin has out, shared by every connection
/// that carries the pin, and whether the restart still wants any.
///
/// A launcher outlives the attempt that started it (see
/// [`pinned_spawn`]), so a restart given up on part-way cannot simply
/// forget its pin: [`Self::revoke`] stops any further launch and says
/// whether one is still out, and the last one out reports
/// [`crate::app::session_actions::ActionEvent::LaunchSettled`] when it
/// is done.
#[derive(Clone)]
pub(crate) struct LaunchGate {
    state: Arc<Mutex<LaunchState>>,
    saved_id: String,
    generation: u64,
    feed: EngineFeedSender,
}

#[derive(Debug, Default)]
struct LaunchState {
    revoked: bool,
    in_flight: usize,
}

impl std::fmt::Debug for LaunchGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchGate")
            .field("state", &self.state)
            .field("saved_id", &self.saved_id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl LaunchGate {
    /// `generation` is the restart's claim, which the settle names.
    pub(crate) fn new(saved_id: &str, generation: u64, feed: EngineFeedSender) -> Self {
        Self {
            state: Arc::default(),
            saved_id: saved_id.to_string(),
            generation,
            feed,
        }
    }

    /// One launch, unless the restart has given up.
    fn begin(&self) -> Option<LaunchGuard> {
        let mut state = self.state.lock().expect("launch gate");
        if state.revoked {
            return None;
        }
        state.in_flight += 1;
        Some(LaunchGuard(self.clone()))
    }

    #[cfg(test)]
    pub(crate) fn begin_for_test(&self) -> impl Drop {
        self.begin().expect("an open gate")
    }

    /// No launch starts from now on. `true` while one is still out.
    pub(crate) fn revoke(&self) -> bool {
        let mut state = self.state.lock().expect("launch gate");
        state.revoked = true;
        state.in_flight > 0
    }
}

/// One launch out; dropped when its launcher has been reaped.
struct LaunchGuard(LaunchGate);

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        let gate = &self.0;
        let settled = {
            let mut state = gate.state.lock().expect("launch gate");
            state.in_flight -= 1;
            state.in_flight == 0
        };
        if settled {
            gate.feed.send(EngineFeed::HostAction(Box::new(
                crate::app::session_actions::ActionEvent::LaunchSettled {
                    saved_id: gate.saved_id.clone(),
                    generation: gate.generation,
                },
            )));
        }
    }
}

/// A single control-plane leg's budget.
pub(crate) fn leg() -> Duration {
    session_launch::IPC_TIMEOUT.mul_f64(scale())
}

/// What `session.set_agent_hooks` gets instead of [`leg`].
///
/// Every other control-plane op is a lookup or a workspace mutation.
/// This one runs a real install on the far side — up to five agents'
/// config files, under an advisory `flock`, on a `$HOME` that is often
/// NFS-mounted on exactly the kind of box people keep host sessions on.
const AGENT_HOOKS_TIMEOUT: Duration = Duration::from_secs(15);

/// How long one queued op may take on the wire.
///
/// A timeout still drops the connection, for the reason every other one
/// does: `IpcClient` is strictly sequential, so abandoning a request
/// mid-flight would leave its reply on the stream to be read as the next
/// op's. That is why this budget is generous rather than lenient — the
/// point is that a slow ensure never reaches it.
fn op_budget(op: &str) -> Duration {
    if op == ops::SESSION_SET_AGENT_HOOKS {
        AGENT_HOOKS_TIMEOUT.mul_f64(scale())
    } else {
        leg()
    }
}

/// What an explicit Connect gives a spawned daemon: the ladder's own
/// defaults, which are derived from the daemon's waits rather than from
/// how patient this particular client feels.
const SPAWN_VERDICT_BUDGET: Duration = session_launch::DEFAULT_VERDICT_BUDGET;
const SPAWN_CONFIRM_BUDGET: Duration = session_launch::DEFAULT_CONFIRM_BUDGET;

/// Test seam: [`SPAWN_CONFIRM_BUDGET`] in milliseconds, before the
/// timeout scale. A launcher that dies on start spends the whole confirm
/// before its slot can say so, so a lane about what the slot says then
/// waits it out on every launch; a shorter one still has to expire first.
const SPAWN_CONFIRM_BUDGET_MS_ENV: &str = "ROOST_TEST_SPAWN_CONFIRM_BUDGET_MS";

/// [`SPAWN_CONFIRM_BUDGET`], or its test override.
fn spawn_confirm_budget() -> Duration {
    use super::reconnect::{parse_millis, test_override};
    parse_millis(
        test_override(SPAWN_CONFIRM_BUDGET_MS_ENV).as_deref(),
        SPAWN_CONFIRM_BUDGET,
    )
}

/// How long a restart's launch that ended without a serving session is
/// still counted as out: `roost-session`'s own readiness budget
/// (`PARENT_READY_TIMEOUT`). A launcher that gave up waiting leaves its
/// daemon starting, and that daemon may yet bind; until the socket
/// answers or this passes, nobody can say it will not.
const DAEMON_START_GRACE: Duration = Duration::from_secs(30);

/// How long a disconnected task may keep unwinding before it stops
/// waiting for anything at all.
///
/// This is what lets `HostConn::drop` signal instead of aborting: the
/// task always reaches its final flush, and it always reaches it soon.
/// Every wait inside the connection loop is either a `shutdown` arm or
/// bounded by [`leg`], so the grace is a backstop rather than the normal
/// path — but a backstop that answers the queue, which an abort does
/// not.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// Frames a subscribed connection may buffer before its pump waits.
/// Backpressure here is correct: the session closes a subscriber that
/// stops reading, and the drain side is the UI, which is fast.
const EVENT_PUMP_DEPTH: usize = 64;

/// The pumped end of a subscription: a frame, or the error that ended
/// the stream.
type EventRx = mpsc::Receiver<Result<EventFrame, ClientError>>;

/// Why one attempt ended.
#[derive(Debug)]
enum AttemptError {
    /// The compatibility gate refused. Terminal — the upgrade flow.
    Incompatible(Box<super::state::BuildMismatch>),
    /// The session said it is going away, with the wire's reason.
    Stopping(String),
    /// Transport or refusal. Retryable where policy allows.
    Transport(String),
    /// The localhost launch ladder could not produce a daemon, and no
    /// retry could. Terminal — see [`spawn_failure`].
    Unrecoverable { reason: String, detail: String },
}

impl From<ClientError> for AttemptError {
    fn from(error: ClientError) -> Self {
        match error.server_code() {
            Some(ServerCode::ShuttingDown) => AttemptError::Stopping("stop".into()),
            _ => AttemptError::Transport(error.to_string()),
        }
    }
}

/// A failed attempt ends the round exactly as a failed *serve* does, so
/// it is spelled as one and the loop has a single ending to handle.
impl From<AttemptError> for ConnEnd {
    fn from(error: AttemptError) -> Self {
        match error {
            AttemptError::Incompatible(mismatch) => ConnEnd::Incompatible(mismatch),
            AttemptError::Stopping(reason) => ConnEnd::Stopping(reason),
            AttemptError::Transport(reason) => ConnEnd::Dropped(reason),
            AttemptError::Unrecoverable { reason, detail } => ConnEnd::Settled { reason, detail },
        }
    }
}

/// Which rung of the localhost launch ladder failed, as
/// [`spawn_failure`] classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnStage {
    /// [`session_launch::locate_session_binary`] — no rung found a
    /// binary, or an explicit `ROOST_SESSION_BIN` was unusable.
    Locate,
    /// Reading the launch cwd.
    Cwd,
    /// [`session_launch::spawn_and_read_verdict_capturing_stderr`] — the
    /// exec itself, the read of the line it prints, or the launcher dying
    /// before it printed one.
    Launch,
    /// The daemon's own [`session_launch::Verdict::Error`].
    Verdict,
    /// [`session_launch::confirm_serving`].
    Confirm,
}

/// Whether a failed spawn is worth dialing again, and what to say.
///
/// | Stage | Verdict | `reason` |
/// |---|---|---|
/// | `Locate` | unrecoverable | `cannot find roost-session` |
/// | `Cwd` | unrecoverable | `roost-session failed to start` |
/// | `Launch`, exec-time io error | unrecoverable | `roost-session failed to start` |
/// | `Launch`, the launcher exited with no verdict | unrecoverable | `roost-session exited early (status N)`, or `(signal N)` |
/// | `Launch`, anything else (verdict timeout, EOF from a live launcher, an over-long line) | transport | *(the error)* |
/// | `Verdict` | unrecoverable | `roost-session failed to start` |
/// | `Confirm` | transport | *(the error)* |
///
/// **Why every exec failure settles**, including the kinds that read as
/// transient (`Interrupted`, a temporary fork failure): `mode` becomes
/// [`ConnectMode::Dial`] after the first attempt, so **no retry can ever
/// spawn again** — it would dial a socket that nothing is left to
/// create, and the dial's generic io error would overwrite this reason
/// every 250 ms forever. Settling is the only honest verdict under that
/// loop, and ↻ Reconnect is the recovery. The one retry that does spawn,
/// the slot's [`ConnectMode::Respawn`], settles on the same rows for the
/// same reason: a binary that cannot run now will not run on the next
/// rung either, and the window's cannot-start notice is the honest
/// answer.
///
/// A launcher that **exited** with no verdict settles for the same
/// reason, once [`launch_session`]'s one confirm has found nothing
/// answering: nothing is left to bind, and a dial would overwrite its
/// status with "no session is running" every few seconds forever.
///
/// The rows that stay retryable are the ones whose daemon may still be
/// on its way to binding — a launcher still alive when its verdict ran
/// out, and a confirm that expired — and a dial is exactly the right
/// retry for those.
///
/// This is the localhost half. The ssh transport's equivalent verdict
/// lives in [`retryable`](super::reconnect::retryable).
///
/// **How `Launch` tells an exec failure from a verdict-read timeout.**
/// [`session_launch::spawn_and_read_verdict_capturing_stderr`] attaches
/// a real `io::Error` as a source exactly once — `Command::spawn`'s,
/// through `with_context`. Every other failure it can return is a bare
/// `anyhow!` string, the read's own io error included
/// ([`session_launch::VerdictRead::Io`] stringifies before it leaves
/// the reader), or a [`session_launch::LauncherExited`]. So an
/// `io::Error` anywhere in the chain *is* the exec, and that stays true
/// only while `VerdictRead::Io` carries a `String`.
///
/// Every settled `reason` is written for the band's ~45 characters, not
/// for the operator — what actually happened travels beside it as
/// `detail`.
fn spawn_failure(stage: SpawnStage, error: &anyhow::Error) -> AttemptError {
    let bin = session_launch::BIN_NAME;
    let detail = format!("{error:#}");
    let reason = match stage {
        SpawnStage::Locate => format!("cannot find {bin}"),
        SpawnStage::Cwd | SpawnStage::Verdict => format!("{bin} failed to start"),
        SpawnStage::Launch if error.chain().any(|cause| cause.is::<std::io::Error>()) => {
            format!("{bin} failed to start")
        }
        SpawnStage::Launch => match launcher_exited(error) {
            Some(exited) => exited_early(exited.status),
            None => return AttemptError::Transport(detail),
        },
        SpawnStage::Confirm => return AttemptError::Transport(detail),
    };
    AttemptError::Unrecoverable { reason, detail }
}

fn exited_early(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    let bin = session_launch::BIN_NAME;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("{bin} exited early (status {code})"),
        (None, Some(signal)) => format!("{bin} exited early (signal {signal})"),
        (None, None) => format!("{bin} exited early"),
    }
}

/// The copy for a socket with nothing behind it — one spelling, shared
/// by the probe that finds it missing and the dial that discovers it.
fn no_session_at(socket: &Path) -> String {
    format!("no session is running at {}", socket.display())
}

/// A dial failed: say what actually happened when we can tell.
///
/// A [`ConnectMode::Dial`] attempt is the *retry* of a localhost
/// connection whose first attempt already reported the honest reason —
/// and `roost_ipc`'s own `io error: No such file` would overwrite it
/// with something that reads like a bug in Roost. `NotFound` and
/// `ConnectionRefused` against the socket mean one thing here, and it is
/// the same thing [`ensure_socket`]'s probe says, so it is said the same
/// way.
///
/// Only in `Dial` mode: the other two modes probed first, so a missing
/// socket after a live probe is a race worth reporting literally.
/// The redial policy is untouched — a session started by hand later
/// still attaches with no ↻.
fn dial_failure(mode: ConnectMode, socket: &Path, error: &roost_ipc::Error) -> AttemptError {
    match (mode, error) {
        (ConnectMode::Dial, roost_ipc::Error::Io(io))
            if matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            AttemptError::Transport(no_session_at(socket))
        }
        _ => AttemptError::Transport(error.to_string()),
    }
}

/// The pump task's lifetime. Dropping this aborts it — on the error
/// path, on cancellation, on a panic, and on [`Live`] going away — so no
/// exit from the prologue can leave a subscribed socket behind. Same
/// footgun `host_conn.rs`'s displaced-establish handles document:
/// dropping an `AbortHandle` on its own aborts nothing.
struct EventPump(tokio::task::AbortHandle);

impl Drop for EventPump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A live, subscribed connection.
struct Live {
    control: IpcClient,
    events: EventRx,
    pump: EventPump,
    /// Shared with the UI: written here, read there. Never copied onto
    /// the feed.
    mirror: Arc<SharedMirror>,
    /// What the prologue learned about the session on the other end.
    /// Published once, right behind the state this connection reached.
    facts: ConnectFacts,
}

impl Live {
    /// Where this connection would be resumed from.
    ///
    /// Unfrozen on purpose, unlike the set's ([`Resume::freeze`]): the
    /// only writer of this handle is the pump this very task drains, so
    /// once the attempt has ended nothing can advance it behind the
    /// next one's back.
    fn checkpoint(&self) -> Resume {
        Resume {
            session_id: self.facts.session_id.clone(),
            mirror: Arc::clone(&self.mirror),
        }
    }

    /// The line a finished prologue writes.
    fn log(&self, config: &ConnectionConfig) {
        tracing::info!(
            host = %config.host,
            label = %config.label,
            session = %self.facts.session_id,
            revision = self.mirror.read().revision,
            resumed = self.facts.resumed.is_some(),
            "connected to host session"
        );
    }
}

/// The task body.
///
/// Two halves, and the split is the queue contract: the connection loop
/// runs until the host reaches a terminal state or the disconnect
/// signal fires, and then — always, on every path including a cancelled
/// one — the queue is closed and everything still on it is answered.
/// A caller awaiting a reply hears `Disconnected`, never a dropped
/// channel.
pub(crate) async fn run(
    config: ConnectionConfig,
    minter: HostIdMinter,
    mut ops_rx: mpsc::Receiver<HostIntent>,
    feed: EngineFeedSender,
    shutdown: Arc<Shutdown>,
) {
    {
        let body = connect_loop(&config, &minter, &mut ops_rx, &feed, &shutdown);
        tokio::pin!(body);
        tokio::select! {
            biased;
            () = &mut body => {}
            () = expired_grace(&shutdown) => {
                tracing::warn!(
                    host = %config.host,
                    "a disconnected host connection did not unwind in time"
                );
            }
        }
    }
    queue::close_and_flush(&mut ops_rx, &HostOpError::Disconnected);
}

/// Resolves [`SHUTDOWN_GRACE`] after a disconnect is requested, and
/// never otherwise.
async fn expired_grace(shutdown: &Shutdown) {
    shutdown.requested().await;
    tokio::time::sleep(SHUTDOWN_GRACE).await;
}

/// Dial, serve, and — where policy allows — dial again.
async fn connect_loop(
    config: &ConnectionConfig,
    minter: &HostIdMinter,
    ops_rx: &mut mpsc::Receiver<HostIntent>,
    feed: &EngineFeedSender,
    shutdown: &Shutdown,
) {
    let mut machine = HostStateMachine::new(config.transport.is_localhost());
    let mut previous: Option<HostId> = config.supersedes;
    let mut mode = config.mode;
    // This task's own checkpoint, taken from every attempt that reached
    // a session and preferred over the one the set seeded, which by then
    // describes a strictly older fence. It saves an in-task retry a trip
    // through the set and nothing more — the two agree by construction.
    //
    // Nothing clears it: every ending that would (`Stopping`, `Settled`,
    // `Incompatible` — the session is gone, unreachable, or must be
    // restarted) also ends this task, and the only ending that loops
    // back here is a `Dropped`, which is the wire and says nothing about
    // the session. The set's copy, which does outlive those, carries the
    // same table as real clearing.
    let mut resume: Option<Resume> = None;
    let mut respawns = Respawns::default();
    // When the connection being served came up, so its loss can tell a
    // session that stayed up from one that keeps dying.
    let mut serving_since: Option<tokio::time::Instant> = None;
    let mut last_loss = String::new();

    loop {
        // Mint (and therefore register the ownership) before anything is
        // published under the id: the drain side resolves the owner off
        // that registration, so a `Connecting` must never land first.
        let incarnation = minter.mint(&config.host, config.generation);
        if !publish_state(feed, incarnation, machine.begin_attempt(previous)) {
            return;
        }
        previous = Some(incarnation);

        let checkpoint = resume.as_ref().or(config.resume.as_ref());
        let dialed = tokio::select! {
            biased;
            () = shutdown.requested() => None,
            outcome = attempt(config, mode, checkpoint) => Some(outcome),
        };
        // Only the first attempt may spawn or probe; a retry dials, unless
        // [`Respawns::retry`] picks a respawn for it below.
        mode = ConnectMode::Dial;

        let ended = match dialed {
            None => ConnEnd::Shutdown,
            Some(Err(error)) => error.into(),
            Some(Ok(live)) => {
                serving_since = Some(tokio::time::Instant::now());
                let _password_input = SuspendsPasswordInput(Arc::clone(&live.mirror));
                // Taken before the connection is served rather than
                // after: both halves of a checkpoint are known the
                // moment the prologue ends, and the fence is read off
                // the handle at use time, so a `Live` that has since
                // been consumed leaves nothing behind.
                resume = Some(live.checkpoint());
                if !publish_workspace(
                    feed,
                    incarnation,
                    HostWorkspaceEvent::Reset(Arc::clone(&live.mirror)),
                ) || !publish_state(feed, incarnation, machine.connected())
                    // Behind the state, never ahead of it: the set files
                    // facts on the connection the state just installed.
                    || !publish_facts(feed, incarnation, live.facts.clone())
                {
                    ConnEnd::FeedClosed
                } else {
                    // The upload lane opens with the incarnation and
                    // closes with it. The guard is what carries "every
                    // exit from `Connected`" (plan 047 §3.3): every
                    // `ConnEnd` arm below, an explicit reconnect and a
                    // `HostConn::drop` (both of which signal `shutdown`,
                    // which `serve` returns on), and the whole loop's
                    // future being dropped by [`run`]'s grace timer —
                    // that last one runs no code, which is why this is a
                    // `Drop` and not a line after the `await`.
                    let _lane = config.uploads.open(config.socket.clone());
                    // The same edge, for the same reason: a permit this
                    // incarnation's worker grants releases a dial that
                    // happens after the answer, and dropping this hold
                    // is what refuses one that arrives too late
                    // ([`queue::AttachPermit::guarding`]).
                    let _serving = config.serving.open(incarnation);
                    serve(config, incarnation, live, ops_rx, feed, shutdown).await
                }
            }
        };

        // The feed being gone means the app is: there is nobody left to
        // tell, and nobody left to hear a flushed intent either.
        if matches!(ended, ConnEnd::FeedClosed) {
            return;
        }
        // Every other ending leaves `Connected`, and an intent behind a
        // dead connection has no way to succeed later (§3.9). A plain
        // flush, not a close: the same handle serves the retry below.
        queue::flush(ops_rx, &HostOpError::Disconnected);

        let delay = match ended {
            // Handled above; the arm is here only for exhaustiveness.
            ConnEnd::FeedClosed => return,
            ConnEnd::Shutdown => {
                publish_state(feed, incarnation, machine.disconnect_requested());
                return;
            }
            ConnEnd::Incompatible(mismatch) => {
                publish_state(feed, incarnation, machine.needs_restart(*mismatch));
                return;
            }
            ConnEnd::Stopping(reason) => {
                tracing::info!(host = %config.host, %reason, "the host session is going away");
                publish_state(feed, incarnation, machine.stopping());
                return;
            }
            ConnEnd::Settled { reason, detail } => {
                // The operator's copy of the launch ladder's rungs: the
                // band has room for `reason` alone, and this is the one
                // place the whole text is written down for a person who
                // is not looking at `roostctl host status`. Before the
                // publish, so a feed that has already gone still logs.
                tracing::warn!(
                    host = %config.host,
                    %reason,
                    detail = %detail,
                    "localhost session cannot start; not retrying"
                );
                publish_state(feed, incarnation, machine.settled(reason, detail));
                return;
            }
            ConnEnd::Dropped(reason) => {
                if let Some(since) = serving_since.take() {
                    respawns.served(since.elapsed());
                }
                last_loss.clone_from(&reason);
                let state = machine.dropped(reason, jitter());
                let retry = state.retry_in();
                if !publish_state(feed, incarnation, state) {
                    return;
                }
                // Manual-reconnect only: the task is done, and an
                // explicit Connect starts a fresh one.
                let Some(delay) = retry else { return };
                delay
            }
        };

        tokio::select! {
            biased;
            () = shutdown.requested() => {
                publish_state(feed, incarnation, machine.disconnect_requested());
                return;
            }
            () = tokio::time::sleep(delay) => {}
        }

        // Asked now rather than at the drop: the slot can have moved, or
        // an action taken the host, while this task was waiting.
        let allowed = config.transport.is_localhost() && config.respawn.names(&config.host);
        let live = allowed && socket_live(&config.socket).await;
        match respawns.retry(allowed, live) {
            Retry::Dial => {}
            Retry::Respawn => {
                tracing::info!(
                    host = %config.host,
                    attempt = respawns.spent,
                    last_loss = %last_loss,
                    "the local session is gone; starting it again"
                );
                mode = ConnectMode::Respawn;
            }
            Retry::GiveUp => {
                let (reason, detail) = respawns_exhausted(&last_loss);
                tracing::warn!(
                    host = %config.host,
                    %reason,
                    detail = %detail,
                    "the local session keeps going away; not starting it again"
                );
                publish_state(feed, incarnation, machine.settled(reason, detail));
                return;
            }
        }
    }
}

/// Dial the session socket.
///
/// Bounded like every other leg. A peer that accepts the connection and
/// then says nothing would otherwise wedge this host in `Connecting` for
/// as long as the process runs.
async fn dial_control(
    config: &ConnectionConfig,
    mode: ConnectMode,
) -> Result<IpcClient, AttemptError> {
    tokio::time::timeout(leg(), IpcClient::connect(&config.socket))
        .await
        .map_err(|_| {
            AttemptError::Transport(format!("dialing {} timed out", config.socket.display()))
        })?
        .map_err(|error| dial_failure(mode, &config.socket, &error))
}

/// The prologue's opening: make sure a session is there, dial it, name
/// this client, and gate on `session.identify` before anything else is
/// said.
///
/// Nothing binary exists yet at this point, so every incompatibility is
/// caught on stable JSON. That includes the hello's: a session from
/// before `client.hello` answers `unknown-op`, and an old-path proxy
/// `not-supported`, so any refusal of it is left for the identify that
/// follows to judge.
///
/// A hello that got no answer costs its connection ([`say_hello`]), and
/// the replacement says hello too: a connection that never named this
/// client is refused every op that needs its identity (Take size) for as
/// long as it lasts. Only a second hello lost the same way goes on
/// without one, on a third connection.
async fn open_control(
    config: &ConnectionConfig,
    mode: ConnectMode,
) -> Result<(IpcClient, ConnectFacts), AttemptError> {
    ensure_socket(config, mode).await?;
    let mut control = dial_control(config, mode).await?;
    for _ in 0..2 {
        if say_hello(&mut control, config).await {
            break;
        }
        control = dial_control(config, mode).await?;
    }
    let identity = session_identify(&mut control).await?;
    let compatibility = check_compatibility(
        &identity,
        &config.client_build,
        config.transport.restart_action(),
    )
    .map_err(AttemptError::Incompatible)?;
    let facts = ConnectFacts::new(&identity, &config.client_build, compatibility);
    if facts.reduced_fidelity {
        // Warn, not info: the connection is a working connection, but
        // what it can render is a documented subset of a terminal, and
        // the log is where a user comparing two screens is pointed.
        tracing::warn!(
            session_build = %facts.skew.session_build,
            client_build = %facts.skew.client_build,
            "libghostty build skew: attaching in the vt fallback, without the \
             inactive screen, soft-wrap flags or Kitty images"
        );
    }
    Ok((control, facts))
}

/// Send `client.hello`, and say whether `control` is still fit for the
/// identify: a refusal the session answered leaves it in step, while a
/// hello that timed out, hung up or came back unreadable may leave a
/// late reply on the wire to be mistaken for the identify's.
async fn say_hello(control: &mut IpcClient, config: &ConnectionConfig) -> bool {
    let sent =
        tokio::time::timeout(leg(), control.call_raw(ops::CLIENT_HELLO, &config.client)).await;
    match sent {
        Ok(Ok(_)) => true,
        Ok(Err(ClientError::Server { code, .. })) => {
            tracing::debug!(host = %config.host, %code, "client.hello refused; identify decides");
            true
        }
        Ok(Err(error)) => {
            tracing::debug!(host = %config.host, %error, "client.hello failed; dialing again");
            false
        }
        Err(_) => {
            tracing::debug!(host = %config.host, "client.hello timed out; dialing again");
            false
        }
    }
}

/// A prologue's subscription, and the mirror handle its connection will
/// hold.
///
/// A fresh snapshot becomes a new handle; a resume **adopts the carried
/// one**, which is the whole point — it already holds the rows the
/// fence describes, the replayed batches land on top of them, and the
/// `Reset` published under the new incarnation re-registers the very
/// handle the UI is drawing.
///
/// `facts.resumed` is written here and nowhere else: it describes the
/// *prologue*, so a mid-stream resync that fell back is logged rather
/// than republished as a different verdict for the same connection.
async fn subscribe_prologue(
    socket: &Path,
    control: &mut IpcClient,
    facts: &mut ConnectFacts,
    resume: Option<&Resume>,
) -> Result<(EventRx, EventPump, Arc<SharedMirror>), AttemptError> {
    let plan = SubscribePlan {
        resume,
        session_id: &facts.session_id,
    };
    let offered = plan.offered();
    let (events, pump, subscribed) = subscribe(socket, control, plan).await?;
    let mirror = match (subscribed, offered) {
        (Subscribed::Fresh(mirror), _) => Arc::new(SharedMirror::new(mirror)),
        (Subscribed::Resumed { ack }, Some(resume)) => {
            facts.resumed = Some(ResumeFacts { from_revision: ack });
            Arc::clone(&resume.mirror)
        }
        // Only an offered checkpoint can be resumed, so this pair does
        // not arise — but building a mirror out of nothing would be a
        // silently empty workspace, and a retryable failure is honest.
        (Subscribed::Resumed { .. }, None) => {
            return Err(AttemptError::Transport(
                "the session resumed a stream this attempt never offered".into(),
            ))
        }
    };
    Ok((events, pump, mirror))
}

/// One connect attempt: the wire prologue, in the order `ipc.md` fixes.
///
/// Every connection runs this one, whatever asked for it — there is no
/// second shape a dial can produce.
async fn attempt(
    config: &ConnectionConfig,
    mode: ConnectMode,
    resume: Option<&Resume>,
) -> Result<Live, AttemptError> {
    // 1. Identify, and gate on it.
    let (mut control, mut facts) = open_control(config, mode).await?;

    // 2. Seed the session's palette before anything is attached, so a
    //    query answered while hydrating already carries our colors.
    let theme = config
        .theme
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    call(
        &mut control,
        ops::SESSION_SET_THEME,
        serde_json::json!(SessionSetThemeParams { osc_colors: theme }),
    )
    .await?;

    // 3. Subscribe — resuming from the carried fence where there is one,
    //    else subscribe then snapshot. That order is what makes the
    //    fresh fence sound: the ack names a commit the snapshot is
    //    guaranteed to be at or past.
    let (events, pump, mirror) =
        subscribe_prologue(&config.socket, &mut control, &mut facts, resume).await?;

    // 4. Re-read the one fact steps 1–3 can have swallowed, in the order
    //    `resync` already uses: subscribe, then identify.
    //    `workspace.durability_changed` is live-only and never replayed,
    //    so a change between the gating identify and the subscription is
    //    announced to nobody — the gate's answer predates it and the
    //    stream did not exist yet. The identify gate itself cannot move:
    //    it is what decides compatibility and hands over the `session_id`
    //    the subscribe is fenced on, so the recovery is a second read
    //    rather than a reordering (#481).
    facts.persist_error = session_identify(&mut control).await?.persist_error;

    // Only once nothing in the attempt can fail: a resume that dies after
    // restoring leaves its checkpoint raised while disconnected, where
    // nothing will suspend it again. The caller's first act with the
    // connection is a `SuspendsPasswordInput`, with no await before it, so
    // every exit from here on suspends it. A fresh mirror has nothing
    // suspended to restore.
    mirror.read().resume_password_input();

    let live = Live {
        control,
        events,
        pump,
        mirror,
        facts,
    };
    live.log(config);
    Ok(live)
}

/// Probe, and on the first attempt only, spawn.
async fn ensure_socket(config: &ConnectionConfig, mode: ConnectMode) -> Result<(), AttemptError> {
    ensure_socket_among(config, mode, || {
        roost_ipc::old_session::Gate::from_process().candidates()
    })
    .await
}

/// [`ensure_socket`] over the old paths `old_paths` names, read only
/// when they are needed.
async fn ensure_socket_among(
    config: &ConnectionConfig,
    mode: ConnectMode,
    old_paths: impl FnOnce() -> roost_ipc::old_session::Candidates,
) -> Result<(), AttemptError> {
    if mode == ConnectMode::Dial || socket_live(&config.socket).await {
        return Ok(());
    }
    // Before anything is spawned: a daemon started now would run beside
    // the one an older build left on its old path.
    if config.transport.is_localhost() {
        if let Some(mismatch) = old_path_session(config, &old_paths()).await {
            return Err(AttemptError::Incompatible(mismatch));
        }
    }
    // Nothing is listening, so only a mode that may start one gets to.
    match spawn_plan(mode, config.spawn_bin.as_ref()) {
        Some((first_project, pin)) => spawn_session(config, first_project, pin).await,
        None => Err(AttemptError::Transport(no_session_at(&config.socket))),
    }
}

/// What an attempt in `mode` starts when nothing is listening: the first
/// project the session seeds and the restart pin it runs from, or
/// nothing at all.
fn spawn_plan(
    mode: ConnectMode,
    pin: Option<&SpawnPin>,
) -> Option<(FirstProject, Option<&SpawnPin>)> {
    match mode {
        ConnectMode::SpawnIfMissing => Some((FirstProject::Seed, pin)),
        ConnectMode::SpawnUnseeded => Some((FirstProject::Withheld, pin)),
        ConnectMode::Respawn => Some((FirstProject::Seed, None)),
        ConnectMode::IfPresent | ConnectMode::Dial => None,
    }
}

/// This machine's session, still on a path an older build used
/// ([`roost_ipc::old_session`]): reported as needing a restart, never
/// attached. Identified in full for the restart that answers it, which
/// stops it on that socket and starts it again at `config.socket`; one
/// that will not identify is left to `roost-session start`'s own
/// refusal.
async fn old_path_session(
    config: &ConnectionConfig,
    old_paths: &roost_ipc::old_session::Candidates,
) -> Option<Box<super::state::BuildMismatch>> {
    for old in roost_ipc::old_session::discover_among(old_paths, &config.socket).await {
        let roost_ipc::old_session::OldSession::Found { socket, .. } = old else {
            continue;
        };
        if let Ok(identity) = session_launch::identify(&socket, leg()).await {
            tracing::warn!(
                host = %config.host,
                old_socket = %socket.display(),
                socket = %config.socket.display(),
                "this machine's session is running at an old socket path; it needs a restart"
            );
            return Some(Box::new(super::state::BuildMismatch::at_old_socket(
                &identity,
                &config.client_build,
                socket,
            )));
        }
    }
    None
}

/// Nothing is listening, and the user asked for a connection: climb the
/// shared launch ladder (`roost_ipc::session_launch`, the same rungs
/// `roostctl session start` uses).
async fn spawn_session(
    config: &ConnectionConfig,
    first_project: FirstProject,
    pin: Option<&SpawnPin>,
) -> Result<(), AttemptError> {
    if !config.transport.is_localhost() {
        return Err(AttemptError::Transport(format!(
            "{} and only a localhost session can be started from here",
            no_session_at(&config.socket)
        )));
    }
    if let Some(pinned) = pin {
        return pinned_spawn(pinned, config.socket.clone(), first_project).await;
    }
    let bin = session_launch::locate_session_binary(
        std::env::var_os(session_launch::BIN_ENV).as_deref(),
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
    .map_err(|error| spawn_failure(SpawnStage::Locate, &error))?
    .path;
    launch_from(&bin, &config.socket, first_project).await
}

/// A restart's launch, of its pinned target and nothing else.
///
/// Run as a task of its own and awaited, rather than inline: a
/// disconnect drops the attempt waiting on it, and a launcher dropped
/// mid-start would leave a session coming up with nobody holding the
/// restart. Detached, it runs to its own verdict and reap — bounded by
/// the launch budgets — and its [`LaunchGuard`] reports it settled.
async fn pinned_spawn(
    pinned: &SpawnPin,
    socket: PathBuf,
    first_project: FirstProject,
) -> Result<(), AttemptError> {
    pinned_spawn_within(
        pinned,
        socket,
        first_project,
        DAEMON_START_GRACE.mul_f64(scale()),
    )
    .await
}

/// [`pinned_spawn`], with the grace a launch that did not end serving is
/// held for. The attempt hears the launch's answer as soon as there is
/// one; only the launch's guard waits out the grace.
async fn pinned_spawn_within(
    pinned: &SpawnPin,
    socket: PathBuf,
    first_project: FirstProject,
    grace: Duration,
) -> Result<(), AttemptError> {
    let Some(guard) = pinned.launches.begin() else {
        return Err(AttemptError::Unrecoverable {
            reason: "the restart was cancelled; nothing was started".to_string(),
            detail: format!(
                "the restart onto {} was given up on before it was launched",
                pinned.path.display()
            ),
        });
    };
    let pinned = pinned.clone();
    let (answer, answered) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _guard = guard;
        let bin = match pinned_binary(&pinned).await {
            Ok(bin) => bin,
            Err(refused) => {
                let _ = answer.send(Err(refused));
                return;
            }
        };
        let launched = launch_from(&bin, &socket, first_project).await;
        let unknown = launched.is_err();
        let _ = answer.send(launched);
        if unknown {
            await_serving(&socket, grace).await;
        }
    });
    answered.await.unwrap_or_else(|_| {
        Err(AttemptError::Transport(
            "the launch ended without an answer".to_string(),
        ))
    })
}

/// Until a session answers `session.identify` at `socket`, or `grace`
/// has passed. Only an answer counts: a socket nobody answers on, or a
/// path that is not one, says nothing about the daemon.
async fn await_serving(socket: &Path, grace: Duration) {
    let deadline = tokio::time::Instant::now() + grace;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return;
        }
        let budget = left.min(Duration::from_secs(1));
        if let Ok(Ok(_)) =
            tokio::time::timeout(budget, session_launch::identify(socket, budget)).await
        {
            return;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        tokio::time::sleep(left.min(Duration::from_millis(100))).await;
    }
}

/// Launch `bin` for `socket`, from this process's own directory and
/// state seam.
async fn launch_from(
    bin: &Path,
    socket: &Path,
    first_project: FirstProject,
) -> Result<(), AttemptError> {
    let scale = scale();
    // A first-ever session seeds its project at its own `$HOME`, not
    // this cwd (plan 063 §D4) — the hint below is passed on regardless,
    // purely so the session's log can say where it was spawned from; a
    // UI has no better answer than its own directory.
    let cwd = std::env::current_dir().map_err(|error| {
        spawn_failure(
            SpawnStage::Cwd,
            &anyhow::Error::new(error).context("read the working directory"),
        )
    })?;

    // Read here rather than inside the launcher, beside the `BIN_ENV`
    // read: the launcher is a function of what it is handed, and this is
    // the process whose state dir the derivation is relative to. A
    // daemon that inherited the raw value would refuse this UI's own
    // `state.lock` (#397).
    let seam = std::env::var_os(roost_ipc::paths::STATE_DIR_ENV);

    launch_session(
        bin,
        &cwd,
        seam.as_deref(),
        first_project,
        socket,
        SPAWN_VERDICT_BUDGET.mul_f64(scale),
        spawn_confirm_budget().mul_f64(scale),
    )
    .await
}

/// A restart's pinned target, if it still identifies as the build the
/// restart agreed to. Settles the attempt otherwise, naming the target:
/// the ladder's pick could be a build nobody agreed to.
async fn pinned_binary(pinned: &SpawnPin) -> Result<PathBuf, AttemptError> {
    let path = pinned.path.display();
    let found = roost_ipc::bootstrap::local_identity(&pinned.path)
        .await
        .map(|identity| BuildId::from(&identity));
    match found {
        Ok(build) if build == pinned.identity => Ok(pinned.path.clone()),
        Ok(build) => Err(AttemptError::Unrecoverable {
            reason: format!("restart target {path} changed; nothing was started"),
            detail: format!(
                "the restart was aimed at {path} as roost-session {}, which now identifies as \
                 {}; nothing was started",
                roost_ui_model::session_update::describe(&pinned.identity),
                roost_ui_model::session_update::describe(&build)
            ),
        }),
        Err(error) => Err(AttemptError::Unrecoverable {
            reason: format!("restart target {path} is gone; nothing was started"),
            detail: format!(
                "the restart was aimed at {path}, which no longer runs ({error}); nothing was \
                 started"
            ),
        }),
    }
}

/// Run a located launcher and confirm what it says.
async fn launch_session(
    bin: &Path,
    cwd: &Path,
    seam: Option<&std::ffi::OsStr>,
    first_project: FirstProject,
    socket: &Path,
    verdict_budget: Duration,
    confirm_budget: Duration,
) -> Result<(), AttemptError> {
    let verdict = match session_launch::spawn_and_read_verdict_capturing_stderr(
        bin,
        cwd,
        seam,
        first_project,
        verdict_budget,
    )
    .await
    {
        Ok(verdict) => verdict,
        // A launcher that forked before it died can have left a daemon
        // still on its way to binding. One confirm tells that apart from
        // a session that never came up, which no dial can bring back.
        Err(error) if launcher_exited(&error).is_some() => {
            return match session_launch::confirm_serving(socket, confirm_budget).await {
                Ok(_) => Ok(()),
                Err(_) => Err(spawn_failure(SpawnStage::Launch, &error)),
            };
        }
        Err(error) => return Err(spawn_failure(SpawnStage::Launch, &error)),
    };
    if let session_launch::Verdict::Error(reason) = &verdict {
        return Err(spawn_failure(
            SpawnStage::Verdict,
            &anyhow::anyhow!("{reason}"),
        ));
    }
    // Both success verdicts are confirmed rather than trusted: the
    // `already-running` loser can print before the winner has bound.
    session_launch::confirm_serving(socket, confirm_budget)
        .await
        .map_err(|error| spawn_failure(SpawnStage::Confirm, &error))?;
    Ok(())
}

fn launcher_exited(error: &anyhow::Error) -> Option<&session_launch::LauncherExited> {
    error.chain().find_map(|cause| cause.downcast_ref())
}

/// Is something answering there?
///
/// The fail-safe reading, borrowed from the unlink side: only `Missing`
/// and `Stale` prove no listener, so an `Indeterminate` probe is treated
/// as live and dialed rather than spawned over.
async fn socket_live(socket: &Path) -> bool {
    use roost_ipc::socket_state;
    !socket_state::probe(socket, socket_state::PROBE_TIMEOUT)
        .await
        .safe_to_unlink()
}

/// What a subscription may offer the session it is about to make.
struct SubscribePlan<'a> {
    /// Where a previous connection left this host's stream, if any.
    resume: Option<&'a Resume>,
    /// The session this attempt actually reached, from
    /// `session.identify`.
    session_id: &'a str,
}

impl<'a> SubscribePlan<'a> {
    /// The plan a mid-connection resync presents: the checkpoint of the
    /// connection it is rebuilding, which by construction names the
    /// session that connection is already talking to.
    fn resuming(resume: &'a Resume) -> SubscribePlan<'a> {
        SubscribePlan {
            resume: Some(resume),
            session_id: &resume.session_id,
        }
    }

    /// The checkpoint this attempt may actually present, or `None` to
    /// subscribe fresh.
    ///
    /// The filter is decided **before any wire is touched**: the session
    /// id is compared locally because `session.identify` has already
    /// run, so a resume that could only come back `session-mismatch`
    /// never costs a round trip — the server's check stays the
    /// authority.
    fn offered(&self) -> Option<&'a Resume> {
        self.resume
            .filter(|resume| resume.session_id == self.session_id)
    }
}

/// How a subscription was established, and what the caller owes the
/// mirror because of it.
enum Subscribed {
    /// The session replayed from the checkpoint's fence. `ack` is the
    /// fence it echoed; there is no snapshot, and the carried mirror is
    /// current by construction.
    Resumed { ack: u64 },
    /// A fresh subscribe and a fenced `tab.list`.
    Fresh(HostMirror),
}

/// Subscribe, resuming from the checkpoint when the session can serve
/// one and taking a fresh snapshot when it cannot.
///
/// The single seam every subscription in this module goes through — the
/// prologue and the resync — so "does this reconnect take a `tab.list`?"
/// has exactly one answer to read.
async fn subscribe(
    socket: &Path,
    control: &mut IpcClient,
    plan: SubscribePlan<'_>,
) -> Result<(EventRx, EventPump, Subscribed), AttemptError> {
    if let Some(resume) = plan.offered() {
        if let Some(resumed) = resume_stream(socket, resume, plan.session_id).await? {
            return Ok(resumed);
        }
    }
    let (events, pump, mirror) = subscribe_and_snapshot(socket, control, plan.session_id).await?;
    Ok((events, pump, Subscribed::Fresh(mirror)))
}

/// Refuse an ack that came back from a different run of the session than
/// `session.identify` reached.
///
/// A subscribe is its own dial, so a restart — or a replaced socket —
/// between the two legs lands the stream on an incarnation whose
/// revisions and rows are a different history, and this client would fold
/// one onto the other (#458). Checked before the pump is spawned: a pump
/// that has started is already folding.
fn require_same_incarnation(stream: &EventStream, identified: &str) -> Result<(), AttemptError> {
    let answered = stream.session_id();
    if answered != identified {
        return Err(AttemptError::Transport(format!(
            "session {answered} answered the subscribe; \
             this attempt identified session {identified}"
        )));
    }
    Ok(())
}

/// Offer the checkpoint. `Ok(None)` is the session refusing by name —
/// the ring no longer reaches back that far, the fence names a commit
/// it never made, or it is not the session that made it — which is
/// never fatal: the caller subscribes fresh instead.
///
/// A fresh dial, because [`IpcClient::subscribe`] takes `self` by value
/// and a refusal therefore consumes the client. The server deliberately
/// leaves the refused connection reusable and a `&mut self` variant
/// would save the exec an ssh re-dial costs, but `roost-ipc` is
/// published and a refusal is the rare path.
async fn resume_stream(
    socket: &Path,
    resume: &Resume,
    identified: &str,
) -> Result<Option<(EventRx, EventPump, Subscribed)>, AttemptError> {
    // Read here rather than carried on the checkpoint: this is the
    // moment the fence has to be true — see [`Resume`].
    let from_revision = resume.mirror.read().revision;
    let dialed = tokio::time::timeout(leg(), async {
        IpcClient::connect(socket)
            .await?
            .resume_events(from_revision, &resume.session_id)
            .await
    })
    .await
    .map_err(|_| AttemptError::Transport(format!("{} timed out", ops::EVENTS_SUBSCRIBE)))?;

    let stream = match dialed {
        Ok(stream) => stream,
        Err(error) => {
            let Some(code) = error.server_code().filter(|code| {
                matches!(
                    code,
                    ServerCode::ReplayExpired
                        | ServerCode::RevisionAhead
                        | ServerCode::SessionMismatch
                )
            }) else {
                return Err(AttemptError::from(error));
            };
            tracing::info!(
                code = code.as_str(),
                from_revision,
                "the session refused to replay from here; subscribing and snapshotting instead"
            );
            return Ok(None);
        }
    };

    require_same_incarnation(&stream, identified)?;
    let ack = stream.revision();
    if ack != from_revision {
        // The ack echoes the fence by contract. A different one with no
        // snapshot behind it would leave the mirror silently stale —
        // every commit between the two discarded as already applied —
        // so this fails the attempt rather than trusting it.
        return Err(AttemptError::Transport(format!(
            "resume ack {ack} does not match from_revision {from_revision}"
        )));
    }
    let (events, pump) = spawn_event_pump(stream);
    Ok(Some((events, pump, Subscribed::Resumed { ack })))
}

/// Subscribe on a fresh connection, then snapshot on the control one,
/// and fence the snapshot against the ack.
///
/// The fence is the higher of the ack's revision and the snapshot's own
/// (`ipc.md` #eventssubscribe). Taking the max rather than the
/// snapshot's alone is the safe reading: a snapshot taken after the ack
/// can only be at or past it, so the pair is a floor either way.
async fn subscribe_and_snapshot(
    socket: &Path,
    control: &mut IpcClient,
    identified: &str,
) -> Result<(EventRx, EventPump, HostMirror), AttemptError> {
    // Bounded: this dials and handshakes, and a peer that accepts
    // without answering must not hold the connection in `Connecting`.
    let stream = tokio::time::timeout(leg(), EventStream::connect(socket))
        .await
        .map_err(|_| AttemptError::Transport(format!("{} timed out", ops::EVENTS_SUBSCRIBE)))??;
    require_same_incarnation(&stream, identified)?;
    let ack = stream.revision();
    let (events, pump) = spawn_event_pump(stream);
    let mirror = snapshot(control, ack).await?;
    Ok((events, pump, mirror))
}

/// `tab.list`, fenced against the subscribe ack.
async fn snapshot(control: &mut IpcClient, ack: u64) -> Result<HostMirror, AttemptError> {
    let raw = call(control, ops::TAB_LIST, serde_json::json!({})).await?;
    let list: TabListResult =
        serde_json::from_value(raw).map_err(|error| undecodable(ops::TAB_LIST, &error))?;
    snapshot_fence(list, ack)
}

/// Fence a snapshot against the subscribe ack, or refuse it.
///
/// A session socket carries the snapshot's revision by contract
/// (`ipc.md` #tablist); a UI socket omits it entirely because it serves
/// no stream to fence against. Falling back to the ack looks harmless
/// and is not: the ack is only a *floor*, so a snapshot actually taken
/// further ahead would leave the fence low and every batch in between
/// would be applied on top of a snapshot that already contains it.
/// Whatever answered without one is not the socket this client
/// subscribed to, so the attempt fails rather than guesses — retryable,
/// exactly like a dial that reached the wrong thing.
fn snapshot_fence(list: TabListResult, ack: u64) -> Result<HostMirror, AttemptError> {
    let Some(revision) = list.revision else {
        return Err(AttemptError::Transport(format!(
            "{} answered without a revision; a session socket must fence its snapshot",
            ops::TAB_LIST
        )));
    };
    Ok(HostMirror::from_list(list, revision.max(ack)))
}

/// Read the push stream on its own task.
///
/// `EventStream::next` is not cancel-safe — it buffers whole lines — so
/// it must never be a `select!` branch. A pump gives the connection loop
/// an `mpsc::Receiver` instead, which is.
fn spawn_event_pump(mut stream: EventStream) -> (EventRx, EventPump) {
    let (tx, rx) = mpsc::channel(EVENT_PUMP_DEPTH);
    let handle = tokio::spawn(async move {
        loop {
            let item = match stream.next().await {
                Ok(Some(frame)) => Ok(frame),
                // A clean close is a documented signal, not an error;
                // ending the channel is how the loop hears it.
                Ok(None) => return,
                Err(error) => Err(error),
            };
            let fatal = item.is_err();
            if tx.send(item).await.is_err() || fatal {
                return;
            }
        }
    });
    (rx, EventPump(handle.abort_handle()))
}

/// How one round — dial, then serve — ended. Both halves funnel into
/// one handler in [`connect_loop`].
enum ConnEnd {
    Shutdown,
    FeedClosed,
    /// The compatibility gate refused. Only a dial can produce it.
    Incompatible(Box<super::state::BuildMismatch>),
    Stopping(String),
    Dropped(String),
    /// The connection cannot be made and no retry could change that.
    /// Terminal on every transport — see [`spawn_failure`].
    Settled {
        reason: String,
        detail: String,
    },
}

/// The steady state: drain events into the mirror and intents into the
/// control client, in the arrival order of whichever is ready.
async fn serve(
    config: &ConnectionConfig,
    incarnation: HostId,
    mut live: Live,
    ops_rx: &mut mpsc::Receiver<HostIntent>,
    feed: &EngineFeedSender,
    shutdown: &Shutdown,
) -> ConnEnd {
    loop {
        tokio::select! {
            biased;
            () = shutdown.requested() => return ConnEnd::Shutdown,
            frame = live.events.recv() => {
                match frame {
                    Some(Ok(EventFrame::Batch(batch))) => {
                        if !apply_batch(&live.mirror, batch, incarnation, feed) {
                            return ConnEnd::FeedClosed;
                        }
                    }
                    Some(Ok(EventFrame::Stopping(stopping))) => {
                        return ConnEnd::Stopping(stopping.reason);
                    }
                    // A UI socket's envelope, never a session's; should one
                    // arrive, it is a closed stream like any other.
                    Some(Ok(EventFrame::Ended(ended))) => {
                        return ConnEnd::Dropped(format!("the event stream ended: {}", ended.reason));
                    }
                    Some(Err(error)) => {
                        // A revision gap is loss and nothing else, and
                        // the contract's answer to loss is a resync —
                        // not a reconnect. Everything else is the wire.
                        if !matches!(error, ClientError::RevisionGap { .. }) {
                            return ConnEnd::Dropped(error.to_string());
                        }
                        tracing::warn!(host = %config.host, %error, "resyncing the host mirror");
                        match resync(config, &mut live).await {
                            Ok(()) => {
                                if !publish_workspace(
                                    feed,
                                    incarnation,
                                    HostWorkspaceEvent::Reset(Arc::clone(&live.mirror)),
                                ) || !publish_facts(feed, incarnation, live.facts.clone())
                                {
                                    return ConnEnd::FeedClosed;
                                }
                            }
                            Err(AttemptError::Stopping(reason)) => {
                                return ConnEnd::Stopping(reason)
                            }
                            // A resync that cannot re-subscribe is a
                            // dead connection; reconnecting is the same
                            // work one rung up.
                            Err(AttemptError::Transport(reason)) => {
                                return ConnEnd::Dropped(reason)
                            }
                            // A resync never climbs the launch ladder,
                            // so this is unreachable — but a verdict
                            // that says "no retry can fix this" is
                            // carried through rather than downgraded to
                            // a retryable drop if it ever arrives.
                            Err(AttemptError::Unrecoverable { reason, detail }) => {
                                return ConnEnd::Settled { reason, detail }
                            }
                            Err(AttemptError::Incompatible(_)) => {
                                return ConnEnd::Dropped(
                                    "the session changed build mid-stream".into(),
                                )
                            }
                        }
                    }
                    // The pump ended: the server closed the stream,
                    // which is itself the resync signal.
                    None => return ConnEnd::Dropped("the event stream closed".into()),
                }
            }
            intent = ops_rx.recv() => {
                let Some(intent) = intent else {
                    // Every sender is gone, so the app dropped this
                    // host. Nothing left to serve.
                    return ConnEnd::Shutdown;
                };
                let Some(intent) = admit(incarnation, intent) else {
                    continue;
                };
                if intent.barrier {
                    // Answered where it stands and never put on the
                    // wire: reaching it *is* what the caller waits for,
                    // because everything enqueued before it has been
                    // answered by now. Awaiting the attach it releases
                    // would park this loop for the attach timeout, which
                    // is the one thing `attach_permit` exists to avoid.
                    intent.answer(Ok(serde_json::Value::Null));
                    continue;
                }
                match run_intent(&mut live, intent).await {
                    IntentOutcome::Live => {}
                    IntentOutcome::Ends(end) => return end,
                }
            }
        }
    }
}

/// Move a live connection onto a re-established subscription.
///
/// The mirror handle is never replaced, only its contents — the UI holds
/// that `Arc` and a resync is not a new connection. A resume replaces
/// nothing at all: the fence it was granted is the one this very mirror
/// is at, and the gap arrives behind it as ordinary batches.
fn reseat(live: &mut Live, events: EventRx, pump: EventPump, what: Subscribed) {
    // Overwriting the guard is what retires the old pump — and it has
    // to happen before `events` is overwritten, or the stale
    // subscription's task keeps pushing onto a channel nobody drains.
    drop(std::mem::replace(&mut live.pump, pump));
    live.events = events;
    if let Subscribed::Fresh(mirror) = what {
        live.mirror.reset(mirror);
    }
}

/// The intent to run, or `None` when it was issued for a connection this
/// one replaced and has been answered here instead.
///
/// The queue outlives a connection — this task's own retry ladder keeps
/// draining the same receiver across attempts — so without this an
/// intent enqueued in the window between a drop and the main thread
/// learning about it is served by the *next* connection. A forwarded
/// `project.delete` naming a row by bare id would then delete whatever
/// the restarted session has since minted under that number.
///
/// `Disconnected` rather than a new error: that is what happened to the
/// connection the caller addressed, and it is already the answer every
/// intent [`queue::flush`] catches gets.
fn admit(serving: HostId, intent: HostIntent) -> Option<HostIntent> {
    match intent.fence {
        Some(issued) if issued != serving => {
            tracing::debug!(
                op = %intent.op,
                issued = issued.raw(),
                serving = serving.raw(),
                "refusing an intent issued for a replaced connection"
            );
            intent.answer(Err(HostOpError::Disconnected));
            None
        }
        _ => Some(intent),
    }
}

/// What one control op left behind.
enum IntentOutcome {
    /// The control connection is still good.
    Live,
    /// The round is over: the session stated it is going away, or the
    /// wire under this op died. `IpcClient` is strictly sequential, so a
    /// leg that failed mid-op cannot be reused — the reply the op
    /// abandoned would be read as the next one's.
    Ends(ConnEnd),
}

/// Send one queued op through the control client and answer its caller.
async fn run_intent(live: &mut Live, mut intent: HostIntent) -> IntentOutcome {
    // Taken rather than cloned: the params are this intent's alone, and
    // `answer` never reads them.
    let params = std::mem::take(&mut intent.params);

    let op = intent.op.clone();
    let sent = tokio::time::timeout(op_budget(&op), live.control.call_raw(&op, params)).await;
    match sent {
        Ok(Ok(result)) => {
            intent.answer(Ok(result));
            IntentOutcome::Live
        }
        Ok(Err(error)) => {
            let (fault, surfaced) = queue::classify(&error);
            intent.answer(Err(surfaced));
            match fault {
                OpFault::Surfaced => IntentOutcome::Live,
                OpFault::ShuttingDown => IntentOutcome::Ends(ConnEnd::Stopping("stop".into())),
                OpFault::Transport(reason) => IntentOutcome::Ends(ConnEnd::Dropped(reason)),
            }
        }
        Err(_elapsed) => {
            let timed_out = format!("{op} timed out");
            intent.answer(Err(HostOpError::Transport(timed_out.clone())));
            IntentOutcome::Ends(ConnEnd::Dropped(timed_out))
        }
    }
}

/// Rebuild the mirror after a revision gap: a fresh subscription,
/// replaying the gap where the session can and taking a fresh
/// `tab.list` — fenced against the new ack exactly as at connect —
/// where it cannot.
async fn resync(config: &ConnectionConfig, live: &mut Live) -> Result<(), AttemptError> {
    let resume = live.checkpoint();
    let plan = SubscribePlan::resuming(&resume);
    let (events, pump, subscribed) = subscribe(&config.socket, &mut live.control, plan).await?;
    reseat(live, events, pump, subscribed);
    // The one fact a closed gap can have swallowed — see
    // [`ConnectFacts::persist_error`] (#481).
    live.facts.persist_error = session_identify(&mut live.control).await?.persist_error;
    Ok(())
}

/// Ask the session who it is. The gate at connect, and what a resync
/// re-reads the standing durability state off.
async fn session_identify(control: &mut IpcClient) -> Result<SessionIdentify, AttemptError> {
    let raw = call(
        control,
        ops::SESSION_IDENTIFY,
        serde_json::json!(SessionIdentifyParams {}),
    )
    .await?;
    serde_json::from_value(raw).map_err(|error| undecodable(ops::SESSION_IDENTIFY, &error))
}

/// Fold a batch in and publish the wake. `false` means the feed is gone.
///
/// The mirror is written in place, so what crosses the feed is the
/// revision and the envelopes the mirror does not model — never a copy
/// of the workspace.
fn apply_batch(
    mirror: &SharedMirror,
    batch: EventBatch,
    incarnation: HostId,
    feed: &EngineFeedSender,
) -> bool {
    let revision = batch.revision;
    if !mirror.apply_batch(&batch) {
        // Below the fence: the snapshot already has it. Nothing is
        // published at all, so a replayed delete the mirror was built
        // from cannot claim to have emptied anything.
        return true;
    }
    // Read after the apply and only for a batch that carried a delete:
    // plan 063 §D6's claim is "*this* batch emptied the host", and the
    // task is the mirror's only writer, so this pair is atomic in
    // practice.
    let became_empty_by_delete = batch
        .events
        .iter()
        .any(|envelope| envelope.event == ops::EVENT_PROJECT_DELETED)
        && mirror.read().projects.is_empty();
    publish_workspace(
        feed,
        incarnation,
        HostWorkspaceEvent::Applied {
            revision,
            events: batch.events,
            became_empty_by_delete,
        },
    )
}

fn publish_state(feed: &EngineFeedSender, host: HostId, state: HostConnState) -> bool {
    feed.send(EngineFeed::HostState(host, state))
}

fn publish_workspace(feed: &EngineFeedSender, host: HostId, event: HostWorkspaceEvent) -> bool {
    feed.send(EngineFeed::HostWorkspace(host, event))
}

fn publish_facts(feed: &EngineFeedSender, host: HostId, facts: ConnectFacts) -> bool {
    feed.send(EngineFeed::HostConnectFacts(host, facts))
}

async fn call(
    client: &mut IpcClient,
    op: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, AttemptError> {
    tokio::time::timeout(leg(), client.call_raw(op, params))
        .await
        .map_err(|_| AttemptError::Transport(format!("{op} timed out")))?
        .map_err(AttemptError::from)
}

/// A result that did not decode is schema drift, not a dead wire — but
/// the connection is finished either way, so it lands as `Transport`
/// with the op named.
fn undecodable(op: &str, error: &serde_json::Error) -> AttemptError {
    AttemptError::Transport(format!("{op} did not decode: {error}"))
}

/// A jitter source with no `rand` dependency: the low bits of the
/// monotonic clock are plenty of spread for staggering reconnects, and
/// this is not a security decision.
pub(super) fn jitter() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 1_000) / 1_000.0
}

#[cfg(test)]
mod tests {
    use roost_ipc::messages::{EventEnvelope, EventsSubscribeParams, Project};

    use std::sync::atomic::Ordering;

    use super::*;
    use crate::host_conn::fixtures::fake_launcher;

    fn feed_items(rx: &mut crate::engine_feed::EngineFeedReceiver) -> Vec<EngineFeed> {
        let mut batch = crate::engine_feed::EngineBatch::default();
        std::iter::from_fn(|| rx.try_next(&mut batch)).collect()
    }

    fn seeded_list(revision: Option<u64>) -> TabListResult {
        seeded_list_named("p", revision)
    }

    /// A one-project snapshot named after the session that answers it, so
    /// a mirror built from one incarnation can be told from another's.
    fn seeded_list_named(project: &str, revision: Option<u64>) -> TabListResult {
        TabListResult {
            projects: vec![Project {
                id: 1,
                name: project.into(),
                cwd: "/tmp".into(),
                position: 0,
                created_at: 0,
                tabs: Vec::new(),
            }],
            revision,
        }
    }

    fn seeded_mirror(revision: u64) -> SharedMirror {
        SharedMirror::new(HostMirror::from_list(seeded_list(Some(revision)), revision))
    }

    /// The `session.identify` result every fake session in this module
    /// answers with — the one shape that clears the compatibility gate
    /// against the build [`config`] claims.
    fn identify_result(session_id: &str) -> serde_json::Value {
        serde_json::json!({
            "app_version": "test",
            "session_protocol": roost_ipc::messages::SESSION_PROTOCOL_VERSION,
            "payload_kinds": super::super::state::CLIENT_PAYLOAD_KINDS,
            "libghostty_build": "gb",
            "session_id": session_id,
            "started_at": "2026-01-01T00:00:00Z",
        })
    }

    /// The session id a [`Fake`] names unless a test names another, and
    /// the one a checkpoint has to name to be offered.
    const SESSION_ID: &str = "s1";

    /// The revision every fake session's `tab.list` and fresh subscribe
    /// agree on.
    const SESSION_REVISION: u64 = 1;

    fn settled(error: &AttemptError) -> (&str, &str) {
        match error {
            AttemptError::Unrecoverable { reason, detail } => (reason.as_str(), detail.as_str()),
            other => panic!("expected a settled verdict, got {other:?}"),
        }
    }

    fn transport(error: &AttemptError) -> &str {
        match error {
            AttemptError::Transport(reason) => reason.as_str(),
            other => panic!("expected a retryable verdict, got {other:?}"),
        }
    }

    /// Every row of the classification table (plan 042 §3.2), including
    /// the two that stay retryable — the ones that decide whether a
    /// localhost host keeps a 250 ms ladder running against a socket
    /// nothing will create.
    #[test]
    fn every_spawn_stage_gets_its_verdict() {
        let plain = anyhow::anyhow!("the whole story");

        let locate = spawn_failure(SpawnStage::Locate, &plain);
        assert_eq!(
            settled(&locate),
            ("cannot find roost-session", "the whole story")
        );

        let cwd = spawn_failure(SpawnStage::Cwd, &plain);
        assert_eq!(
            settled(&cwd),
            ("roost-session failed to start", "the whole story")
        );

        let verdict = spawn_failure(SpawnStage::Verdict, &plain);
        assert_eq!(
            settled(&verdict),
            ("roost-session failed to start", "the whole story")
        );

        // No io error in the chain: the binary was exec'd and the read
        // of its verdict is what expired, so a dial is the right retry.
        assert_eq!(
            transport(&spawn_failure(SpawnStage::Launch, &plain)),
            "the whole story"
        );
        assert_eq!(
            transport(&spawn_failure(SpawnStage::Confirm, &plain)),
            "the whole story"
        );

        let exec = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("spawn /nope/roost-session");
        let launched = spawn_failure(SpawnStage::Launch, &exec);
        assert_eq!(
            settled(&launched).0,
            "roost-session failed to start",
            "an exec that failed can never be retried: only the first attempt may spawn"
        );
        assert!(settled(&launched).1.contains("spawn /nope/roost-session"));

        let died = anyhow::Error::new(session_launch::LauncherExited {
            status: std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
            stderr: "boom\n".into(),
        });
        assert_eq!(
            settled(&spawn_failure(SpawnStage::Launch, &died)),
            (
                "roost-session exited early (status 1)",
                "roost-session exited before it was ready (exit status 1): boom"
            )
        );
    }

    /// The invariant [`spawn_failure`]'s `Launch` arm rests on, against
    /// the real function rather than a synthetic chain: a failed exec
    /// carries an `io::Error`, and a successful exec whose verdict never
    /// arrives does not.
    #[tokio::test]
    async fn only_a_failed_exec_puts_an_io_error_in_the_verdict_chain() {
        let dir = short_dir();
        let missing = session_launch::spawn_and_read_verdict_capturing_stderr(
            Path::new("/nonexistent/roost-session"),
            dir.path(),
            None,
            FirstProject::Seed,
            Duration::from_secs(5),
        )
        .await
        .expect_err("a binary that is not there cannot be exec'd");
        assert_eq!(
            settled(&spawn_failure(SpawnStage::Launch, &missing)).0,
            "roost-session failed to start"
        );

        let no_verdict = session_launch::spawn_and_read_verdict_capturing_stderr(
            Path::new("/usr/bin/true"),
            dir.path(),
            None,
            FirstProject::Seed,
            Duration::from_secs(5),
        )
        .await
        .expect_err("no line, so no verdict");
        assert!(!no_verdict.chain().any(|cause| cause.is::<std::io::Error>()));
    }

    /// A private directory under `/tmp`: short enough for a socket on
    /// macOS, whose `temp_dir()` is not.
    fn short_dir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("r-tk")
            .tempdir_in("/tmp")
            .expect("a temp dir under /tmp")
    }

    /// A launch against a socket nothing will ever bind, with a confirm
    /// short enough for a test.
    async fn launch_into_nothing(bin: &Path, dir: &Path, verdict: Duration) -> AttemptError {
        launch_session(
            bin,
            dir,
            None,
            FirstProject::Seed,
            &dir.join("s.sock"),
            verdict,
            Duration::from_millis(300),
        )
        .await
        .expect_err("nothing answers")
    }

    /// Plan 042 C3 pinned this retryable; plan 072 D7a settles it. A
    /// launcher that exited with nothing listening behind it has nothing
    /// left to bind, and retrying it only replaced its status with "no
    /// session is running" every few seconds, forever.
    #[tokio::test]
    async fn a_launcher_that_exits_without_a_verdict_settles_with_its_status() {
        let dir = short_dir();
        let error = launch_into_nothing(
            Path::new("/usr/bin/true"),
            dir.path(),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            settled(&error),
            (
                "roost-session exited early (status 0)",
                "roost-session exited before it was ready (exit status 0)"
            )
        );
    }

    #[tokio::test]
    async fn what_a_dying_launcher_said_on_stderr_is_in_the_detail() {
        let dir = short_dir();
        let bin = fake_launcher(
            dir.path(),
            session_launch::BIN_NAME,
            "echo boom >&2; exit 1",
        );
        let error = launch_into_nothing(&bin, dir.path(), Duration::from_secs(5)).await;
        assert_eq!(
            settled(&error),
            (
                "roost-session exited early (status 1)",
                "roost-session exited before it was ready (exit status 1): boom"
            )
        );
    }

    /// The likeliest early exit is a crash on start. `ExitStatus::code` is
    /// `None` for it, so a status-only reading would have nothing to say.
    /// The signal is `SIGKILL`, not a crash's `SIGSEGV`: a `SIGSEGV` runs
    /// the machine's core-dump handler (apport, systemd-coredump) before
    /// the launcher is reaped, which puts that handler's speed under the
    /// verdict budget and files a crash report on every run.
    #[tokio::test]
    async fn a_launcher_killed_by_a_signal_names_the_signal() {
        let dir = short_dir();
        let bin = fake_launcher(dir.path(), session_launch::BIN_NAME, "kill -KILL $$");
        let error = launch_into_nothing(&bin, dir.path(), Duration::from_secs(5)).await;
        assert_eq!(
            settled(&error),
            (
                "roost-session exited early (signal 9)",
                "roost-session exited before it was ready (signal 9)"
            )
        );
    }

    /// A launcher that has not exited may still be starting a daemon, so
    /// neither its closed stdout nor its silence settles anything.
    #[tokio::test]
    async fn a_launcher_still_alive_past_its_verdict_budget_stays_retryable() {
        for body in ["exec >&-\nexec sleep 30", "exec sleep 30"] {
            let dir = short_dir();
            let bin = fake_launcher(dir.path(), session_launch::BIN_NAME, body);
            let error = launch_into_nothing(&bin, dir.path(), Duration::from_millis(500)).await;
            transport(&error);
        }
    }

    /// The one confirm is there for this: a launcher that forked its
    /// daemon and then died before relaying the verdict. The daemon binds
    /// after the launcher is gone, and the attempt connects to it.
    #[tokio::test]
    async fn a_launcher_that_dies_after_forking_its_daemon_still_connects() {
        let dir = short_dir();
        let socket = dir.path().join("s.sock");
        let bound = dir.path().join("bind-now");
        let bin = fake_launcher(
            dir.path(),
            session_launch::BIN_NAME,
            &format!(
                "( sleep 0.3; : > '{}' ) </dev/null >/dev/null 2>&1 &\nexit 0",
                bound.display()
            ),
        );
        let fake = Fake::naming(SESSION_ID);
        let daemon = {
            let fake = fake.clone();
            let socket = socket.clone();
            tokio::spawn(async move {
                while !bound.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                fake.serve(&socket);
            })
        };

        launch_session(
            &bin,
            dir.path(),
            None,
            FirstProject::Seed,
            &socket,
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .await
        .expect("the confirm finds the daemon the launcher left behind");
        daemon.await.expect("the daemon bound");
        assert!(fake.identifies() >= 1, "and it was asked who it is");
    }

    /// The launch-path twin: a redial of a socket that was never there
    /// says so, instead of leaking `roost_ipc`'s `io error: No such
    /// file` over the honest reason the first attempt published.
    #[test]
    fn a_redial_of_a_missing_socket_says_no_session_is_running() {
        let socket = Path::new("/run/roost/roost.sock");
        let missing = roost_ipc::Error::Io(std::io::ErrorKind::NotFound.into());
        let refused = roost_ipc::Error::Io(std::io::ErrorKind::ConnectionRefused.into());
        let expected = "no session is running at /run/roost/roost.sock";

        assert_eq!(
            transport(&dial_failure(ConnectMode::Dial, socket, &missing)),
            expected
        );
        assert_eq!(
            transport(&dial_failure(ConnectMode::Dial, socket, &refused)),
            expected
        );

        // A mode that probed first found the socket live; it going away
        // between the probe and the dial is a race, and reporting it
        // literally is what makes that visible.
        assert_ne!(
            transport(&dial_failure(ConnectMode::IfPresent, socket, &missing)),
            expected
        );
        // And an error that is not the socket's absence is never
        // rewritten into a claim about the socket.
        assert_ne!(
            transport(&dial_failure(
                ConnectMode::Dial,
                socket,
                &roost_ipc::Error::Io(std::io::ErrorKind::PermissionDenied.into()),
            )),
            expected
        );
    }

    /// The pass-through contract C5 depends on: the mirror models
    /// workspace facts, and everything it does not model — `tab.effect`
    /// above all — reaches the feed verbatim inside the applied batch.
    ///
    /// And the mirror itself does *not*: the feed carries the wake, the
    /// shared handle carries the state.
    #[tokio::test]
    async fn an_applied_batch_carries_its_effects_through_verbatim() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let mirror = seeded_mirror(4);
        let host = HostId::new(9);
        let effect = EventEnvelope {
            event: ops::EVENT_TAB_EFFECT.into(),
            data: serde_json::json!({"tab_id": "7", "effect": "bell"}),
        };

        assert!(apply_batch(
            &mirror,
            EventBatch {
                revision: 5,
                events: vec![effect.clone()],
            },
            host,
            &feed,
        ));

        let items = feed_items(&mut rx);
        assert_eq!(items.len(), 1);
        let EngineFeed::HostWorkspace(tagged, event) = &items[0] else {
            panic!("a mirror delta is a HostWorkspace item");
        };
        assert_eq!(*tagged, host);
        let HostWorkspaceEvent::Applied {
            revision, events, ..
        } = event
        else {
            panic!("expected an applied batch");
        };
        assert_eq!(*revision, 5);
        assert_eq!(events, &[effect], "the envelope reaches C5 untouched");
        assert_eq!(
            mirror.read().revision,
            5,
            "and the state moved on the shared mirror, not on the feed"
        );
    }

    /// Plan 063 §D6's per-batch claim: **this** batch deleted a project
    /// and left the host with none.
    ///
    /// Three cases, and the middle one is the whole reason the claim is
    /// per batch rather than a mirror flag — "the mirror is empty" is
    /// equally true of a host nobody emptied, and auto-removing on that
    /// would forget a host for having been quiet.
    #[tokio::test]
    async fn only_the_batch_that_deleted_the_last_project_claims_it() {
        let deleted = |project: i64| EventEnvelope {
            event: ops::EVENT_PROJECT_DELETED.into(),
            data: serde_json::json!({ "project_id": project.to_string() }),
        };
        // 1. The delete that empties it.
        let (feed, mut rx) = crate::engine_feed::channel();
        let mirror = seeded_mirror(4);
        assert!(apply_batch(
            &mirror,
            EventBatch {
                revision: 5,
                events: vec![deleted(1)],
            },
            HostId::new(9),
            &feed,
        ));
        assert_eq!(emptied(&mut rx), Some(true));

        // 2. A batch that carries no delete, on a mirror that is
        // *already* empty. Every batch after the one above is this one,
        // and none of them may re-raise the claim.
        assert!(apply_batch(
            &mirror,
            EventBatch {
                revision: 6,
                events: vec![EventEnvelope {
                    event: ops::EVENT_ACTIVE_CHANGED.into(),
                    data: serde_json::json!({"project_id": "0", "tab_id": "0"}),
                }],
            },
            HostId::new(9),
            &feed,
        ));
        assert!(mirror.read().projects.is_empty(), "still empty");
        assert_eq!(emptied(&mut rx), Some(false));

        // 3. A delete that leaves something behind is not an emptying.
        let two = SharedMirror::new(HostMirror::from_list(
            TabListResult {
                projects: vec![
                    seeded_list(None).projects.remove(0),
                    Project {
                        id: 2,
                        name: "second".into(),
                        cwd: "/tmp".into(),
                        position: 1,
                        created_at: 0,
                        tabs: Vec::new(),
                    },
                ],
                revision: Some(4),
            },
            4,
        ));
        assert!(apply_batch(
            &two,
            EventBatch {
                revision: 5,
                events: vec![deleted(1)],
            },
            HostId::new(9),
            &feed,
        ));
        assert_eq!(emptied(&mut rx), Some(false));
    }

    /// The other two ways a host can look empty, and neither is a live
    /// delete (plan 063 §D6).
    ///
    /// **Empty at connect** is a `Reset` — a rebuild from a fenced
    /// `tab.list`, which carries no such claim at all, by construction:
    /// the variant has no field for one. That is what routes it to
    /// §D12's seed instead of to the auto-remove.
    ///
    /// **Replayed history** is a batch the snapshot already contains.
    /// The fence discards it, and a discarded batch publishes nothing —
    /// so a `project.deleted` the mirror was *built from* can never be
    /// mistaken for one that just happened.
    #[tokio::test]
    async fn an_empty_snapshot_and_a_replayed_delete_make_no_claim() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let empty = Arc::new(SharedMirror::new(HostMirror::from_list(
            TabListResult {
                projects: Vec::new(),
                revision: Some(4),
            },
            4,
        )));

        assert!(publish_workspace(
            &feed,
            HostId::new(9),
            HostWorkspaceEvent::Reset(Arc::clone(&empty)),
        ));
        let items = feed_items(&mut rx);
        assert!(
            matches!(
                &items[0],
                EngineFeed::HostWorkspace(_, HostWorkspaceEvent::Reset(_))
            ),
            "a connect's snapshot is a Reset, which has nowhere to put a delete claim"
        );

        // And the replay: the very delete the snapshot above already
        // reflects, arriving at a revision the fence covers.
        assert!(apply_batch(
            &empty,
            EventBatch {
                revision: 4,
                events: vec![EventEnvelope {
                    event: ops::EVENT_PROJECT_DELETED.into(),
                    data: serde_json::json!({"project_id": "1"}),
                }],
            },
            HostId::new(9),
            &feed,
        ));
        assert!(
            feed_items(&mut rx).is_empty(),
            "history below the fence never reaches the UI at all, let alone as a claim"
        );
    }

    /// The `became_empty_by_delete` of the one applied batch on `rx`.
    fn emptied(rx: &mut crate::engine_feed::EngineFeedReceiver) -> Option<bool> {
        let items = feed_items(rx);
        assert_eq!(items.len(), 1, "one batch, one wake");
        match &items[0] {
            EngineFeed::HostWorkspace(
                _,
                HostWorkspaceEvent::Applied {
                    became_empty_by_delete,
                    ..
                },
            ) => Some(*became_empty_by_delete),
            _ => None,
        }
    }

    /// A batch at or below the fence is already in the snapshot, so it
    /// must not reach the UI at all — publishing it would replay commits
    /// the mirror was built from.
    #[tokio::test]
    async fn a_batch_below_the_fence_publishes_nothing() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let mirror = seeded_mirror(4);

        assert!(apply_batch(
            &mirror,
            EventBatch {
                revision: 4,
                events: vec![EventEnvelope {
                    event: ops::EVENT_PROJECT_DELETED.into(),
                    data: serde_json::json!({"project_id": "1"}),
                }],
            },
            HostId::new(9),
            &feed,
        ));
        assert!(feed_items(&mut rx).is_empty());
        assert_eq!(mirror.read().projects.len(), 1, "and nothing was applied");
    }

    /// The hazard [`Resume::freeze`] exists for, walked end to end: a
    /// commit the replaced connection folds in *after* the set has
    /// seeded its replacement is still inside the gap the replacement
    /// asks for, and the `notification.fired` it carries reaches the UI
    /// exactly once, under the new incarnation.
    #[tokio::test]
    async fn a_frozen_checkpoint_survives_the_writer_it_replaces() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let held = Arc::new(seeded_mirror(7));
        let seeded = Resume {
            session_id: "s1".into(),
            mirror: Arc::clone(&held),
        }
        .freeze();

        let missed = EventBatch {
            revision: 8,
            events: vec![EventEnvelope {
                event: ops::EVENT_TAB_NOTIFICATION.into(),
                data: serde_json::json!({"tab_id": "7", "has_notification": true}),
            }],
        };
        // The old task's last apply, landing after the seed.
        assert!(held.apply_batch(&missed));

        // The new task reads its fence here and offers it; commit 8 is
        // inside the gap, so the session replays it.
        assert_eq!(
            seeded.mirror.read().revision,
            7,
            "a shared handle would already have been advanced to 8"
        );
        assert!(apply_batch(
            &seeded.mirror,
            missed.clone(),
            HostId::new(9),
            &feed,
        ));

        let published: Vec<u64> = feed_items(&mut rx)
            .into_iter()
            .filter_map(|item| match item {
                EngineFeed::HostWorkspace(_, HostWorkspaceEvent::Applied { revision, .. }) => {
                    Some(revision)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            published,
            vec![8],
            "the replayed commit must reach the UI exactly once"
        );
    }

    /// A run of commits costs one mirror and N wakes, never N mirrors.
    /// The old shape put a full workspace clone on an *unbounded*
    /// channel per commit, so a chatty host grew the client without
    /// bound.
    #[tokio::test]
    async fn a_burst_of_commits_publishes_wakes_and_not_workspaces() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let mirror = seeded_mirror(0);
        for revision in 1..=64 {
            assert!(apply_batch(
                &mirror,
                EventBatch {
                    revision,
                    events: Vec::new(),
                },
                HostId::new(9),
                &feed,
            ));
        }

        let items = feed_items(&mut rx);
        assert_eq!(items.len(), 64);
        for item in &items {
            let EngineFeed::HostWorkspace(_, HostWorkspaceEvent::Applied { .. }) = item else {
                panic!("a commit is an applied wake and nothing more");
            };
        }
        assert_eq!(
            mirror.read().revision,
            64,
            "the drain reads the latest state, not the one that woke it"
        );
    }

    #[test]
    fn jitter_stays_inside_the_unit_interval() {
        for _ in 0..1_000 {
            let value = jitter();
            assert!((0.0..=1.0).contains(&value), "{value}");
        }
    }

    /// A config for a host that is not there. Only the three fields the
    /// spawn rules read differ between these cases.
    fn config(socket: PathBuf, transport: HostTransport, mode: ConnectMode) -> ConnectionConfig {
        ConnectionConfig {
            host: "h1".into(),
            label: "local".into(),
            socket,
            transport,
            generation: 1,
            supersedes: None,
            mode,
            resume: None,
            client_build: "gb".into(),
            client: ClientHelloParams {
                client_id: "0123456789abcdef".into(),
                label: "test".into(),
            },
            theme: Arc::new(Mutex::new(super::super::blank_theme())),
            uploads: Uploads::default(),
            serving: queue::Serving::default(),
            spawn_bin: None,
            respawn: RespawnSlot::default(),
        }
    }

    /// A stub `roost-session` that identifies as `version` and leaves a
    /// mark if anything ever tries to start it.
    fn stub_session(dir: &Path, version: &str) -> (PathBuf, PathBuf) {
        let started = dir.join("started");
        let identity = serde_json::json!({
            "app_version": version,
            "session_protocol": roost_ipc::messages::SESSION_PROTOCOL_VERSION,
            "libghostty_build": "g",
        });
        let bin = fake_launcher(
            dir,
            session_launch::BIN_NAME,
            &format!(
                "if [ \"$1\" = identify ]; then printf '%s\\n' '{identity}'; exit 0; fi\n\
                 touch '{}'\nexit 1",
                started.display()
            ),
        );
        (bin, started)
    }

    fn pin(path: PathBuf, version: &str) -> SpawnPin {
        SpawnPin {
            launches: LaunchGate::new("h1", 1, crate::engine_feed::channel().0),
            path,
            identity: BuildId {
                version: version.into(),
                protocol: roost_ipc::messages::SESSION_PROTOCOL_VERSION,
                libghostty_build: "g".into(),
                ..BuildId::default()
            },
        }
    }

    /// A restart's pinned target is the only thing a spawn may run, and
    /// it is re-identified right before it runs (plan 076 D8): missing
    /// or changed, the attempt settles naming it, nothing is started,
    /// and the launch ladder is never consulted.
    #[tokio::test]
    async fn a_pinned_target_that_is_gone_or_changed_starts_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (bin, started) = stub_session(dir.path(), "0.0.22");
        let mut config = config(
            dir.path().join("absent.sock"),
            HostTransport::LocalSession,
            ConnectMode::SpawnIfMissing,
        );
        let shown = bin.display().to_string();

        config.spawn_bin = Some(pin(bin.clone(), "0.0.23"));
        match spawn_session(&config, FirstProject::Seed, config.spawn_bin.as_ref()).await {
            Err(AttemptError::Unrecoverable { reason, .. }) => {
                assert_eq!(
                    reason,
                    format!("restart target {shown} changed; nothing was started")
                );
            }
            other => panic!("a changed target must not start: {other:?}"),
        }

        config.spawn_bin = Some(pin(dir.path().join("missing"), "0.0.22"));
        match spawn_session(&config, FirstProject::Seed, config.spawn_bin.as_ref()).await {
            Err(AttemptError::Unrecoverable { reason, .. }) => {
                assert!(
                    reason.ends_with("missing is gone; nothing was started"),
                    "{reason}"
                );
            }
            other => panic!("a missing target must not start: {other:?}"),
        }
        assert!(!started.exists(), "nothing may have been launched");

        assert_eq!(
            pinned_binary(&pin(bin.clone(), "0.0.22"))
                .await
                .expect("unchanged"),
            bin
        );
    }

    /// The last settle of each launch a gate saw, from its feed.
    async fn launch_settled(feed: &mut crate::engine_feed::EngineFeedReceiver) -> u64 {
        let mut batch = crate::engine_feed::EngineBatch::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            while let Some(item) = feed.try_next(&mut batch) {
                if let EngineFeed::HostAction(event) = item {
                    if let crate::app::session_actions::ActionEvent::LaunchSettled {
                        generation,
                        ..
                    } = *event
                    {
                        return generation;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no launch settled");
    }

    /// Plan 076 D8: a restart given up on stops its pin launching
    /// anything more, and says whether a launch is still out; the last
    /// one out reports itself settled, naming the restart.
    #[tokio::test]
    async fn a_revoked_gate_launches_nothing_and_reports_the_last_launch_settled() {
        let (feed, mut rx) = crate::engine_feed::channel();
        let gate = LaunchGate::new("h1", 42, feed);
        let first = gate.begin().expect("open");
        let second = gate.begin().expect("open");
        assert!(gate.revoke(), "two launches are out");
        assert!(gate.begin().is_none(), "nothing launches once revoked");
        drop(first);
        let mut batch = crate::engine_feed::EngineBatch::default();
        assert!(
            std::iter::from_fn(|| rx.try_next(&mut batch))
                .next()
                .is_none(),
            "a launch is still out, so nothing has settled"
        );
        drop(second);
        assert_eq!(launch_settled(&mut rx).await, 42);
        assert!(!gate.revoke(), "nothing is out any more");

        let dir = tempfile::tempdir().expect("temp dir");
        let (bin, started) = stub_session(dir.path(), "0.0.22");
        let mut config = config(
            dir.path().join("absent.sock"),
            HostTransport::LocalSession,
            ConnectMode::SpawnIfMissing,
        );
        let revoked = pin(bin, "0.0.22");
        revoked.launches.revoke();
        config.spawn_bin = Some(revoked);
        match spawn_session(&config, FirstProject::Seed, config.spawn_bin.as_ref()).await {
            Err(AttemptError::Unrecoverable { reason, .. }) => {
                assert_eq!(reason, "the restart was cancelled; nothing was started");
            }
            other => panic!("a cancelled restart must not launch: {other:?}"),
        }
        assert!(!started.exists());
    }

    /// A restart's stub `roost-session`: it identifies as 0.0.22, and its
    /// `start` runs `body`.
    fn launching_stub(dir: &Path, body: &str) -> PathBuf {
        let identity = serde_json::json!({
            "app_version": "0.0.22",
            "session_protocol": roost_ipc::messages::SESSION_PROTOCOL_VERSION,
            "libghostty_build": "g",
        });
        fake_launcher(
            dir,
            session_launch::BIN_NAME,
            &format!(
                "if [ \"$1\" = identify ]; then printf '%s\\n' '{identity}'; exit 0; fi\n{body}"
            ),
        )
    }

    async fn until_exists(path: &Path) {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A disconnect drops the attempt waiting on a restart's launch; the
    /// launcher it started runs on to its own end rather than being
    /// killed or orphaned, and only then is the launch settled.
    #[tokio::test]
    async fn a_pinned_launch_outlives_the_attempt_that_started_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let started = dir.path().join("started");
        let release = dir.path().join("release");
        let finished = dir.path().join("finished");
        let bin = launching_stub(
            dir.path(),
            &format!(
                "touch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\ntouch '{}'\n\
                 printf 'error: a stub\\n'\nexit 1\n",
                started.display(),
                release.display(),
                finished.display()
            ),
        );
        let (feed, mut rx) = crate::engine_feed::channel();
        let mut pinned = pin(bin, "0.0.22");
        pinned.launches = LaunchGate::new("h1", 7, feed);
        let socket = dir.path().join("absent.sock");

        tokio::select! {
            outcome = pinned_spawn_within(&pinned, socket.clone(), FirstProject::Seed, Duration::ZERO) => {
                panic!("the launcher is held until released: {outcome:?}")
            }
            () = until_exists(&started) => {}
        }
        assert!(pinned.launches.revoke(), "its launch is still out");
        std::fs::write(&release, b"").expect("release the launcher");
        assert_eq!(launch_settled(&mut rx).await, 7);
        assert!(
            finished.exists(),
            "the launcher ran to its own end before the launch settled"
        );
    }

    /// A launch that ended without a serving session — the launcher gave
    /// up waiting, as a real one does, with its daemon still starting — is
    /// held as out until something answers at the socket, and settles
    /// then rather than at the launcher's answer.
    #[tokio::test]
    async fn a_launch_whose_daemon_may_still_bind_is_held_until_it_answers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let bin = launching_stub(
            dir.path(),
            "printf 'error: the session did not report ready in time\\n'\nexit 1\n",
        );
        let (feed, mut rx) = crate::engine_feed::channel();
        let mut pinned = pin(bin, "0.0.22");
        pinned.launches = LaunchGate::new("h1", 9, feed);
        let socket = dir.path().join("late.sock");

        let outcome = pinned_spawn_within(
            &pinned,
            socket.clone(),
            FirstProject::Seed,
            DAEMON_START_GRACE,
        )
        .await;
        assert!(
            outcome.is_err(),
            "the attempt hears the failure at once: {outcome:?}"
        );
        let mut batch = crate::engine_feed::EngineBatch::default();
        assert!(
            std::iter::from_fn(|| rx.try_next(&mut batch))
                .next()
                .is_none(),
            "the daemon's fate is unknown, so the launch is still out"
        );
        assert!(pinned.launches.revoke());

        let daemon = tokio::net::UnixListener::bind(&socket).expect("bind the late daemon");
        tokio::spawn(answer_identify(daemon));
        assert_eq!(launch_settled(&mut rx).await, 9);
    }

    /// A stand-in session that answers `session.identify` and nothing
    /// else.
    async fn answer_identify(listener: tokio::net::UnixListener) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value =
                        serde_json::from_str(&line).expect("a request");
                    let id = request["id"]
                        .as_str()
                        .and_then(|id| id.parse().ok())
                        .expect("an id");
                    let answer = roost_ipc::messages::Response::ok(
                        id,
                        serde_json::to_value(roost_ipc::messages::SessionIdentify::default())
                            .expect("an identity"),
                    );
                    let mut frame = serde_json::to_vec(&answer).expect("a frame");
                    frame.push(b'\n');
                    if write.write_all(&frame).await.is_err() {
                        return;
                    }
                }
            });
        }
    }

    /// Nothing short of an answer ends the wait: a path that is not a
    /// socket, or a socket that accepts and never answers, keeps the
    /// launch out for the whole grace.
    #[tokio::test(start_paused = true)]
    async fn only_an_answering_session_ends_the_grace_early() {
        let dir = tempfile::tempdir().expect("temp dir");
        let grace = Duration::from_secs(30);

        let file = dir.path().join("not-a-socket");
        std::fs::write(&file, b"").expect("a regular file");
        let started = tokio::time::Instant::now();
        await_serving(&file, grace).await;
        assert!(started.elapsed() >= grace, "a regular file is no session");

        let silent = dir.path().join("silent.sock");
        let _held = tokio::net::UnixListener::bind(&silent).expect("bind");
        let started = tokio::time::Instant::now();
        await_serving(&silent, grace).await;
        assert!(
            started.elapsed() >= grace,
            "a socket nobody answers on is no session"
        );

        let answering = dir.path().join("answering.sock");
        tokio::spawn(answer_identify(
            tokio::net::UnixListener::bind(&answering).expect("bind"),
        ));
        let started = tokio::time::Instant::now();
        await_serving(&answering, grace).await;
        assert!(started.elapsed() < grace, "an answer ends the wait");
    }

    /// A dial-mode attempt never probes and never spawns, which is what
    /// makes a retry after a mid-session drop safe to run on any host.
    #[tokio::test]
    async fn dial_mode_never_touches_the_spawn_ladder() {
        let config = config(
            PathBuf::from("/nonexistent/roost-host-conn-test.sock"),
            HostTransport::LocalSession,
            ConnectMode::Dial,
        );
        assert!(
            ensure_socket_among(&config, ConnectMode::Dial, never_probed)
                .await
                .is_ok()
        );
    }

    /// A slot whose session was lost without a word is started again —
    /// but only where the app named it, only when nothing answers its
    /// socket, and only [`MAX_RESPAWNS`] times in a row: a session that
    /// cannot stay up ends in a settle the window can show, not a loop.
    #[test]
    fn a_lost_session_is_started_again_only_while_allowed_and_only_so_often() {
        let mut respawns = Respawns::default();
        assert_eq!(respawns.retry(false, false), Retry::Dial, "not the slot");
        assert_eq!(
            respawns.retry(true, true),
            Retry::Dial,
            "something answers: dial whoever it is"
        );
        assert_eq!(respawns.spent, 0, "a dial costs nothing");
        for _ in 0..MAX_RESPAWNS {
            assert_eq!(respawns.retry(true, false), Retry::Respawn);
        }
        assert_eq!(respawns.retry(true, false), Retry::GiveUp);
        assert_eq!(
            respawns.retry(true, true),
            Retry::Dial,
            "a session somebody else started is still dialed after the count is spent"
        );

        respawns.served(RESPAWN_STABLE - Duration::from_millis(1));
        assert_eq!(
            respawns.retry(true, false),
            Retry::GiveUp,
            "a session that died young does not start the count over"
        );
        respawns.served(RESPAWN_STABLE);
        assert_eq!(
            respawns.retry(true, false),
            Retry::Respawn,
            "one that stayed up does"
        );
    }

    /// What the window shows once the count is spent: a band line short
    /// enough for the band, and the loss behind it in the detail that
    /// makes it a settle ([`HostConnState::session_is_gone`]).
    #[test]
    fn giving_up_names_the_last_loss_in_the_detail() {
        let (reason, detail) = respawns_exhausted("session ended");
        assert_eq!(reason, "roost-session could not be restarted");
        assert!(detail.ends_with("the last loss: session ended"), "{detail}");
        let mut machine = HostStateMachine::new(true);
        let settled = machine.settled(reason, detail);
        assert!(settled.session_is_gone());
        assert_eq!(settled.retry_in(), None, "nothing tries again on its own");
    }

    /// The slot cell names one host at a time, and says when that moved.
    #[test]
    fn the_respawn_slot_names_only_the_host_it_was_given() {
        let slot = RespawnSlot::default();
        assert!(!slot.names("h1"));
        assert!(slot.set(Some("h1")));
        assert!(!slot.set(Some("h1")), "the same answer is no change");
        assert!(slot.clone().names("h1"), "every task shares the one cell");
        assert!(!slot.names("h2"));
        assert!(slot.set(None));
        assert!(!slot.names("h1"));
    }

    /// A respawn starts the session the way a launch does — seeded, from
    /// the launch ladder — and never from a restart's pin, which is
    /// revoked once that restart ends and would refuse with "the restart
    /// was cancelled" on a crash long after it. Every other mode keeps
    /// the plan it had.
    #[test]
    fn a_respawn_seeds_from_the_ladder_and_never_from_a_restart_pin() {
        let (feed, _rx) = crate::engine_feed::channel();
        let pinned = SpawnPin {
            path: PathBuf::from("/nonexistent/roost-session"),
            identity: BuildId::default(),
            launches: LaunchGate::new("h1", 1, feed),
        };
        let plan = |mode| spawn_plan(mode, Some(&pinned)).map(|(seed, pin)| (seed, pin.is_some()));
        assert_eq!(
            plan(ConnectMode::Respawn),
            Some((FirstProject::Seed, false))
        );
        assert_eq!(
            plan(ConnectMode::SpawnIfMissing),
            Some((FirstProject::Seed, true))
        );
        assert_eq!(
            plan(ConnectMode::SpawnUnseeded),
            Some((FirstProject::Withheld, true))
        );
        assert_eq!(plan(ConnectMode::IfPresent), None);
        assert_eq!(plan(ConnectMode::Dial), None);
    }

    /// A respawn that finds the session already back dials it: the probe
    /// runs first, exactly as a launch's does.
    #[tokio::test]
    async fn a_respawn_onto_a_live_socket_dials_without_spawning() {
        let dir = short_dir();
        let socket = dir.path().join("live.sock");
        let _listener = tokio::net::UnixListener::bind(&socket).expect("bind");
        let config = config(socket, HostTransport::LocalSession, ConnectMode::Respawn);
        assert!(
            ensure_socket_among(&config, ConnectMode::Respawn, never_probed)
                .await
                .is_ok()
        );
    }

    /// Only this machine's own session is ever started again: a socket
    /// host that names the slot by mistake still refuses to spawn.
    #[tokio::test]
    async fn a_respawn_never_starts_a_remote_session() {
        let config = config(
            PathBuf::from("/nonexistent/roost-host-conn-remote.sock"),
            HostTransport::UnixSocket,
            ConnectMode::Respawn,
        );
        let error = ensure_socket_among(&config, ConnectMode::Respawn, || {
            panic!("a remote host must not read the old-path gate")
        })
        .await
        .expect_err("no spawn");
        let AttemptError::Transport(reason) = error else {
            panic!("expected a transport outcome, got {error:?}");
        };
        assert!(reason.contains("localhost"), "{reason}");
    }

    /// The old-path candidates for a case that must not look at any.
    fn never_probed() -> roost_ipc::old_session::Candidates {
        roost_ipc::old_session::Candidates::Closed("this test probes no old path")
    }

    /// A scratch session on an old path, answering `session.identify` as
    /// a pre-M2 build would.
    fn old_path_sentinel(socket: &Path) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let listener = tokio::net::UnixListener::bind(socket).expect("bind the sentinel");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = tokio::io::BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value =
                            serde_json::from_str(&line).expect("a request");
                        let id = request["id"].as_str().and_then(|id| id.parse().ok());
                        let identity = roost_ipc::messages::SessionIdentify {
                            session_protocol: 6,
                            session_id: "old-1".into(),
                            ..Default::default()
                        };
                        let answer = roost_ipc::messages::Response::ok(
                            id.expect("an id"),
                            serde_json::to_value(identity).expect("an identity"),
                        );
                        let mut frame = serde_json::to_vec(&answer).expect("a frame");
                        frame.push(b'\n');
                        if write.write_all(&frame).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }

    /// Plan 083 A-3: nothing at the configured socket and this machine's
    /// session on an old path is a restart prompt naming that path — for
    /// every mode that probes, the spawning ones included, so nothing is
    /// started beside it.
    #[tokio::test]
    async fn a_session_on_an_old_path_needs_a_restart_and_nothing_is_spawned() {
        let dir = short_dir();
        let old_dir = dir.path().join("old");
        std::fs::create_dir(&old_dir).unwrap();
        std::fs::set_permissions(
            &old_dir,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .unwrap();
        let old_socket = old_dir.join("roost.sock");
        old_path_sentinel(&old_socket);
        let configured = dir.path().join("new.sock");
        for mode in [
            ConnectMode::IfPresent,
            ConnectMode::SpawnIfMissing,
            ConnectMode::SpawnUnseeded,
        ] {
            let config = config(configured.clone(), HostTransport::LocalSession, mode);
            let error = ensure_socket_among(&config, mode, || {
                roost_ipc::old_session::Candidates::Test(old_socket.clone())
            })
            .await
            .expect_err("a session on an old path is not a connection");
            let AttemptError::Incompatible(mismatch) = error else {
                panic!("{mode:?}: expected a restart prompt, got {error:?}");
            };
            assert_eq!(
                mismatch.kind,
                super::super::state::MismatchKind::OldSocketPath
            );
            assert_eq!(mismatch.old_socket.as_deref(), Some(old_socket.as_path()));
            assert_eq!(
                mismatch.restart,
                super::super::state::RestartAction::RestartLocal
            );
            assert_eq!(mismatch.session_id, "old-1");
            assert!(!configured.exists(), "{mode:?}: nothing was started");
        }
    }

    /// Only this machine's own session is looked for on an old path: a
    /// remote socket host is a plain absent socket.
    #[tokio::test]
    async fn a_remote_socket_host_never_looks_at_old_paths() {
        let config = config(
            PathBuf::from("/nonexistent/roost-host-conn-remote.sock"),
            HostTransport::UnixSocket,
            ConnectMode::IfPresent,
        );
        let error = ensure_socket_among(&config, ConnectMode::IfPresent, || {
            panic!("a remote host must not read the old-path gate")
        })
        .await
        .expect_err("absent");
        assert!(matches!(error, AttemptError::Transport(_)), "{error:?}");
    }

    /// Connect-if-present is the launch rule: an absent socket is a
    /// disconnected host, never a spawned daemon.
    #[tokio::test]
    async fn if_present_reports_an_absent_socket_without_spawning() {
        let socket = std::env::temp_dir().join(format!(
            "roost-host-conn-absent-{}-{:?}.sock",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_file(&socket);
        let config = config(socket, HostTransport::LocalSession, ConnectMode::IfPresent);
        let error = ensure_socket_among(&config, ConnectMode::IfPresent, never_probed)
            .await
            .expect_err("an absent socket is not a connection");
        let AttemptError::Transport(reason) = error else {
            panic!("an absent socket is a transport outcome");
        };
        assert!(reason.contains("no session is running"), "{reason}");
    }

    /// Spawn-if-missing is localhost-only: an `ssh -L` forward that is
    /// down is not something this client can start.
    #[tokio::test]
    async fn a_remote_host_is_never_spawned() {
        let config = config(
            PathBuf::from("/nonexistent/roost-host-conn-remote.sock"),
            HostTransport::UnixSocket,
            ConnectMode::SpawnIfMissing,
        );
        let error = spawn_session(&config, FirstProject::Seed, None)
            .await
            .expect_err("no spawn");
        let AttemptError::Transport(reason) = error else {
            panic!("expected a transport outcome");
        };
        assert!(reason.contains("localhost"), "{reason}");
    }

    /// The fence rule from `ipc.md` #tablist: a session socket carries
    /// the snapshot's revision. Falling back to the subscribe ack looks
    /// harmless and is not — the ack is only a floor, so a snapshot
    /// taken further ahead would leave the fence low and the batches in
    /// between would be applied twice. The attempt fails instead.
    #[tokio::test]
    async fn a_snapshot_without_a_revision_fails_the_attempt() {
        let error = super::snapshot_fence(seeded_list(None), 7)
            .expect_err("a UI socket's answer is not a session's");
        let AttemptError::Transport(reason) = error else {
            panic!("a contract violation is a failed, retryable attempt");
        };
        assert!(reason.contains("revision"), "{reason}");

        // The pair still fences at the higher of the two.
        let mirror = super::snapshot_fence(seeded_list(Some(4)), 9).unwrap();
        assert_eq!(mirror.revision, 9, "the ack is a floor");
        let mirror = super::snapshot_fence(seeded_list(Some(12)), 9).unwrap();
        assert_eq!(mirror.revision, 12, "and the snapshot may be past it");
    }

    /// The disconnect signal has to be level-triggered: a task that is
    /// between two `select!` arms when it fires still has to see it,
    /// because the signal is now the *only* thing that stops the task.
    #[tokio::test]
    async fn a_disconnect_signalled_with_nobody_parked_is_still_seen() {
        let shutdown = Shutdown::default();
        shutdown.request();
        tokio::time::timeout(Duration::from_secs(5), shutdown.requested())
            .await
            .expect("a signal raised before the wait must not be lost");
        // And it stays raised for every later waiter.
        tokio::time::timeout(Duration::from_secs(5), shutdown.requested())
            .await
            .expect("the signal is level-triggered, not a one-shot");
    }

    /// Both of a task's waiters — the connection loop and its grace
    /// timer — must wake. Waking only the first-parked would leave the
    /// loop asleep behind the timer and turn every disconnect into a
    /// cancellation at the end of the grace.
    #[tokio::test]
    async fn a_disconnect_wakes_every_waiter_that_is_parked_on_it() {
        let shutdown = Arc::new(Shutdown::default());
        let parked: Vec<_> = (0..2)
            .map(|_| {
                let waiting = Arc::clone(&shutdown);
                tokio::spawn(async move { waiting.requested().await })
            })
            .collect();
        tokio::task::yield_now().await;

        shutdown.request();

        for waiter in parked {
            tokio::time::timeout(Duration::from_secs(5), waiter)
                .await
                .expect("every parked waiter must wake")
                .expect("and not panic");
        }
    }

    /// Plan 063 §D10/§D6: an intent issued for a connection this task has
    /// since replaced must not run on its successor.
    ///
    /// The window is real and not a theoretical one: this task's retry
    /// ladder drains the same receiver across attempts, and the main
    /// thread goes on believing the old incarnation is live until it
    /// drains the `Disconnected` off the feed. Against a session that
    /// restarted and re-minted its ids, a forwarded
    /// `project.delete {"project_id": "1"}` served by the replacement
    /// deletes a project the caller never named.
    #[tokio::test]
    async fn an_intent_issued_for_a_replaced_connection_is_refused_not_rerouted() {
        let (ops, mut ops_rx) = super::super::queue::HostOps::channel();
        let issued = HostId::new(4);
        let queued = ops.call_at(issued, "project.delete", serde_json::json!({}));
        let intent = ops_rx.recv().await.expect("the intent is on the queue");

        // A different incarnation on the same queue: refused here, and
        // answered rather than dropped, so the caller never waits.
        assert!(admit(HostId::new(5), intent).is_none());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), queued)
                .await
                .expect("a refused intent must still be answered"),
            Err(HostOpError::Disconnected)
        );

        // The connection it was issued for still runs it.
        let _alive = ops.call_at(issued, "project.delete", serde_json::json!({}));
        let intent = ops_rx.recv().await.expect("the second intent");
        assert!(admit(issued, intent).is_some());

        // And an unfenced administrative op is correct on whichever
        // connection serves it, so it is admitted either way.
        let _push = ops.call(ops::SESSION_SET_THEME, serde_json::json!({}));
        let intent = ops_rx.recv().await.expect("the third intent");
        assert!(admit(HostId::new(9), intent).is_some());
    }

    /// #474: an acknowledgement belongs to the incarnation that minted
    /// the generation it names, and to no other.
    ///
    /// The window is the same one above — the queue outlives the
    /// connection — and the damage is specific to this op. A replacement
    /// session counts its raises from one again, so the clear the UI
    /// built for the session that died matches an *unseen* raise on its
    /// successor and takes it down. The unconditional form a click
    /// enqueues is worse rather than safer: it matches without even
    /// looking.
    #[tokio::test]
    async fn a_clear_built_against_one_incarnation_never_lands_on_its_replacement() {
        let (ops, mut ops_rx) = super::super::queue::HostOps::channel();
        let dead = HostId::new(4);
        let tab = roost_ui_model::keys::TabKey::new(dead, 3);

        // Both forms: the automatic acknowledgement naming a raise, and
        // the click that names none.
        for generation in [Some(1), None] {
            assert!(ops
                .send(crate::app::clear_notification_intent(tab, generation))
                .is_ok());
            let intent = ops_rx.recv().await.expect("the clear is on the queue");
            assert_eq!(intent.op, ops::TAB_CLEAR_NOTIFICATION);
            assert!(
                admit(HostId::new(5), intent).is_none(),
                "the replacement session must never serve a clear built for its predecessor"
            );
        }

        // The incarnation it was built for still runs it.
        assert!(ops
            .send(crate::app::clear_notification_intent(tab, Some(1)))
            .is_ok());
        let intent = ops_rx.recv().await.expect("the third clear");
        assert!(admit(dead, intent).is_some());
    }

    /// Plan 072 D5: a background resize queued for the local session
    /// before it restarted must not resize whatever the replacement has
    /// since minted under the same tab id.
    #[tokio::test]
    async fn a_background_resize_queued_before_a_reconnect_never_lands_on_its_replacement() {
        let (queue, mut worker) = super::super::queue::HostOps::channel();
        let dead = HostId::new(4);
        let tab = roost_ui_model::keys::TabKey::new(dead, 3);
        let targets = [crate::app::background_resize::Target {
            tab,
            grid: (120, 40),
            epoch: 0,
            mirror: 0,
        }];

        let refused = crate::app::background_resize::send_wave(&queue, &targets);
        let intent = worker.recv().await.expect("the resize is on the queue");
        assert_eq!(intent.op, ops::TAB_RESIZE);
        assert!(
            admit(HostId::new(5), intent).is_none(),
            "the replacement session must never serve a resize built for its predecessor"
        );
        let answered = tokio::time::timeout(Duration::from_secs(5), refused)
            .await
            .expect("a refused resize must still be answered");
        assert_eq!(answered[0].result, Err(HostOpError::Disconnected));

        let _alive = crate::app::background_resize::send_wave(&queue, &targets);
        let intent = worker.recv().await.expect("the second resize");
        assert!(admit(dead, intent).is_some());
    }

    /// The disconnect contract end to end, and what lets `HostConn::drop`
    /// signal instead of aborting: the task ends, and everything on its
    /// queue is *answered* rather than dropped with its reply channel.
    #[tokio::test]
    async fn a_finished_task_answers_its_queue_and_then_refuses() {
        let (feed, _rx) = crate::engine_feed::channel();
        let (ops, ops_rx) = super::super::queue::HostOps::channel();
        let shutdown = Arc::new(Shutdown::default());
        let queued = ops.call("tab.open", serde_json::json!({}));

        let task = tokio::spawn(run(
            // Remote + dial, so the attempt fails at once and no retry
            // is scheduled: the task reaches its epilogue on its own.
            config(
                PathBuf::from("/nonexistent/roost-host-conn-epilogue.sock"),
                HostTransport::UnixSocket,
                ConnectMode::Dial,
            ),
            HostIdMinter::new(),
            ops_rx,
            feed,
            Arc::clone(&shutdown),
        ));

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), queued)
                .await
                .expect("a queued intent must be answered, not stranded"),
            Err(HostOpError::Disconnected)
        );
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the task ends")
            .expect("and does not panic");
        assert_eq!(
            ops.call("tab.open", serde_json::json!({})).await,
            Err(HostOpError::WorkerGone),
            "the closed queue refuses rather than swallowing"
        );
    }

    #[test]
    fn a_shutting_down_refusal_becomes_a_stop() {
        let stop = AttemptError::from(ClientError::Server {
            code: "shutting-down".into(),
            message: "latched".into(),
        });
        assert!(matches!(stop, AttemptError::Stopping(reason) if reason == "stop"));

        let other = AttemptError::from(ClientError::Server {
            code: "invalid-param".into(),
            message: "nope".into(),
        });
        assert!(matches!(other, AttemptError::Transport(_)));
    }

    /// The op that runs a five-agent install on a possibly NFS-mounted
    /// `$HOME` does not share the budget sized for a `tab.list`.
    #[test]
    fn the_agent_hooks_op_gets_its_own_budget() {
        assert!(op_budget(ops::SESSION_SET_AGENT_HOOKS) > op_budget(ops::TAB_LIST));
        assert_eq!(op_budget(ops::TAB_LIST), leg());
    }

    // ---- the upload lane (plan 047 §3.3) -------------------------------

    use std::sync::atomic::{AtomicU64, AtomicUsize};

    use roost_ipc::messages::{SessionPutFileParams, SessionPutFileResult};
    use tokio::sync::oneshot;

    use super::super::upload::{UploadSource, Uploads};

    /// Where [`Fake`] claims to have landed a file — the shape §3.1
    /// pins, all of it inside the paste-safe grammar.
    const FILES_ROOT: &str = "/home/c/.cache/roost-session/files/4b9d1e7f0a3c5e21";

    /// How [`Fake`] answers `session.put_file`.
    #[derive(Clone)]
    enum PutFile {
        /// Land it under [`FILES_ROOT`] and answer honestly.
        Land,
        /// Read the first `n` frames and never answer them; land the
        /// rest. `usize::MAX` is "never answer anything".
        HoldFirst(usize),
        /// Answer with this, whatever was sent.
        Reply(SessionPutFileResult),
        /// Refuse with this code.
        Refuse(&'static str),
    }

    /// How [`Fake`] answers `events.subscribe`.
    ///
    /// Every arm scripts the **resume** only. A fresh subscribe always
    /// succeeds, because a refusal that had nothing to fall back to
    /// would prove nothing about the fallback.
    #[derive(Clone, Copy)]
    enum Subscribe {
        /// Serve it: the ack echoes the fence, as the contract requires.
        Serve,
        /// Ack this revision instead — a session contradicting its own
        /// echo.
        Ack(u64),
        /// Refuse with this code.
        Refuse(&'static str),
        /// Close the connection without answering, while
        /// [`Fake::resume_drops`] lasts — the wire dying on the resume
        /// dial, and then healing.
        Close,
    }

    /// Count one send of a scripted op down, and say whether the script
    /// arms on this one: the counter runs out when `checked_sub` returns
    /// `None`, which is the `Err` this reads.
    fn armed(skips: &AtomicUsize) -> bool {
        skips
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |skips| {
                skips.checked_sub(1)
            })
            .is_err()
    }

    /// A session that serves the whole prologue, scripts
    /// `session.put_file`, and can hold one control op unanswered or cut
    /// its event stream on cue.
    ///
    /// Every connection is served by its own task, which is the point:
    /// an upload dials the socket afresh, so the stall below holds the
    /// *control* connection and nothing else.
    #[derive(Clone)]
    struct Fake {
        /// The incarnation this session names on every ack — `identify`
        /// and `events.subscribe` alike, which is what lets a test point
        /// the two legs of one subscribe at two sessions.
        session_id: &'static str,
        put_file: PutFile,
        /// A control op this session reads and does not answer until
        /// [`Self::release`] is signalled.
        stall: Option<&'static str>,
        /// How many times [`Self::stall`]'s op is answered normally
        /// before the stall arms. `0` stalls the first one; a test whose
        /// subject is a *reconnect* skips the first connection's.
        stall_skips: Arc<AtomicUsize>,
        release: Arc<Shutdown>,
        /// Raised once the stalled op has been read.
        stalled: Arc<Shutdown>,
        /// Raised once a `session.put_file` frame has been read.
        uploading: Arc<Shutdown>,
        /// Close a subscribed connection when this is signalled, at most
        /// `cuts` times — the signal is level-triggered, so a reconnect
        /// must not be cut by the same one.
        cut: Arc<Shutdown>,
        cuts: Arc<AtomicUsize>,
        /// Every `session.identify` — the op a *reconnect* re-runs.
        identifies: Arc<AtomicUsize>,
        /// Every `session.set_theme`, so a re-seeded palette is
        /// countable.
        themes: Arc<AtomicUsize>,
        /// One permit, one `event.batch` frame written onto a subscribed
        /// connection. Edge-triggered on purpose: the level-triggered
        /// signals above cannot express "one more, now".
        emit: Arc<tokio::sync::Semaphore>,
        /// The revision the next emitted batch carries, starting one past
        /// the fence every prologue agrees on.
        next_emit: Arc<AtomicU64>,
        /// A refusal this session answers one named op with, whatever
        /// else it would have said. Unlike [`Self::theme_refusal`] it can
        /// name an op the prologue never sends, so a connection can be
        /// established and *then* refused.
        refuse_op: Option<(&'static str, &'static str)>,
        /// How many times [`Self::refuse_op`]'s op is answered normally
        /// before the refusal arms, so an op the prologue *does* send
        /// can still be refused on the round after it.
        refuse_skips: Arc<AtomicUsize>,
        puts: Arc<AtomicUsize>,
        dials: Arc<AtomicUsize>,
        subscribe: Subscribe,
        /// Remaining resume offers [`Subscribe::Close`] hangs up on.
        resume_drops: Arc<AtomicUsize>,
        /// Every `events.subscribe` this session was sent, in order.
        /// The record "did this reconnect resume?" is read off.
        subscribes: Arc<Mutex<Vec<EventsSubscribeParams>>>,
        /// Every op name this session was sent, in order — the only way
        /// to say "and *this* one never reached the wire".
        seen: Arc<Mutex<Vec<String>>>,
        /// How many `tab.list` snapshots it has been asked for. A
        /// resumed reconnect takes none, which is the whole of R11.
        tab_lists: Arc<AtomicUsize>,
        /// Subscribed connections whose peer has hung up. Read through
        /// [`Self::held_streams`].
        streams_ended: Arc<AtomicUsize>,
        /// What `session.identify` reports as `persist_error`, settable
        /// mid-connection so a test can make the standing value move
        /// while the only event that announces it is being lost.
        persist_error: Arc<Mutex<Option<String>>>,
        /// A failure this session starts reporting the moment it has
        /// answered one `session.identify` — the prologue's own gap,
        /// between the gate and the subscription that would have carried
        /// the announcement.
        fails_after_identify: Arc<Mutex<Option<String>>>,
        /// An op this session hangs up on instead of answering, the
        /// first `hang_ups` times it is sent.
        hang_up_on: Option<&'static str>,
        hang_ups: Arc<AtomicUsize>,
    }

    impl Fake {
        fn new(put_file: PutFile) -> Fake {
            Fake {
                session_id: SESSION_ID,
                put_file,
                stall: None,
                stall_skips: Arc::new(AtomicUsize::new(0)),
                release: Arc::new(Shutdown::default()),
                stalled: Arc::new(Shutdown::default()),
                uploading: Arc::new(Shutdown::default()),
                cut: Arc::new(Shutdown::default()),
                cuts: Arc::new(AtomicUsize::new(0)),
                identifies: Arc::new(AtomicUsize::new(0)),
                themes: Arc::new(AtomicUsize::new(0)),
                emit: Arc::new(tokio::sync::Semaphore::new(0)),
                next_emit: Arc::new(AtomicU64::new(SESSION_REVISION + 1)),
                refuse_op: None,
                refuse_skips: Arc::new(AtomicUsize::new(0)),
                puts: Arc::new(AtomicUsize::new(0)),
                dials: Arc::new(AtomicUsize::new(0)),
                subscribe: Subscribe::Serve,
                resume_drops: Arc::new(AtomicUsize::new(0)),
                subscribes: Arc::new(Mutex::new(Vec::new())),
                seen: Arc::new(Mutex::new(Vec::new())),
                tab_lists: Arc::new(AtomicUsize::new(0)),
                streams_ended: Arc::new(AtomicUsize::new(0)),
                persist_error: Arc::new(Mutex::new(None)),
                fails_after_identify: Arc::new(Mutex::new(None)),
                hang_up_on: None,
                hang_ups: Arc::new(AtomicUsize::new(0)),
            }
        }

        /// A plain session that calls itself `session_id`.
        fn naming(session_id: &'static str) -> Fake {
            Fake {
                session_id,
                ..Fake::new(PutFile::Land)
            }
        }

        fn refusing_the_resume(mut self, code: &'static str) -> Fake {
            self.subscribe = Subscribe::Refuse(code);
            self
        }

        fn acking_the_resume(mut self, revision: u64) -> Fake {
            self.subscribe = Subscribe::Ack(revision);
            self
        }

        fn dropping_resumes(mut self, times: usize) -> Fake {
            self.resume_drops.store(times, Ordering::Release);
            self.subscribe = Subscribe::Close;
            self
        }

        fn snapshots(&self) -> usize {
            self.tab_lists.load(Ordering::Acquire)
        }

        fn identifies(&self) -> usize {
            self.identifies.load(Ordering::Acquire)
        }

        /// This session starts failing to save once it has answered one
        /// `session.identify` — i.e. inside the prologue, after the gate
        /// and before the subscription.
        fn saving_fails_after_the_gate(self, error: &str) -> Fake {
            *self
                .fails_after_identify
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
            self
        }

        /// From now on, this session says it cannot write its layout.
        fn saving_fails(&self, error: &str) {
            *self
                .persist_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
        }

        /// Subscribed connections whose peer is still on the other end.
        /// Only an event pump reads an event stream, and it holds the
        /// connection for as long as it lives — so zero is the proof that
        /// none was spawned on a stream this session answered.
        fn held_streams(&self) -> usize {
            self.subscribes()
                .len()
                .saturating_sub(self.streams_ended.load(Ordering::Acquire))
        }

        /// Every op this session was sent, in arrival order.
        fn seen(&self) -> Vec<String> {
            self.seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn subscribes(&self) -> Vec<EventsSubscribeParams> {
            self.subscribes
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }

        fn stalling(mut self, op: &'static str) -> Fake {
            self.stall = Some(op);
            self
        }

        /// Stall `op`, but only from the `skips + 1`th time it is sent.
        fn stalling_after(mut self, op: &'static str, skips: usize) -> Fake {
            self.stall = Some(op);
            self.stall_skips.store(skips, Ordering::Release);
            self
        }

        /// Close the connection on `op`, unanswered, the first `times`
        /// times it is sent.
        fn hanging_up_on(mut self, op: &'static str, times: usize) -> Fake {
            self.hang_up_on = Some(op);
            self.hang_ups.store(times, Ordering::Release);
            self
        }

        /// Refuse one op by name, however often it is sent.
        fn refusing(mut self, op: &'static str, code: &'static str) -> Fake {
            self.refuse_op = Some((op, code));
            self
        }

        /// Refuse `op`, but only from the `skips + 1`th time it is sent.
        fn refusing_after(self, op: &'static str, code: &'static str, skips: usize) -> Fake {
            let fake = self.refusing(op, code);
            fake.refuse_skips.store(skips, Ordering::Release);
            fake
        }

        /// Write one more `event.batch` onto whichever connection is
        /// subscribed, and answer with the revision it carries.
        fn emit_batch(&self) -> u64 {
            let revision = self.next_emit.load(Ordering::Acquire);
            self.emit.add_permits(1);
            revision
        }

        fn cutting(self, times: usize) -> Fake {
            self.cuts.store(times, Ordering::Release);
            self
        }

        fn serve(&self, socket: &Path) {
            let listener = tokio::net::UnixListener::bind(socket).expect("bind a fake session");
            let fake = self.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    fake.dials.fetch_add(1, Ordering::AcqRel);
                    tokio::spawn(fake.clone().connection(stream));
                }
            });
        }

        async fn connection(self, stream: tokio::net::UnixStream) {
            let (reader, mut writer) = stream.into_split();
            let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(reader));
            let mut subscribed = false;
            // C2's identity rule: a hello counts only as the connection's
            // first request, and the size ops need one.
            let mut first = true;
            let mut named = false;
            loop {
                let line = tokio::select! {
                    () = self.cut.requested(),
                        if subscribed && self.cuts.load(Ordering::Acquire) > 0 =>
                    {
                        self.cuts.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                    // Edge-triggered: one permit is one frame, so a test
                    // can say "another batch, now" without the level
                    // signals above firing forever.
                    permit = self.emit.acquire(), if subscribed => {
                        permit.expect("the emit semaphore is never closed").forget();
                        let revision = self.next_emit.fetch_add(1, Ordering::AcqRel);
                        let mut frame = serde_json::to_vec(&serde_json::json!({
                            "revision": revision,
                            "events": [],
                        }))
                        .expect("encode a batch");
                        frame.push(b'\n');
                        if tokio::io::AsyncWriteExt::write_all(&mut writer, &frame)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                    line = lines.next_line() => match line {
                        Ok(Some(line)) => line,
                        _ => {
                            if subscribed {
                                self.streams_ended.fetch_add(1, Ordering::AcqRel);
                            }
                            return;
                        }
                    },
                };
                let request: serde_json::Value = serde_json::from_str(&line).expect("a request");
                let id = request["id"].clone();
                let op = request["op"].as_str().unwrap_or_default().to_string();
                self.seen
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(op.clone());
                if self.hang_up_on == Some(op.as_str())
                    && self
                        .hang_ups
                        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                            left.checked_sub(1)
                        })
                        .is_ok()
                {
                    return;
                }
                if self.stall == Some(op.as_str()) && armed(&self.stall_skips) {
                    self.stalled.request();
                    self.release.requested().await;
                }
                let refused = self
                    .refuse_op
                    .filter(|(refused, _)| *refused == op.as_str() && armed(&self.refuse_skips))
                    .map(|(_, code)| {
                        serde_json::json!({
                            "id": id,
                            "ok": false,
                            "error": { "code": code, "message": "refused by the script" },
                        })
                    });
                let was_first = std::mem::take(&mut first);
                let response = match op.as_str() {
                    _ if refused.is_some() => refused.expect("just checked"),
                    ops::CLIENT_HELLO => {
                        named = was_first;
                        serde_json::json!({"id": id, "ok": true, "result": {}})
                    }
                    ops::TAB_TAKE_SIZE | ops::TAB_RELEASE_SIZE if !named => serde_json::json!({
                        "id": id,
                        "ok": false,
                        "error": {
                            "code": roost_ipc::codes::INVALID_PARAM,
                            "message": "send client.hello first",
                        },
                    }),
                    ops::SESSION_IDENTIFY => {
                        self.identifies.fetch_add(1, Ordering::AcqRel);
                        let mut result = identify_result(self.session_id);
                        let persist_error = self
                            .persist_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .clone();
                        if let Some(error) = persist_error {
                            result["persist_error"] = serde_json::json!(error);
                        }
                        if let Some(later) = self
                            .fails_after_identify
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .take()
                        {
                            self.saving_fails(&later);
                        }
                        serde_json::json!({"id": id, "ok": true, "result": result})
                    }
                    ops::TAB_LIST => {
                        self.tab_lists.fetch_add(1, Ordering::AcqRel);
                        serde_json::json!({
                            "id": id,
                            "ok": true,
                            "result": seeded_list_named(self.session_id, Some(SESSION_REVISION)),
                        })
                    }
                    ops::EVENTS_SUBSCRIBE => {
                        let params: EventsSubscribeParams =
                            serde_json::from_value(request["params"].clone())
                                .expect("subscribe params");
                        let from_revision = params.from_revision;
                        self.subscribes
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push(params);
                        match self.subscribe_answer(from_revision, &id) {
                            Some(answer) => {
                                subscribed = answer["ok"] == serde_json::json!(true);
                                answer
                            }
                            None => return,
                        }
                    }
                    ops::SESSION_SET_THEME => {
                        self.themes.fetch_add(1, Ordering::AcqRel);
                        serde_json::json!({"id": id, "ok": true, "result": {}})
                    }
                    ops::SESSION_PUT_FILE => match self.put_file(&request, &id).await {
                        Some(response) => response,
                        None => return,
                    },
                    _ => serde_json::json!({"id": id, "ok": true, "result": {}}),
                };
                let mut body = serde_json::to_vec(&response).expect("encode a response");
                body.push(b'\n');
                if tokio::io::AsyncWriteExt::write_all(&mut writer, &body)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }

        /// The scripted `events.subscribe` answer, or `None` for a
        /// connection this session hangs up on instead of answering.
        fn subscribe_answer(
            &self,
            from_revision: Option<u64>,
            id: &serde_json::Value,
        ) -> Option<serde_json::Value> {
            let ack = |revision: u64| {
                serde_json::json!({
                    "id": id,
                    "ok": true,
                    "result": {"revision": revision, "session_id": self.session_id},
                })
            };
            let Some(from) = from_revision else {
                return Some(ack(SESSION_REVISION));
            };
            match self.subscribe {
                Subscribe::Serve => Some(ack(from)),
                Subscribe::Ack(revision) => Some(ack(revision)),
                Subscribe::Refuse(code) => Some(serde_json::json!({
                    "id": id,
                    "ok": false,
                    "error": { "code": code, "message": "cannot replay from there" },
                })),
                Subscribe::Close if self.resume_drops.load(Ordering::Acquire) > 0 => {
                    self.resume_drops.fetch_sub(1, Ordering::AcqRel);
                    None
                }
                Subscribe::Close => Some(ack(from)),
            }
        }

        /// The scripted answer, or `None` for one this session keeps.
        async fn put_file(
            &self,
            request: &serde_json::Value,
            id: &serde_json::Value,
        ) -> Option<serde_json::Value> {
            let params: SessionPutFileParams =
                serde_json::from_value(request["params"].clone()).expect("put_file params");
            let nth = self.puts.fetch_add(1, Ordering::AcqRel);
            self.uploading.request();
            let result = match &self.put_file {
                PutFile::Land => SessionPutFileResult {
                    path: format!("{FILES_ROOT}/{}", params.name),
                    bytes: params.data.len() as u64,
                },
                PutFile::HoldFirst(held) if nth < *held => {
                    // Read and never answer. The client's own budget is
                    // the only thing that ends this.
                    std::future::pending::<()>().await;
                    unreachable!("pending never resolves")
                }
                PutFile::HoldFirst(_) => SessionPutFileResult {
                    path: format!("{FILES_ROOT}/{}", params.name),
                    bytes: params.data.len() as u64,
                },
                PutFile::Reply(reply) => reply.clone(),
                PutFile::Refuse(code) => {
                    return Some(serde_json::json!({
                        "id": id,
                        "ok": false,
                        "error": { "code": code, "message": "refused" },
                    }))
                }
            };
            Some(serde_json::json!({"id": id, "ok": true, "result": result}))
        }
    }

    /// Wait for a fake session's cue, or fail the test rather than hang.
    /// One budget went by and not two, measured in paused virtual time.
    /// The window absorbs the timer's millisecond granularity and the
    /// real time between arming the budget and pausing the clock; it is
    /// nowhere near wide enough to admit a second one.
    fn spent_one_budget(spent: Duration, budget: Duration, what: &str) {
        assert!(
            spent + Duration::from_secs(5) >= budget && spent <= budget + Duration::from_secs(1),
            "{what}: {spent:?} of {budget:?}"
        );
    }

    async fn cued(signal: &Shutdown, what: &str) {
        tokio::time::timeout(Duration::from_secs(10), signal.requested())
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    }

    /// Every host state the task has published, drained as it goes,
    /// with the connect facts and applied revisions that rode behind
    /// them.
    /// The fourth is every incarnation that reached `Connected`, which
    /// is the only way a test learns the id the task minted.
    #[derive(Default)]
    struct States(Vec<HostConnState>, Vec<ConnectFacts>, Vec<u64>, Vec<HostId>);

    impl States {
        fn drain(&mut self, rx: &mut crate::engine_feed::EngineFeedReceiver) {
            for item in feed_items(rx) {
                match item {
                    EngineFeed::HostState(id, state) => {
                        if state.is_connected() {
                            self.3.push(id);
                        }
                        self.0.push(state)
                    }
                    EngineFeed::HostConnectFacts(_, facts) => self.1.push(facts),
                    EngineFeed::HostWorkspace(_, HostWorkspaceEvent::Applied { revision, .. }) => {
                        self.2.push(revision)
                    }
                    _ => {}
                }
            }
        }

        fn connections(&self) -> usize {
            self.0.iter().filter(|state| state.is_connected()).count()
        }

        /// The incarnation of the connection that is up.
        fn incarnation(&self) -> HostId {
            *self.3.last().expect("a connected task published an id")
        }

        fn last(&self) -> &HostConnState {
            self.0.last().expect("a task publishes at least one state")
        }

        /// Poll the feed until the task has connected `nth` times.
        async fn until_connected(
            &mut self,
            rx: &mut crate::engine_feed::EngineFeedReceiver,
            nth: usize,
        ) {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    self.drain(rx);
                    if self.connections() >= nth {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the fake session connects");
        }
    }

    /// One connected task against `fake`, and the handles a test drives
    /// it with.
    struct Connected {
        ops: super::super::HostOps,
        shutdown: Arc<Shutdown>,
        task: tokio::task::JoinHandle<()>,
        feed: crate::engine_feed::EngineFeedReceiver,
        states: States,
    }

    impl Connected {
        /// The task, running, with nothing waited on. What a case needs
        /// when the interesting outcome is that `Connected` never
        /// arrives.
        fn spawn(socket: PathBuf, transport: HostTransport) -> Connected {
            Connected::spawn_with(socket, transport, None)
        }

        /// The same, handed a checkpoint its prologue may resume from.
        fn resuming(socket: PathBuf, transport: HostTransport, resume: Resume) -> Connected {
            Connected::spawn_with(socket, transport, Some(resume))
        }

        fn spawn_with(
            socket: PathBuf,
            transport: HostTransport,
            resume: Option<Resume>,
        ) -> Connected {
            let (ops, ops_rx) = super::super::HostOps::channel();
            let mut config = config(socket, transport, ConnectMode::Dial);
            config.uploads = ops.uploads();
            config.serving = ops.serving();
            config.resume = resume;
            let (feed, rx) = crate::engine_feed::channel();
            let shutdown = Arc::new(Shutdown::default());
            let task = tokio::spawn(run(
                config,
                HostIdMinter::new(),
                ops_rx,
                feed,
                Arc::clone(&shutdown),
            ));
            Connected {
                ops,
                shutdown,
                task,
                feed: rx,
                states: States::default(),
            }
        }

        async fn start(socket: PathBuf, transport: HostTransport) -> Connected {
            let mut host = Connected::spawn(socket, transport);
            host.states.until_connected(&mut host.feed, 1).await;
            host
        }

        fn upload(
            &self,
            name: &str,
        ) -> oneshot::Receiver<Result<SessionPutFileResult, HostOpError>> {
            self.ops
                .uploads()
                .enqueue(name.into(), UploadSource::Bytes(b"png".to_vec()))
                .expect("a connected host admits an upload")
        }

        async fn stop(mut self) -> States {
            self.shutdown.request();
            tokio::time::timeout(Duration::from_secs(10), self.task)
                .await
                .expect("the task ends")
                .expect("and does not panic");
            self.states.drain(&mut self.feed);
            self.states
        }
    }

    /// Poll `states` until its last published state satisfies `want`.
    /// A task that has published nothing yet simply has not got there.
    async fn until_state(
        connected: &mut Connected,
        what: &str,
        want: impl Fn(&HostConnState) -> bool,
    ) {
        until_state_within(connected, Duration::from_secs(10), what, want).await
    }

    /// [`until_state`] on a stated budget, for a case whose wait is a
    /// production timeout rather than the suite's own patience — the
    /// default is [`leg`] exactly, so such a case would be racing it.
    async fn until_state_within(
        connected: &mut Connected,
        budget: Duration,
        what: &str,
        want: impl Fn(&HostConnState) -> bool,
    ) {
        tokio::time::timeout(budget, async {
            loop {
                connected.states.drain(&mut connected.feed);
                if connected.states.0.last().is_some_and(&want) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}; states were {:?}", connected.states.0));
    }

    // ---- resuming a stream (plan 056 §3.2) -----------------------------

    /// A checkpoint on a mirror of its own, as the set seeds one.
    fn checkpoint(session_id: &str, revision: u64) -> Resume {
        Resume {
            session_id: session_id.into(),
            mirror: Arc::new(seeded_mirror(revision)),
        }
    }

    /// The prologue's own verdict, off the facts it published.
    fn resumed(states: &States) -> Option<ResumeFacts> {
        states
            .1
            .last()
            .expect("a connected task publishes its facts")
            .resumed
    }

    fn reason(state: &HostConnState) -> &str {
        match state {
            HostConnState::Disconnected(disconnected) => &disconnected.reason,
            other => panic!("expected a dropped connection, got {other:?}"),
        }
    }

    /// **R11's headline.** A reconnect to the session the checkpoint
    /// names offers the fence it is at, and the session replays from
    /// there — so the whole-workspace `tab.list` every reconnect used to
    /// cost is simply not sent.
    #[tokio::test]
    async fn a_matching_checkpoint_resumes_and_takes_no_snapshot() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("resume.sock");
        let fake = Fake::new(PutFile::Land);
        fake.serve(&socket);

        let mut host =
            Connected::resuming(socket, HostTransport::UnixSocket, checkpoint(SESSION_ID, 7));
        host.states.until_connected(&mut host.feed, 1).await;

        assert_eq!(
            fake.snapshots(),
            0,
            "a resumed reconnect must not re-list the workspace"
        );
        let subscribes = fake.subscribes();
        assert_eq!(subscribes.len(), 1, "one subscribe, and it was the resume");
        assert_eq!(subscribes[0].from_revision, Some(7));
        assert_eq!(subscribes[0].session_id.as_deref(), Some(SESSION_ID));

        let states = host.stop().await;
        assert_eq!(
            resumed(&states),
            Some(ResumeFacts { from_revision: 7 }),
            "and `host.status` reports the ack's fence, not the request's"
        );
    }

    /// Plan 074 §D2's reattach, through the production prologue. A
    /// checkpoint handed to a connection that does not exist yet carries
    /// a tab's password prompt down; resuming the stream puts it back,
    /// because a resume takes no `tab.list` to reseed it from; and the
    /// connection ending takes it down again.
    #[tokio::test]
    async fn a_resume_reseeds_the_password_prompt_its_checkpoint_held() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("resume-prompt.sock");
        let fake = Fake::new(PutFile::Land);
        fake.serve(&socket);

        let mut rows = crate::host_conn::fixtures::a_mirror(&[1]);
        rows.projects[0].tabs[0].password_input = true;
        let checkpoint = Resume {
            session_id: SESSION_ID.into(),
            mirror: Arc::new(SharedMirror::new(rows)),
        }
        .freeze();
        let mirror = Arc::clone(&checkpoint.mirror);
        let at_prompt = || mirror.read().tab(1).expect("the tab").password_input;
        assert!(
            !at_prompt(),
            "a checkpoint for a later connection is a dropped one"
        );

        let mut host = Connected::resuming(socket, HostTransport::UnixSocket, checkpoint);
        host.states.until_connected(&mut host.feed, 1).await;
        assert_eq!(fake.snapshots(), 0, "a resume, not a fresh snapshot");
        assert!(at_prompt(), "the resumed connection lost the prompt");

        host.stop().await;
        assert!(!at_prompt(), "the ended connection left the prompt up");
    }

    /// A resume that fails after its stream resumed — here the second
    /// `session.identify` is refused — leaves the checkpoint it adopted
    /// suspended: nothing serves that mirror, and nothing would suspend
    /// it again.
    #[tokio::test]
    async fn a_resume_that_fails_late_leaves_the_prompt_suspended() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("resume-fails.sock");
        let fake = Fake::new(PutFile::Land).refusing_after(ops::SESSION_IDENTIFY, "internal", 1);
        fake.serve(&socket);

        let mut rows = crate::host_conn::fixtures::a_mirror(&[1]);
        rows.projects[0].tabs[0].password_input = true;
        let checkpoint = Resume {
            session_id: SESSION_ID.into(),
            mirror: Arc::new(SharedMirror::new(rows)),
        }
        .freeze();
        let mirror = Arc::clone(&checkpoint.mirror);

        let mut host = Connected::resuming(socket, HostTransport::UnixSocket, checkpoint);
        until_state(&mut host, "the attempt to fail", |state| {
            matches!(state, HostConnState::Disconnected(_))
        })
        .await;
        assert_eq!(
            fake.subscribes()
                .iter()
                .map(|params| params.from_revision)
                .collect::<Vec<_>>(),
            vec![Some(1)],
            "the stream resumed before the identify failed"
        );
        assert!(
            !mirror.read().tab(1).expect("the tab").password_input,
            "a failed resume left the disconnected mirror raised"
        );
    }

    /// The three names a session has for "I cannot replay from there".
    /// None of them fails the connection: each falls back to the
    /// subscribe-then-snapshot prologue on a fresh dial, and the host
    /// comes up as it always did.
    #[tokio::test]
    async fn every_refusal_falls_back_to_a_fresh_snapshot() {
        for code in ["replay-expired", "revision-ahead", "session-mismatch"] {
            let dir = tempfile::tempdir().expect("temp dir");
            let socket = dir.path().join("refused.sock");
            let fake = Fake::new(PutFile::Land).refusing_the_resume(code);
            fake.serve(&socket);

            let mut host =
                Connected::resuming(socket, HostTransport::UnixSocket, checkpoint(SESSION_ID, 7));
            host.states.until_connected(&mut host.feed, 1).await;

            assert_eq!(fake.snapshots(), 1, "{code}: exactly one fallback snapshot");
            let subscribes = fake.subscribes();
            assert_eq!(
                subscribes
                    .iter()
                    .map(|params| params.from_revision)
                    .collect::<Vec<_>>(),
                vec![Some(7), None],
                "{code}: the refused offer, then a fresh subscribe"
            );

            let states = host.stop().await;
            assert_eq!(resumed(&states), None, "{code}: nothing was replayed");
            assert_eq!(states.connections(), 1, "{code}: and it is a live host");
        }
    }

    /// The ack echoes the fence by contract. One that does not, with no
    /// snapshot behind it, would leave the mirror silently stale — every
    /// commit between the two discarded as already applied — so the
    /// attempt fails instead of trusting it.
    #[tokio::test]
    async fn an_ack_that_does_not_echo_the_fence_fails_the_attempt() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("bad-ack.sock");
        let fake = Fake::new(PutFile::Land).acking_the_resume(9);
        fake.serve(&socket);

        let mut host =
            Connected::resuming(socket, HostTransport::UnixSocket, checkpoint(SESSION_ID, 7));
        until_state(&mut host, "the attempt to fail", |state| {
            matches!(state, HostConnState::Disconnected(_))
        })
        .await;

        assert_eq!(
            reason(host.states.last()),
            "resume ack 9 does not match from_revision 7"
        );
        assert_eq!(fake.snapshots(), 0, "and it never fell back");
    }

    /// A resume dial that dies on the wire is the wire, not a refusal:
    /// no snapshot is attempted, and the checkpoint is **kept** — the
    /// next rung of the ladder presents the very same fence.
    #[tokio::test]
    async fn a_wire_failure_on_the_resume_keeps_the_checkpoint() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("resume-wire.sock");
        let fake = Fake::new(PutFile::Land).dropping_resumes(1);
        fake.serve(&socket);

        // Localhost, because its ladder is the one that retries inside
        // this task.
        let mut host = Connected::resuming(
            socket,
            HostTransport::LocalSession,
            checkpoint(SESSION_ID, 7),
        );
        until_state(&mut host, "the resume dial to die", |state| {
            matches!(state, HostConnState::Disconnected(_))
        })
        .await;
        assert_eq!(
            fake.snapshots(),
            0,
            "a wire failure is not a refusal: nothing may fall back to a snapshot"
        );

        host.states.until_connected(&mut host.feed, 1).await;
        assert_eq!(
            fake.subscribes()
                .iter()
                .map(|params| params.from_revision)
                .collect::<Vec<_>>(),
            vec![Some(7), Some(7)],
            "the checkpoint survives the failure and is offered again"
        );
        assert_eq!(fake.snapshots(), 0, "and the retry resumed too");

        let states = host.stop().await;
        assert_eq!(resumed(&states), Some(ResumeFacts { from_revision: 7 }));
    }

    /// A session that restarted is a different session, and this client
    /// already knows it — `session.identify` ran first. So the fence is
    /// never offered: a `session-mismatch` round trip is spent for
    /// nothing, and over ssh that round trip is an exec.
    #[tokio::test]
    async fn a_restarted_session_is_caught_locally_and_never_offered_a_fence() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("restarted.sock");
        let fake = Fake::new(PutFile::Land);
        fake.serve(&socket);

        let mut host = Connected::resuming(
            socket,
            HostTransport::UnixSocket,
            checkpoint("a-session-that-has-since-restarted", 7),
        );
        host.states.until_connected(&mut host.feed, 1).await;

        let subscribes = fake.subscribes();
        assert_eq!(subscribes.len(), 1, "no offer was made and none refused");
        assert_eq!(subscribes[0].from_revision, None);
        assert_eq!(fake.snapshots(), 1);
        assert_eq!(resumed(&host.stop().await), None);
    }

    /// **#481.** The prologue has a gap of its own: the identify gate
    /// answers before there is a subscription, and
    /// `workspace.durability_changed` is live-only, so a failure that
    /// starts in between is announced to nobody. The connect re-reads
    /// after subscribing for exactly that reason.
    ///
    /// Without the re-read the client connects believing the session is
    /// saving fine and stays wrong until the *next* change of value —
    /// which, for a disk that simply stays full, never comes.
    #[tokio::test]
    async fn a_connect_learns_a_failure_that_started_inside_the_prologue() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("prologue.sock");
        let fake = Fake::new(PutFile::Land)
            .saving_fails_after_the_gate("No space left on device (os error 28)");
        fake.serve(&socket);

        let host = Connected::start(socket, HostTransport::UnixSocket).await;

        assert_eq!(
            host.states
                .1
                .last()
                .expect("the prologue filed facts")
                .persist_error
                .as_deref(),
            Some("No space left on device (os error 28)"),
            "the gate's answer predates the failure; only a read after the \
             subscription can carry it"
        );
        assert_eq!(
            fake.identifies(),
            2,
            "the gate, and the re-read the subscription fences"
        );
        host.stop().await;
    }

    /// **#481.** A resync re-reads `session.identify` and republishes
    /// the facts, which is the whole of the recovery
    /// [`ConnectFacts::persist_error`] describes.
    #[tokio::test]
    async fn a_resync_re_reads_the_hosts_durability_state() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("durability.sock");
        let fake = Fake::new(PutFile::Land);
        fake.serve(&socket);

        let mut host = Connected::start(socket, HostTransport::UnixSocket).await;
        // The gate, and the re-read after the subscription.
        assert_eq!(fake.identifies(), 2);
        assert_eq!(
            host.states
                .1
                .last()
                .expect("the prologue filed facts")
                .persist_error,
            None
        );

        // The session stops saving while this client is not being told:
        // a batch that skips revisions is the loss the resync answers.
        fake.saving_fails("Read-only file system (os error 30)");
        fake.next_emit
            .store(SESSION_REVISION + 5, Ordering::Release);
        fake.emit_batch();

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                host.states.drain(&mut host.feed);
                if host.states.1.len() >= 2 {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the resync republishes this host's facts");

        assert_eq!(
            host.states
                .1
                .last()
                .expect("the resync filed facts")
                .persist_error
                .as_deref(),
            Some("Read-only file system (os error 30)"),
            "the state a live-only event could not carry is read off session.identify"
        );
        assert_eq!(
            fake.identifies(),
            3,
            "the resync identifies again, on top of the prologue's two"
        );
        host.stop().await;
    }

    // ---- one subscribe, one incarnation (#458) --------------------------

    /// A session that answers the control leg and is then replaced, with
    /// its accepted connection still serving. The recipe for "the socket
    /// moved between the dials": A identified, B answers the subscribe.
    async fn identified_then_replaced(
        socket: &Path,
        a: &Fake,
        b: &Fake,
    ) -> (IpcClient, ConnectFacts) {
        a.serve(socket);
        let config = config(
            socket.to_path_buf(),
            HostTransport::UnixSocket,
            ConnectMode::Dial,
        );
        let identified = open_control(&config, ConnectMode::Dial)
            .await
            .expect("the control leg identifies A");
        std::fs::remove_file(socket).expect("unlink the socket A is bound to");
        b.serve(socket);
        identified
    }

    /// **#458.** A subscribe has two legs, and nothing but this check
    /// says they reached one session: the ack names B, `session.identify`
    /// named A, and the alternative is a mirror of A's rows fenced
    /// against B's revisions.
    #[tokio::test]
    async fn a_subscribe_that_reaches_another_incarnation_fails_before_it_snapshots() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("two-legs.sock");
        let fake_a = Fake::new(PutFile::Land);
        let fake_b = Fake::naming("s2");
        let (mut control, facts) = identified_then_replaced(&socket, &fake_a, &fake_b).await;
        assert_eq!(facts.session_id, SESSION_ID);

        let plan = SubscribePlan {
            resume: None,
            session_id: &facts.session_id,
        };
        let error = match subscribe(&socket, &mut control, plan).await {
            Err(error) => error,
            Ok((_events, _pump, Subscribed::Fresh(mirror))) => panic!(
                "expected a refusal; B answered the subscribe and the mirror holds {:?} \
                 off {} snapshot(s) of A",
                mirror
                    .projects
                    .iter()
                    .map(|project| project.name.as_str())
                    .collect::<Vec<_>>(),
                fake_a.snapshots()
            ),
            Ok((_events, _pump, Subscribed::Resumed { ack })) => {
                panic!("expected a refusal; nothing was offered, yet a resume acked {ack}")
            }
        };

        assert_eq!(
            transport(&error),
            "session s2 answered the subscribe; this attempt identified session s1"
        );
        assert_eq!(fake_a.identifies(), 1, "the control leg identified A");
        assert_eq!(fake_b.identifies(), 0, "and nothing identified B");
        assert_eq!(fake_b.subscribes().len(), 1, "the event leg reached B");
        assert_eq!(
            fake_a.snapshots(),
            0,
            "and A was never listed onto B's fence"
        );
    }

    /// The resume leg is a dial too, so it can land on the same mismatch.
    /// B echoes the fence the checkpoint names — only the incarnation
    /// tells the two apart — and the refusal lands *before* the pump: B's
    /// stream is dropped unread, where a pump would have started folding
    /// B's events onto A's mirror.
    #[tokio::test]
    async fn a_resume_ack_naming_another_incarnation_is_refused_before_the_pump_starts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("two-legs-resume.sock");
        let fake_a = Fake::new(PutFile::Land);
        let fake_b = Fake::naming("s2");
        let (mut control, facts) = identified_then_replaced(&socket, &fake_a, &fake_b).await;
        assert_eq!(facts.session_id, SESSION_ID);

        let resume = checkpoint(SESSION_ID, 7);
        let plan = SubscribePlan::resuming(&resume);
        let error = match subscribe(&socket, &mut control, plan).await {
            Err(error) => error,
            Ok(_) => panic!("expected a refusal; B answered the resume this attempt offered A"),
        };

        assert_eq!(
            transport(&error),
            "session s2 answered the subscribe; this attempt identified session s1"
        );
        assert_eq!(
            fake_b.subscribes()[0].from_revision,
            Some(7),
            "the fence was offered to B, which echoed it"
        );
        assert_eq!(
            fake_a.snapshots(),
            0,
            "and a mismatched ack fails the attempt rather than falling back"
        );

        tokio::time::timeout(Duration::from_secs(10), async {
            while fake_b.held_streams() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("B's stream is dropped, not pumped: a pump would hold it open");
    }

    /// A localhost drop retries inside the same task, so it never goes
    /// back to the set for a checkpoint — it keeps its own, taken from
    /// the connection that just ended. Same fence, one fewer trip.
    #[tokio::test]
    async fn an_in_task_retry_resumes_from_the_connection_that_just_ended() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("in-task-retry.sock");
        let fake = Fake::new(PutFile::Land).cutting(1);
        fake.serve(&socket);

        // No seeded checkpoint: this host has never connected before.
        let mut host = Connected::start(socket, HostTransport::LocalSession).await;
        assert_eq!(fake.snapshots(), 1, "the first connection is a fresh one");

        fake.cut.request();
        until_state(&mut host, "the stream to drop", |state| {
            matches!(state, HostConnState::Disconnected(_))
        })
        .await;
        host.states.until_connected(&mut host.feed, 2).await;

        assert_eq!(
            fake.subscribes()
                .iter()
                .map(|params| params.from_revision)
                .collect::<Vec<_>>(),
            vec![None, Some(SESSION_REVISION)],
            "the retry offers what the ended connection had applied"
        );
        assert_eq!(fake.snapshots(), 1, "and takes no second snapshot");
        assert_eq!(
            resumed(&host.stop().await),
            Some(ResumeFacts {
                from_revision: SESSION_REVISION
            })
        );
    }

    /// **The W3 criterion.** An upload is admitted and completes while
    /// the control leg is stalled on an op the session never answers —
    /// and the control leg is exactly where it was, so releasing it
    /// answers, and the next op round-trips.
    ///
    /// This is the whole reason uploads are not intents: the connection
    /// loop awaits each control call inline, so an upload queued behind
    /// one could not even be *received*, let alone run.
    #[tokio::test]
    async fn an_upload_runs_while_the_control_leg_is_stalled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("stalled.sock");
        let fake = Fake::new(PutFile::Land).stalling(ops::TAB_OPEN);
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;

        // Wedge the control leg first, so the upload has to be admitted
        // and run past a loop that is mid-`await`.
        let stalled = tokio::spawn(host.ops.call(ops::TAB_OPEN, serde_json::json!({})));
        cued(&fake.stalled, "the session read the control op").await;

        let landed = tokio::time::timeout(
            Duration::from_secs(10),
            host.ops
                .put_file("shot.png".into(), UploadSource::Bytes(b"png".to_vec())),
        )
        .await
        .expect("an upload must not wait on the control leg")
        .expect("and the fake session lands it");
        assert_eq!(landed.path, format!("{FILES_ROOT}/shot.png"));
        assert_eq!(landed.bytes, 3);

        // Nothing about the control leg moved: it is still waiting for
        // its answer, and it takes one.
        fake.release.request();
        assert!(tokio::time::timeout(Duration::from_secs(10), stalled)
            .await
            .expect("the released op answers")
            .expect("and its task does not panic")
            .is_ok());
        assert!(tokio::time::timeout(
            Duration::from_secs(10),
            host.ops.call(ops::SESSION_SET_THEME, serde_json::json!({}))
        )
        .await
        .expect("and the queue keeps draining afterwards")
        .is_ok());

        let states = host.stop().await;
        assert_eq!(states.connections(), 1, "one incarnation throughout");
    }

    /// Plan 084 D1: the control connection says `client.hello` before
    /// anything else, and a session that refuses it — one from before the
    /// op, or an old-path proxy — still connects: the identify decides.
    #[tokio::test]
    async fn the_control_connection_says_hello_first_and_a_refusal_changes_nothing() {
        for refusal in [
            None,
            Some(roost_ipc::codes::UNKNOWN_OP),
            Some(roost_ipc::codes::NOT_SUPPORTED),
        ] {
            let dir = tempfile::tempdir().expect("temp dir");
            let socket = dir.path().join("hello.sock");
            let fake = match refusal {
                Some(code) => Fake::new(PutFile::Land).refusing(ops::CLIENT_HELLO, code),
                None => Fake::new(PutFile::Land),
            };
            fake.serve(&socket);
            let host = Connected::start(socket, HostTransport::UnixSocket).await;
            let seen = fake.seen();
            assert_eq!(
                seen.get(..2),
                Some(
                    &[
                        ops::CLIENT_HELLO.to_string(),
                        ops::SESSION_IDENTIFY.to_string()
                    ][..]
                ),
                "{refusal:?}: {seen:?}"
            );
            assert_eq!(
                fake.dials.load(Ordering::Acquire),
                2,
                "{refusal:?}: an answered hello keeps its connection — one \
                 control dial and the event stream's"
            );
            let states = host.stop().await;
            assert_eq!(states.connections(), 1, "{refusal:?}");
        }
    }

    /// Plan 084 D1 (review): a hello that never got an answer leaves the
    /// connection out of step, so the next request goes on a fresh one —
    /// and that one says hello first too, or every op that needs this
    /// client's identity is refused on it for as long as it lasts.
    #[tokio::test]
    async fn a_hello_the_session_hung_up_on_is_said_again_on_the_replacement() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("hello.sock");
        let fake = Fake::new(PutFile::Land).hanging_up_on(ops::CLIENT_HELLO, 1);
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;
        let taken = tokio::time::timeout(
            Duration::from_secs(10),
            host.ops
                .call(ops::TAB_TAKE_SIZE, serde_json::json!({"tab_id": 1})),
        )
        .await
        .expect("answered");
        assert!(taken.is_ok(), "{taken:?}");
        let seen = fake.seen();
        assert_eq!(
            seen.get(..3),
            Some(
                &[
                    ops::CLIENT_HELLO.to_string(),
                    ops::CLIENT_HELLO.to_string(),
                    ops::SESSION_IDENTIFY.to_string()
                ][..]
            ),
            "{seen:?}"
        );
        assert_eq!(
            fake.dials.load(Ordering::Acquire),
            3,
            "the hung-up control dial, its replacement and the event stream's"
        );
        let states = host.stop().await;
        assert_eq!(states.connections(), 1);
    }

    /// Two hellos lost the same way: the third connection goes on
    /// without one, never reading a reply on a connection whose hello
    /// got none, and the connect still lands.
    #[tokio::test]
    async fn a_second_lost_hello_connects_without_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("hello.sock");
        let fake = Fake::new(PutFile::Land).hanging_up_on(ops::CLIENT_HELLO, 2);
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;
        let seen = fake.seen();
        assert_eq!(
            seen.get(..3),
            Some(
                &[
                    ops::CLIENT_HELLO.to_string(),
                    ops::CLIENT_HELLO.to_string(),
                    ops::SESSION_IDENTIFY.to_string()
                ][..]
            ),
            "{seen:?}"
        );
        assert_eq!(
            fake.dials.load(Ordering::Acquire),
            4,
            "two hung-up control dials, the third and the event stream's"
        );
        let states = host.stop().await;
        assert_eq!(states.connections(), 1);
    }

    /// **The permit's two halves, against the worker that grants it**
    /// (plan 065 §3.10). The barrier is answered where it stands — after
    /// everything enqueued before it, and without ever reaching the
    /// session — and the loop moves straight on, so an attach still
    /// holding its permit blocks no later control op.
    ///
    /// Driven through the production drain loop on purpose. This is what
    /// [`queue::HostOps::attach_permit`] promises and what the client
    /// leans on for "the theme lands before the dial"; a stand-in worker
    /// that re-implemented the barrier arm would assert nothing about
    /// the real one.
    #[tokio::test]
    async fn the_worker_grants_a_permit_in_line_and_never_on_the_wire() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("permit.sock");
        // One skip: the prologue seeds the palette, and a connection
        // that stalled on *that* would never be made.
        let fake = Fake::new(PutFile::Land).stalling_after(ops::SESSION_SET_THEME, 1);
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;
        let incarnation = host.states.incarnation();

        // Both enqueued before the worker can have woken: enqueuing is
        // synchronous, so the permit is genuinely *behind* the theme in
        // line rather than merely later in wall-clock time — which is
        // what makes the wait below a statement about the queue.
        let theme = tokio::spawn(host.ops.call(ops::SESSION_SET_THEME, serde_json::json!({})));
        let mut permit = tokio::spawn(host.ops.attach_permit(incarnation));
        // Read by the session and unanswered: the worker is parked
        // inside the theme, which is where the permit has to wait.
        cued(&fake.stalled, "the session read the theme").await;
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut permit)
                .await
                .is_err(),
            "a permit is not granted while an op enqueued before it is still in flight"
        );

        fake.release.request();
        assert!(theme.await.expect("the theme task").is_ok());
        let permit = tokio::time::timeout(Duration::from_secs(10), permit)
            .await
            .expect("the permit is granted once the op ahead of it is answered")
            .expect("and its task does not panic")
            .expect("and the connection it names is still the one serving");
        assert!(
            !fake.seen().iter().any(|op| op == queue::BARRIER_OP),
            "the barrier is answered where it stands, never put on the wire: {:?}",
            fake.seen()
        );

        // The permit is held and nothing has been dialed with it. The
        // worker must be somewhere else entirely.
        assert!(tokio::time::timeout(
            Duration::from_secs(10),
            host.ops.call(ops::TAB_CLOSE, serde_json::json!({})),
        )
        .await
        .expect("the worker never awaits the attach a permit released")
        .is_ok());

        drop(permit);
        assert_eq!(
            host.stop().await.connections(),
            1,
            "one incarnation throughout"
        );
    }

    /// **A permit does not outlive the connection that granted it.**
    ///
    /// The grant is a fact about where the queue stood, not a promise
    /// about the future: once the connection it named has ended, the
    /// dial it would have released is refused. Nothing else refuses it —
    /// the session process may still be listening, in which case the
    /// handshake's `session_id` matches and a focused attach would
    /// resize the tab for a connection this client has already lost.
    #[tokio::test]
    async fn a_permit_cannot_dial_for_a_connection_that_has_ended() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("stale-permit.sock");
        let fake = Fake::new(PutFile::Land).cutting(1);
        fake.serve(&socket);
        let mut host = Connected::start(socket, HostTransport::UnixSocket).await;
        let incarnation = host.states.incarnation();

        let permit =
            tokio::time::timeout(Duration::from_secs(10), host.ops.attach_permit(incarnation))
                .await
                .expect("the permit is granted")
                .expect("while the connection is up");

        // Only the event stream goes; the session itself is still
        // listening on the same socket under the same id.
        fake.cut.request();
        until_state(&mut host, "the connection to drop", |state| {
            matches!(state, HostConnState::Disconnected(_))
        })
        .await;

        assert_eq!(
            permit.guarding(std::future::ready("dialed")).await,
            Err(HostOpError::Disconnected),
            "the attach the permit released is refused rather than dialed"
        );
        host.stop().await;
    }

    /// Cancelling an attempt mid-snapshot retires its pump.
    ///
    /// The precondition below is what stops this test from passing by
    /// never entering the window: the fake pushes onto `subscribes`
    /// before writing the subscribe ack, and `tab.list` is only sent
    /// after that ack lands, so a read stall on `tab.list` implies
    /// exactly one subscribe with its pump already holding the
    /// stream — `streams_ended` only moves at EOF.
    #[tokio::test]
    async fn cancelling_an_attempt_mid_snapshot_retires_its_pump() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("cancel-mid-snapshot.sock");
        let fake = Fake::new(PutFile::Land).stalling(ops::TAB_LIST);
        fake.serve(&socket);

        // An assertion failure (or the negative control) must not leave
        // the fake's control task wedged on `release.requested()`.
        struct ReleaseOnDrop(Arc<Shutdown>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.request();
            }
        }
        let _release = ReleaseOnDrop(Arc::clone(&fake.release));

        // Not `Connected::start`: that waits for a `Connected` state
        // this attempt never reaches while `tab.list` is stalled.
        let host = Connected::spawn(socket, HostTransport::UnixSocket);
        cued(&fake.stalled, "the session read tab.list").await;

        assert_eq!(
            fake.subscribes().len(),
            1,
            "the pump's subscribe reached the session before the stall"
        );
        assert_eq!(fake.held_streams(), 1, "and the pump is holding its stream");

        host.stop().await;

        tokio::time::timeout(Duration::from_secs(10), async {
            while fake.held_streams() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelling the attempt retires its pump, releasing the stream");
    }

    /// An upload the session never answers spends its own budget and
    /// nothing else's: the host is still `Connected` afterwards.
    ///
    /// The clock is paused once the frame has reached the session, so
    /// the ~30 s budget is spent in virtual time — and the elapsed
    /// virtual time is asserted, which is what tells this budget from
    /// the 10 s control leg's.
    #[tokio::test]
    async fn a_never_answered_upload_times_out_without_touching_the_host() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("held.sock");
        let fake = Fake::new(PutFile::HoldFirst(usize::MAX));
        fake.serve(&socket);
        let mut host = Connected::start(socket, HostTransport::UnixSocket).await;

        let waiting = host.upload("shot.png");
        cued(&fake.uploading, "the session read the upload").await;

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let answered = waiting.await.expect("answered, not dropped");
        let spent = started.elapsed();

        let budget = super::super::upload::budget(3);
        assert!(
            matches!(&answered, Err(HostOpError::Transport(reason))
                if reason.contains(ops::SESSION_PUT_FILE) && reason.contains("timed out")),
            "{answered:?}"
        );
        spent_one_budget(
            spent,
            budget,
            "the upload's own budget, not the control leg's",
        );

        host.states.drain(&mut host.feed);
        assert!(
            host.states.last().is_connected(),
            "a timed-out upload is not a dropped host: {:?}",
            host.states.last()
        );
    }

    /// An upload in flight when the connection drops is **answered** —
    /// `Ok(Err(Disconnected))` on the raw receiver, not a sender dropped
    /// with the subtask — and the lane is closed behind it.
    #[tokio::test]
    async fn an_upload_in_flight_when_the_connection_drops_is_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("cut.sock");
        // Unix-socket + dial: a dropped connection ends the task instead
        // of retrying, so the lane's own cancellation is the only thing
        // that can answer this upload.
        let fake = Fake::new(PutFile::HoldFirst(usize::MAX)).cutting(1);
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;

        let waiting = host.upload("shot.png");
        cued(&fake.uploading, "the session read the upload").await;
        fake.cut.request();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("an upload must not outlive its incarnation unanswered"),
            Ok(Err(HostOpError::Disconnected)),
            "answered, rather than dropped with its reply channel"
        );
        assert_eq!(
            host.ops
                .uploads()
                .enqueue("late.png".into(), UploadSource::Bytes(vec![1]))
                .err(),
            Some(HostOpError::Disconnected),
            "and the lane closed with the incarnation"
        );
        host.stop().await;
    }

    /// The same, through a **reconnect**: the old incarnation's upload is
    /// answered as its lane closes, and the new incarnation opens one of
    /// its own that works.
    ///
    /// An explicit reconnect is the same shape one rung up — the app
    /// drops the `HostConn`, which signals the task below.
    #[tokio::test]
    async fn a_reconnect_answers_the_old_upload_and_opens_a_new_lane() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("reconnect.sock");
        // Localhost, so the drop is retried by this same task and the
        // second incarnation is what serves the upload below.
        let fake = Fake::new(PutFile::HoldFirst(1)).cutting(1);
        fake.serve(&socket);
        let mut host = Connected::start(socket, HostTransport::LocalSession).await;

        let waiting = host.upload("first.png");
        cued(&fake.uploading, "the session read the upload").await;
        fake.cut.request();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("the old incarnation answers before it goes"),
            Ok(Err(HostOpError::Disconnected))
        );

        host.states.until_connected(&mut host.feed, 2).await;
        let landed = tokio::time::timeout(
            Duration::from_secs(10),
            host.ops
                .put_file("second.png".into(), UploadSource::Bytes(b"png".to_vec())),
        )
        .await
        .expect("the new incarnation has a lane of its own")
        .expect("and it works");
        assert_eq!(landed.path, format!("{FILES_ROOT}/second.png"));

        let states = host.stop().await;
        assert_eq!(states.connections(), 2, "two incarnations, two lanes");
    }

    /// `HostConn::drop` signals the task's shutdown — quitting, removing
    /// the host, or an explicit reconnect replacing the connection. An
    /// upload in flight when that happens is answered too.
    #[tokio::test]
    async fn an_upload_in_flight_when_the_host_is_dropped_is_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("dropped.sock");
        let fake = Fake::new(PutFile::HoldFirst(usize::MAX));
        fake.serve(&socket);
        let host = Connected::start(socket, HostTransport::UnixSocket).await;

        let waiting = host.upload("shot.png");
        cued(&fake.uploading, "the session read the upload").await;
        // Exactly what `HostConn::drop` does.
        host.shutdown.request();

        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), waiting)
                .await
                .expect("a detached upload must not outlive the app"),
            Ok(Err(HostOpError::Disconnected))
        );
        host.stop().await;
    }

    /// The lane's guard is what carries the one exit that runs no code
    /// in the connection task — [`run`]'s grace timer dropping the whole
    /// loop's future. Both halves are answered: the uploads in flight
    /// and the ones still queued behind them.
    #[tokio::test]
    async fn dropping_the_lane_answers_what_is_running_and_what_is_queued() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("lane.sock");
        let fake = Fake::new(PutFile::HoldFirst(usize::MAX));
        fake.serve(&socket);

        let uploads = Uploads::default();
        let lane = uploads.open(socket);
        // Two more than run at once, so half of these are still on the
        // channel when the lane closes.
        let waiting: Vec<_> = (0..4)
            .map(|nth| {
                uploads
                    .enqueue(format!("{nth}.png"), UploadSource::Bytes(b"png".to_vec()))
                    .expect("the lane is open")
            })
            .collect();
        cued(&fake.uploading, "the session read an upload").await;

        drop(lane);

        for reply in waiting {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), reply)
                    .await
                    .expect("every upload is answered, running or queued"),
                Ok(Err(HostOpError::Disconnected))
            );
        }
    }

    /// The reply re-check is really on the path, not just unit-tested:
    /// a session that answers with somebody else's file name is refused
    /// rather than pasted.
    #[tokio::test]
    async fn a_hostile_reply_is_refused_on_the_wire() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("hostile.sock");
        let fake = Fake::new(PutFile::Reply(SessionPutFileResult {
            path: format!("{FILES_ROOT}/other.png"),
            bytes: 3,
        }));
        fake.serve(&socket);
        let mut host = Connected::start(socket, HostTransport::UnixSocket).await;

        let refused = tokio::time::timeout(Duration::from_secs(10), host.upload("shot.png"))
            .await
            .expect("the reply comes back")
            .expect("answered");
        let Err(HostOpError::Local(message)) = refused else {
            panic!("a reply the client cannot use is its own refusal, got {refused:?}");
        };
        assert!(message.contains("a different file name"), "{message}");

        host.states.drain(&mut host.feed);
        assert!(host.states.last().is_connected());
        host.stop().await;
    }

    /// A file that grew past the cap since it was inspected is refused
    /// **before anything is dialed** — the read is capped at one byte
    /// past the limit, and the session never hears about it.
    #[tokio::test]
    async fn a_file_over_the_cap_is_refused_before_any_dial() {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("never-dialed.sock");
        let fake = Fake::new(PutFile::Land);
        fake.serve(&socket);

        let grown = dir.path().join("grown.png");
        std::fs::write(
            &grown,
            vec![0u8; roost_ipc::messages::MAX_PUT_FILE_BYTES as usize + 1],
        )
        .expect("write an over-cap file");

        let uploads = Uploads::default();
        let _lane = uploads.open(socket);
        let refused = uploads
            .enqueue("grown.png".into(), UploadSource::Path(grown))
            .expect("the lane admits it; the read is what refuses");
        let refused = tokio::time::timeout(Duration::from_secs(10), refused)
            .await
            .expect("the refusal comes back")
            .expect("answered");
        assert!(
            matches!(
                &refused,
                Err(HostOpError::Rejected {
                    code: ServerCode::TooLarge,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert_eq!(
            fake.dials.load(Ordering::Acquire),
            0,
            "an over-cap file never reaches the wire"
        );
    }
}
