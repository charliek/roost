//! `roostctl wait`: block until a tab, or the first of several, reaches a
//! condition, on the tabs' event stream.

use std::future::Future;
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use roost_ipc::agent::{AgentLifecycle, AgentTabState};
use roost_ipc::client::{EventFrame, EventStream};
use roost_ipc::messages::{
    ops, AgentReportChangedEvent, EventBatch, EventEnvelope, IdentifyResult, Tab, TabClosedEvent,
    TabDumpParams, TabDumpResult, TabListResult, TabOpenedEvent, TabState, TabStateChangedEvent,
    WireTabRef,
};
use roost_ipc::program_status::{self, ProgramStatusRecordView, ProgramStatusSummary};
use roost_ipc::{codes, ClientError, IpcClient};

use crate::error::CliError;
use crate::events::{self, Legs, Opened, Refusal, Source};
use crate::UiSocket;

#[derive(clap::Args, Debug)]
pub(crate) struct Args {
    /// The tab: a bare id. Repeatable, and takes a comma list
    /// (`--tab 11,12 --tab 13`): the wait ends at the first listed tab
    /// that satisfies the conditions, the first in this order on a tie.
    /// Defaults to `$ROOST_TAB_ID`, then the UI's active tab. A host tab
    /// (`h<host>.<id>`) is refused.
    #[arg(long)]
    pub tab: Vec<String>,
    /// Wait until the tab's agent state equals this. Repeatable: any one
    /// of them.
    #[arg(long, value_parser = ["none", "running", "needs_input", "idle"])]
    pub state: Vec<String>,
    /// Wait until the tab's terminal viewport (via `tab.dump`)
    /// contains this substring — e.g. a command's expected output.
    /// Note: the shell echoes the command you `tab send`, so pick a
    /// needle that appears in the OUTPUT, not in the command text
    /// itself (else it matches immediately). One tab only.
    #[arg(long)]
    pub text: Option<String>,
    /// Wait until the tab no longer exists (closed). With `--state`: a
    /// listed state, or closed.
    #[arg(long, default_value_t = false)]
    pub gone: bool,
    /// Give up after this many seconds, every call to the socket
    /// included. `0` checks once.
    #[arg(long, default_value_t = 5.0)]
    pub timeout: f64,
    /// Wait for as long as it takes. A call the socket does not answer
    /// within 30 s still ends the wait.
    #[arg(long, conflicts_with = "timeout")]
    pub no_timeout: bool,
    /// How often, in milliseconds, `--text` re-reads the viewport, and a
    /// local-backend switch in flight is checked again.
    #[arg(long, default_value_t = 100)]
    pub interval_ms: u64,
}

/// The conditions, all of which must hold.
#[derive(Debug, Default)]
pub(crate) struct Want {
    /// Any one of these. Empty: the state was not asked about.
    pub states: Vec<TabState>,
    pub text: Option<String>,
    pub gone: bool,
}

impl Want {
    /// `--gone` holds for a tab that does not exist; with `--state` too,
    /// either holds.
    fn holds(&self, seen: &Seen) -> bool {
        if !seen.exists {
            return self.gone;
        }
        if self.states.is_empty() && self.text.is_none() {
            return false;
        }
        (self.states.is_empty() || seen.state.is_some_and(|seen| self.states.contains(&seen)))
            && (self.text.is_none() || seen.text)
    }
}

/// The tab in a `tab.list` snapshot, or `None` when the snapshot does not
/// list it.
pub(crate) fn tab_in(list: &TabListResult, tab_id: i64) -> Option<&Tab> {
    list.projects
        .iter()
        .flat_map(|p| &p.tabs)
        .find(|t| t.id == tab_id)
}

/// The tab's state in a `tab.list` snapshot, or `None` when the snapshot
/// does not list it.
pub(crate) fn state_in(list: &TabListResult, tab_id: i64) -> Option<TabState> {
    tab_in(list, tab_id).map(|t| t.state)
}

/// A `wait` command line, checked: the tabs `--tab` names, in order with
/// duplicates dropped (empty for `$ROOST_TAB_ID` or the active tab), and
/// the conditions.
#[derive(Debug)]
pub(crate) struct Checked {
    pub tabs: Vec<i64>,
    pub want: Want,
}

/// Every rule a `wait` command line is held to before anything is
/// dialled, in one place, so the skill's recipe test refuses what `run`
/// would.
pub(crate) fn check(args: &Args) -> Result<Checked, CliError> {
    if args.state.is_empty() && args.text.is_none() && !args.gone {
        return Err(CliError::Usage(
            "wait needs at least one of --state, --text, or --gone".into(),
        ));
    }
    if args.gone && args.text.is_some() {
        return Err(CliError::Usage(
            "--gone cannot be combined with --text".into(),
        ));
    }
    let mut states = Vec::new();
    for state in &args.state {
        let state = crate::parse_state(state)?;
        if !states.contains(&state) {
            states.push(state);
        }
    }
    let mut tabs = Vec::new();
    for raw in &args.tab {
        for element in raw.split(',') {
            if element.is_empty() {
                return Err(CliError::Usage(format!(
                    "--tab {raw:?} has an empty element; pass tab ids separated by single commas"
                )));
            }
            let tab = events::local_tab("wait", crate::parse_tab_flag(element)?)?;
            if !tabs.contains(&tab) {
                tabs.push(tab);
            }
        }
    }
    if args.text.is_some() && tabs.len() > 1 {
        return Err(CliError::Usage(
            "--text watches one tab: it re-reads the viewport with tab.dump, so pass a single \
             --tab"
                .into(),
        ));
    }
    Ok(Checked {
        tabs,
        want: Want {
            states,
            text: args.text.clone(),
            gone: args.gone,
        },
    })
}

/// What the wait knows about its tab.
#[derive(Debug, Default)]
struct Seen {
    exists: bool,
    state: Option<TabState>,
    /// `--text`'s needle was in the last dump.
    text: bool,
}

impl Seen {
    fn listed(list: &TabListResult, tab_id: i64) -> Self {
        let state = state_in(list, tab_id);
        Seen {
            exists: state.is_some(),
            state,
            text: false,
        }
    }
}

/// What the tab's agent last reported, as far as this wait has seen.
/// Every field is `None` when the server sent nothing for it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    /// The effective lifecycle: program status's when the tab has
    /// records, else the hook layer's.
    pub lifecycle: Option<AgentLifecycle>,
    /// `ownership.detail`.
    pub detail: Option<String>,
    /// The program-status record that decides the tab.
    pub status: Option<ProgramStatusRecordView>,
    /// Unix seconds of the latest of `ownership.last_event_at` and the
    /// record's `updated_at`.
    pub reported_at: Option<i64>,
}

impl Report {
    pub(crate) fn of_tab(tab: &Tab) -> Self {
        Self::composed(&tab.agent_state(), tab.program_status.as_ref(), tab.state)
    }

    /// The report a tab's axes and program status compose to, `state`
    /// being the tab's state the server sent alongside them.
    ///
    /// A server that sends no lifecycle axes decodes as `inactive` with no
    /// program status, whatever its tab is doing. A composed lifecycle that
    /// does not project to `state` is that, not a reading, so it is `None`.
    fn composed(
        hooks: &AgentTabState,
        summary: Option<&ProgramStatusSummary>,
        state: TabState,
    ) -> Self {
        let status = summary.and_then(|summary| summary.record.clone());
        let last_event = hooks.ownership.as_ref().map(|owner| owner.last_event_at);
        let updated = status.as_ref().map(|record| record.updated_at);
        let lifecycle = program_status::effective_lifecycle(hooks, summary);
        Report {
            lifecycle: (program_status::tab_state(lifecycle) == state).then_some(lifecycle),
            detail: hooks
                .ownership
                .as_ref()
                .map(|owner| owner.detail.clone())
                .filter(|detail| !detail.is_empty()),
            reported_at: last_event.max(updated).filter(|at| *at > 0),
            status,
        }
    }

    /// What the agent is stuck on, in its own words, on one line: the
    /// record's `kind: msg`, else `ownership.detail`.
    pub(crate) fn what(&self) -> Option<String> {
        let from_record = self.status.as_ref().and_then(|record| {
            let kind = record.kind.and_then(|kind| enum_name(&kind));
            let msg = Some(record.msg.clone()).filter(|msg| !msg.is_empty());
            match (kind, msg) {
                (Some(kind), Some(msg)) => Some(format!("{kind}: {msg}")),
                (kind, msg) => kind.or(msg),
            }
        });
        from_record
            .or_else(|| self.detail.clone())
            .map(|what| one_line(&what))
    }
}

/// Agent-supplied text for a line of output: each run of control
/// characters (a newline, a tab, an escape) becomes one space.
fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c.is_control() {
            if !in_run {
                line.push(' ');
            }
            in_run = true;
        } else {
            line.push(c);
            in_run = false;
        }
    }
    line
}

/// A wire enum's own name for a value, as its serde form spells it.
fn enum_name(value: &impl serde::Serialize) -> Option<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => Some(name),
        _ => None,
    }
}

/// One watched tab: what the condition is decided on, and what the agent
/// last reported.
#[derive(Debug)]
pub(crate) struct Observed {
    pub id: i64,
    seen: Seen,
    pub report: Report,
}

impl Observed {
    fn listed(list: &TabListResult, tab_id: i64) -> Self {
        Observed {
            id: tab_id,
            seen: Seen::listed(list, tab_id),
            report: tab_in(list, tab_id).map(Report::of_tab).unwrap_or_default(),
        }
    }

    /// Apply one commit. `true` when any of its events was about the tab.
    fn apply(&mut self, batch: &EventBatch) -> bool {
        let mut touched = false;
        for envelope in &batch.events {
            if events::names_tab(envelope, self.id) {
                touched = true;
                self.apply_one(envelope);
            }
        }
        touched
    }

    fn apply_one(&mut self, envelope: &EventEnvelope) {
        match envelope.event.as_str() {
            ops::EVENT_TAB_STATE_CHANGED => {
                if let Ok(changed) = TabStateChangedEvent::deserialize(&envelope.data) {
                    self.seen.state = Some(changed.state);
                }
            }
            ops::EVENT_TAB_CLOSED => {
                if TabClosedEvent::deserialize(&envelope.data).is_ok() {
                    self.seen.exists = false;
                    self.seen.state = None;
                    self.report = Report::default();
                }
            }
            ops::EVENT_TAB_OPENED => {
                if let Ok(opened) = TabOpenedEvent::deserialize(&envelope.data) {
                    self.seen.exists = true;
                    self.seen.state = Some(opened.tab.state);
                    self.report = Report::of_tab(&opened.tab);
                }
            }
            ops::EVENT_AGENT_REPORT_CHANGED => {
                if let Ok(changed) = AgentReportChangedEvent::deserialize(&envelope.data) {
                    let hooks = AgentTabState {
                        shell: changed.shell_state,
                        lifecycle: changed.agent_lifecycle,
                        ownership: changed.ownership,
                    };
                    self.report =
                        Report::composed(&hooks, changed.program_status.as_ref(), changed.state);
                }
            }
            _ => {}
        }
    }

    /// This tab's entry in `--json`'s `tabs`, its report's age measured
    /// against `now` (Unix seconds).
    fn json(&self, now: i64) -> serde_json::Value {
        let status = self.report.status.as_ref().map(|record| {
            serde_json::json!({
                "state": enum_name(&record.state),
                "kind": record.kind.and_then(|kind| enum_name(&kind)),
                "msg": Some(&record.msg).filter(|msg| !msg.is_empty()),
            })
        });
        serde_json::json!({
            "tab_id": self.id.to_string(),
            "exists": self.seen.exists,
            "state": self.seen.state.map(crate::format_state),
            "lifecycle": self.report.lifecycle.and_then(|lifecycle| enum_name(&lifecycle)),
            "detail": self.report.detail,
            "status": status,
            "last_report_age_s": self.report.reported_at.map(|at| now.saturating_sub(at).max(0)),
        })
    }

    /// How the timeout message names the tab's state.
    fn state_name(&self) -> &'static str {
        match (self.seen.exists, self.seen.state) {
            (false, _) => "closed",
            (true, Some(state)) => crate::format_state(state),
            (true, None) => "unknown",
        }
    }
}

/// How a message names the tabs a wait is for: `tab 7`, `tabs 11, 12`,
/// or with what each was last seen in, `tabs 11 (running), 12 (closed)`.
/// No tabs at all is the active tab, not yet read.
fn named(tabs: &[i64], observed: Option<&[Observed]>) -> String {
    match (tabs, observed) {
        ([], _) => "the active tab".into(),
        ([tab], _) => format!("tab {tab}"),
        (_, Some(observed)) => {
            let each: Vec<String> = observed
                .iter()
                .map(|tab| format!("{} ({})", tab.id, tab.state_name()))
                .collect();
            format!("tabs {}", each.join(", "))
        }
        (tabs, None) => {
            let each: Vec<String> = tabs.iter().map(i64::to_string).collect();
            format!("tabs {}", each.join(", "))
        }
    }
}

/// `roostctl wait`.
pub(crate) async fn run(
    ui: &mut UiSocket<'_>,
    args: &Args,
    tab_env: Option<&str>,
    json: bool,
) -> Result<i32, CliError> {
    let ended = waited(ui, args, tab_env).await?;
    if json {
        crate::print_json(&ended.json(unix_now()))?;
    } else if ended.prints_a_line() {
        outln!("{}", ended.line());
    }
    Ok(0)
}

/// A wait that held: what it asked, what it saw, which tab satisfied it,
/// and when.
struct Ended {
    want: Want,
    following: Following,
    /// Index into `following.observed`.
    winner: usize,
    after: Duration,
}

impl Ended {
    fn winner(&self) -> &Observed {
        &self.following.observed[self.winner]
    }

    /// Whether the plain output names the tab that ended the wait: when
    /// which tab, or which of a state and closing, is not given by the
    /// command line alone. Every other wait is silent, as it always was.
    fn prints_a_line(&self) -> bool {
        self.following.observed.len() > 1 || (self.want.gone && !self.want.states.is_empty())
    }

    /// `--json`'s document, each report's age measured against `now`
    /// (Unix seconds).
    fn json(&self, now: i64) -> serde_json::Value {
        let winner = self.winner();
        let mut done = satisfied(winner.id, &self.want, &winner.seen, self.after);
        done["reason"] = serde_json::json!(reason(&self.want, winner));
        done["tabs"] = self
            .following
            .observed
            .iter()
            .map(|tab| tab.json(now))
            .collect();
        done
    }

    /// The plain line a wait over several tabs prints: which tab, and
    /// what it was seen in — `tab 12: needs_input (permission: trust this
    /// folder)`, `tab 12: idle`, `tab 12: gone`.
    fn line(&self) -> String {
        let winner = self.winner();
        if reason(&self.want, winner) == "gone" {
            return format!("tab {}: gone", winner.id);
        }
        let state = winner.state_name();
        let what = winner
            .report
            .what()
            .filter(|_| winner.seen.state == Some(TabState::NeedsInput));
        match what {
            Some(what) => format!("tab {}: {state} ({what})", winner.id),
            None => format!("tab {}: {state}", winner.id),
        }
    }
}

/// Why the wait ended, for `--json`'s `reason`.
fn reason(want: &Want, winner: &Observed) -> &'static str {
    if want.gone && !winner.seen.exists {
        "gone"
    } else if want.text.is_some() {
        "text"
    } else {
        "state"
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// `wait` up to what it prints.
async fn waited(
    ui: &mut UiSocket<'_>,
    args: &Args,
    tab_env: Option<&str>,
) -> Result<Ended, CliError> {
    let started = Instant::now();
    let Checked { mut tabs, want } = check(args)?;
    if tabs.is_empty() {
        if let Some(tab) = crate::named_tab::<WireTabRef>(None, tab_env)? {
            tabs.push(events::local_tab("wait", tab)?);
        }
    }
    let bound = Bound::new(args.timeout, args.no_timeout)?;
    let timeout = args.timeout.max(0.0);
    let identify = identify(ui, bound, |op| cut_short(bound, timeout, &tabs, op)).await?;
    if tabs.is_empty() {
        tabs.push(crate::active_tab(&identify)?);
    }
    let waiting = Waiting {
        tabs,
        want: &want,
        bound,
        timeout,
        interval: Duration::from_millis(args.interval_ms.max(10)),
    };
    let following = waiting.run(ui, identify).await?;
    let Some(winner) = following
        .observed
        .iter()
        .position(|tab| want.holds(&tab.seen))
    else {
        return Err(CliError::Failed(
            "the wait ended with no tab satisfying it".into(),
        ));
    };
    Ok(Ended {
        want,
        following,
        winner,
        after: started.elapsed(),
    })
}

/// What bounds `wait`'s socket calls, decided once from `--timeout` and
/// `--no-timeout` before anything is dialled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bound {
    /// `--timeout N` for an `N` above `0`: every call, and the wait, ends
    /// by then.
    Deadline(Instant),
    /// `--timeout 0` or `--no-timeout`: no deadline, so each call gets
    /// [`call_ceiling`].
    Ceiling,
}

/// How long one call may go unanswered under [`Bound::Ceiling`]. A server
/// that accepted the call and answers nothing for this long is a dead
/// connection.
const CALL_CEILING: Duration = Duration::from_secs(30);

fn call_ceiling() -> Duration {
    if cfg!(test) {
        Duration::from_secs(1)
    } else {
        CALL_CEILING
    }
}

/// The step before an op's own call: resolving the socket and dialling it.
pub(crate) const DIAL: &str = "the dial";

impl Bound {
    /// `--timeout`, or `--no-timeout`. A negative timeout is `0`; one that
    /// is not a finite number of seconds, or is too long to set a deadline
    /// by, is refused rather than read as "forever".
    pub(crate) fn new(timeout: f64, no_timeout: bool) -> Result<Self, CliError> {
        if no_timeout {
            return Ok(Self::Ceiling);
        }
        if !timeout.is_finite() {
            return Err(CliError::Usage(format!(
                "--timeout must be a finite number of seconds, not {timeout}; use --no-timeout \
                 to wait for as long as it takes"
            )));
        }
        if timeout <= 0.0 {
            return Ok(Self::Ceiling);
        }
        Duration::try_from_secs_f64(timeout)
            .ok()
            .and_then(|span| Instant::now().checked_add(span))
            .map(Self::Deadline)
            .ok_or_else(|| {
                CliError::Usage(format!(
                    "--timeout {timeout} is too long to wait for; use --no-timeout to wait for \
                     as long as it takes"
                ))
            })
    }

    pub(crate) fn deadline(self) -> Option<Instant> {
        match self {
            Self::Deadline(deadline) => Some(deadline),
            Self::Ceiling => None,
        }
    }

    /// `step`'s outcome, or `None` when this bound cut it short.
    pub(crate) async fn within<F: Future>(self, step: F) -> Option<F::Output> {
        match self {
            Self::Deadline(deadline) => tokio::time::timeout_at(deadline, step).await.ok(),
            Self::Ceiling => tokio::time::timeout(call_ceiling(), step).await.ok(),
        }
    }
}

/// The failure for `op`, cut short by `bound` while waiting for `tabs`
/// (none: the active tab, not yet read). The deadline passing is a
/// timeout. A call that outlived the ceiling went to a server that
/// accepted it and stopped answering: a dead connection, not a timeout, so
/// exit 4 keeps its one meaning — the condition did not hold in time.
fn cut_short(bound: Bound, timeout: f64, tabs: &[i64], op: &str) -> CliError {
    match bound {
        Bound::Deadline(_) => timed_out(timeout, &named(tabs, None), Some(op)),
        Bound::Ceiling => unanswered(op),
    }
}

/// The deadline passed while waiting for `what` — while `cut` was waiting
/// on its answer, if a call was cut.
fn timed_out(timeout: f64, what: &str, cut: Option<&str>) -> CliError {
    let cut = cut
        .map(|op| format!(" ({op} did not answer)"))
        .unwrap_or_default();
    CliError::Timeout(format!(
        "timed out after {timeout}s waiting for {what}{cut}"
    ))
}

/// `op` did not answer within [`call_ceiling`].
pub(crate) fn unanswered(op: &str) -> CliError {
    CliError::Connection(format!(
        "{op} did not answer within {}s",
        call_ceiling().as_secs_f64()
    ))
}

/// `identify`, dialling first when the socket has not been; each step
/// under `bound`, and `cut` the failure for one it cut short.
pub(crate) async fn identify(
    ui: &mut UiSocket<'_>,
    bound: Bound,
    cut: impl Fn(&str) -> CliError,
) -> Result<IdentifyResult, CliError> {
    let dialled = bound.within(ui.client()).await;
    let client = dialled.unwrap_or_else(|| Err(cut(DIAL)))?;
    let identified = bound.within(crate::identify(client)).await;
    identified.unwrap_or_else(|| Err(cut(ops::IDENTIFY)))
}

/// `--json`'s success document. Each `satisfied` field is `null` unless
/// its flag was given: the state the tab was seen in, the needle found,
/// or `true` for a tab that is gone.
fn satisfied(tab_id: i64, want: &Want, seen: &Seen, after: Duration) -> serde_json::Value {
    serde_json::json!({
        "tab_id": tab_id.to_string(),
        "satisfied": {
            "state": seen.state.filter(|_| !want.states.is_empty()).map(crate::format_state),
            "text": want.text.as_deref().filter(|_| seen.text),
            "gone": (want.gone && !seen.exists).then_some(true),
        },
        "after_ms": crate::millis(after),
    })
}

pub(crate) struct Waiting<'a> {
    /// The tabs, in `--tab` order: the first that satisfies `want` ends
    /// the wait. Never empty.
    pub tabs: Vec<i64>,
    pub want: &'a Want,
    pub bound: Bound,
    /// `--timeout`, a negative one `0`: `0` checks once, and a timeout
    /// names it.
    pub timeout: f64,
    pub interval: Duration,
}

/// A subscribed stream a wait is following: the two legs, the snapshot
/// revision that fences it, and what it has shown about each tab so far.
///
/// A caller whose next condition is on the same stream holds this rather
/// than subscribing again — commits keep arriving on it in between, so
/// re-subscribing would be a second fence with a gap in front of it.
pub(crate) struct Following {
    stream: EventStream,
    conn: IpcClient,
    /// Commits at or below this revision are already in `observed`.
    fence: u64,
    /// One per watched tab, in the wait's order.
    observed: Vec<Observed>,
}

impl Following {
    /// The first watched tab's state, as this stream and its snapshot
    /// last showed it.
    pub(crate) fn state(&self) -> Option<TabState> {
        self.observed.first().and_then(|tab| tab.seen.state)
    }

    /// The first tab, in the wait's order, that satisfies `want`.
    fn winner(&self, want: &Want) -> Option<&Observed> {
        self.observed.iter().find(|tab| want.holds(&tab.seen))
    }
}

/// How following a stream ended: the condition held, or the stream was
/// lost.
enum Watched {
    Held(Box<Following>),
    Lost(Loss),
}

/// A lost stream: the process its subscription acked, and why.
struct Loss {
    incarnation: String,
    why: String,
}

/// Where resolving the source got to.
enum Reached {
    Stream(Source, Box<Legs>),
    /// Subscribed, and lost before the second connection was of any use.
    Lost(Source, Loss),
}

impl Waiting<'_> {
    /// Resolve the source and wait on it.
    async fn run(
        &self,
        ui: &mut UiSocket<'_>,
        identify: IdentifyResult,
    ) -> Result<Following, CliError> {
        match self.reach(ui, identify).await? {
            Reached::Stream(source, legs) => self.follow(ui, &source, *legs).await,
            Reached::Lost(_, lost) => self.again(ui, lost).await,
        }
    }

    /// The two legs of a subscribed stream, in the order that fences
    /// them, for a caller that writes on the request connection before it
    /// follows the stream.
    pub(crate) async fn subscribe(
        &self,
        ui: &mut UiSocket<'_>,
        identify: IdentifyResult,
    ) -> Result<(Source, Box<Legs>), CliError> {
        let reached = match self.reach(ui, identify).await? {
            // Nothing has been written yet, so a subscription dropped
            // while it was still opening starts the whole sequence over
            // rather than carrying one on: there is no observation on the
            // old stream to keep, and no reason to hold the caller to the
            // process that dropped it.
            Reached::Lost(..) => self.reach_again(ui).await?,
            reached => reached,
        };
        match reached {
            Reached::Stream(source, legs) => Ok((source, legs)),
            Reached::Lost(source, again) => Err(CliError::Connection(format!(
                "{}: the event stream was lost twice while it was being opened: {}",
                source.socket.display(),
                again.why
            ))),
        }
    }

    /// Wait on a stream the caller holds; after a lost one, resolve again,
    /// once.
    pub(crate) async fn follow(
        &self,
        ui: &mut UiSocket<'_>,
        source: &Source,
        legs: Legs,
    ) -> Result<Following, CliError> {
        let watched = self.watch(source, legs).await?;
        self.held(ui, watched).await
    }

    /// [`Self::follow`] for a stream already fenced and part-followed.
    pub(crate) async fn follow_on(
        &self,
        ui: &mut UiSocket<'_>,
        source: &Source,
        following: Following,
    ) -> Result<Following, CliError> {
        let watched = self.tail(source, following).await?;
        self.held(ui, watched).await
    }

    async fn held(&self, ui: &mut UiSocket<'_>, watched: Watched) -> Result<Following, CliError> {
        match watched {
            Watched::Held(following) => Ok(*following),
            Watched::Lost(lost) => self.again(ui, lost).await,
        }
    }

    /// Resolve the source again after a lost stream, and carry on only
    /// against the process the wait started on. Tab ids are that process's
    /// own: a local-backend switch replays the tabs onto the destination
    /// under new ids, and a restart mints new ones, so on any other process
    /// tab N is some other tab, or none — and a `--gone` read off its
    /// snapshot would be a lie.
    async fn again(&self, ui: &mut UiSocket<'_>, lost: Loss) -> Result<Following, CliError> {
        let reached = match self.reach_again(ui).await {
            Ok(reached) => reached,
            Err(error) => return Err(after_loss(&lost, error)),
        };
        let (source, again) = match reached {
            Reached::Stream(source, legs) => {
                if legs.stream.session_id() != lost.incarnation {
                    return Err(self.changed(&source, &lost.why));
                }
                match self.watch(&source, *legs).await? {
                    Watched::Held(following) => return Ok(*following),
                    Watched::Lost(again) => (source, again),
                }
            }
            Reached::Lost(source, again) => {
                if again.incarnation != lost.incarnation {
                    return Err(self.changed(&source, &lost.why));
                }
                (source, again)
            }
        };
        Err(CliError::Connection(format!(
            "{}: the event stream was lost twice: {}; then {}",
            source.socket.display(),
            lost.why,
            again.why
        )))
    }

    /// Once no local-backend switch is in flight, the source `identify`
    /// names, subscribed to. Until a switch settles, which socket serves
    /// the stream is not yet decided; a subscribe refused for a switch
    /// that began after that `identify` is held off the same way. A
    /// source that serves no stream is refused before anything is
    /// subscribed: a tab's state is read off the stream alone.
    async fn reach(
        &self,
        ui: &mut UiSocket<'_>,
        mut identify: IdentifyResult,
    ) -> Result<Reached, CliError> {
        let (source, opened) = loop {
            if identify.local_backend_switch.is_some() {
                identify = self.hold_off(ui).await?;
                continue;
            }
            let source = events::resolve(ui.socket_path(), &identify);
            if !source.serves_stream {
                return Err(no_stream(&source));
            }
            match events::open(&source, true, self.bound).await {
                Ok(opened) => break (source, opened),
                Err(refused) => match Refusal::of(&refused) {
                    Refusal::Switching => identify = self.hold_off(ui).await?,
                    Refusal::Recheck => {
                        identify = self.identify(ui).await?;
                        if identify.local_backend_switch.is_none() {
                            return Err(refused);
                        }
                    }
                    Refusal::Refused => return Err(refused),
                },
            }
        };
        Ok(match opened {
            Opened::Legs(legs) => Reached::Stream(source, legs),
            Opened::Dropped { acked, error } => Reached::Lost(
                source,
                Loss {
                    incarnation: acked,
                    why: error.message().to_string(),
                },
            ),
            Opened::Unanswered(op) => return Err(self.cut(op)),
        })
    }

    /// [`Self::reach`] from a fresh dial and a fresh `identify`.
    async fn reach_again(&self, ui: &mut UiSocket<'_>) -> Result<Reached, CliError> {
        ui.redial();
        let identify = self.identify(ui).await?;
        self.reach(ui, identify).await
    }

    /// The refusal for a stream that came back from a different process.
    fn changed(&self, source: &Source, why: &str) -> CliError {
        CliError::Connection(format!(
            "{}: the Roost serving {} changed after the event stream was lost ({why}): \
             a local-backend switch or a restart; tab ids do not carry across — re-resolve \
             the tab and wait again",
            source.socket.display(),
            named(&self.tabs, None)
        ))
    }

    /// One interval, then `identify` again.
    async fn hold_off(&self, ui: &mut UiSocket<'_>) -> Result<IdentifyResult, CliError> {
        self.check_deadline(None)?;
        self.pause().await;
        self.check_deadline(None)?;
        self.identify(ui).await
    }

    /// One interval, cut short by the deadline.
    async fn pause(&self) {
        let wake = Instant::now() + self.interval;
        tokio::time::sleep_until(
            self.bound
                .deadline()
                .map_or(wake, |deadline| deadline.min(wake)),
        )
        .await;
    }

    /// A timeout once the deadline has passed, naming each tab's state when
    /// a snapshot has shown them.
    fn check_deadline(&self, observed: Option<&[Observed]>) -> Result<(), CliError> {
        let passed = match self.bound {
            Bound::Deadline(deadline) => Instant::now() >= deadline,
            Bound::Ceiling => self.timeout == 0.0,
        };
        if passed {
            return Err(timed_out(self.timeout, &named(&self.tabs, observed), None));
        }
        Ok(())
    }

    pub(crate) fn cut(&self, op: &str) -> CliError {
        cut_short(self.bound, self.timeout, &self.tabs, op)
    }

    /// One socket call under the bound.
    pub(crate) async fn call<T, E: Into<CliError>>(
        &self,
        op: &str,
        step: impl Future<Output = Result<T, E>>,
    ) -> Result<T, CliError> {
        match self.bound.within(step).await {
            Some(done) => done.map_err(Into::into),
            None => Err(self.cut(op)),
        }
    }

    async fn identify(&self, ui: &mut UiSocket<'_>) -> Result<IdentifyResult, CliError> {
        identify(ui, self.bound, |op| self.cut(op)).await
    }

    /// The wait on the stream: the snapshot fences it, then every commit
    /// after that.
    async fn watch(&self, source: &Source, legs: Legs) -> Result<Watched, CliError> {
        let Legs { stream, conn, tabs } = legs;
        let tabs = tabs.unwrap_or_default();
        let Some(fence) = tabs.revision else {
            return Err(CliError::Failed(format!(
                "{}: serves events.subscribe but its tab.list carries no revision to fence \
                 the stream with",
                source.socket.display()
            )));
        };
        // Commits between the two would be on neither.
        if fence < stream.revision() {
            return Ok(Watched::Lost(Loss {
                incarnation: stream.session_id().to_string(),
                why: format!(
                    "the tab.list snapshot (revision {fence}) is older than the subscription \
                     (revision {})",
                    stream.revision()
                ),
            }));
        }
        let observed = self
            .tabs
            .iter()
            .map(|tab_id| Observed::listed(&tabs, *tab_id))
            .collect();
        self.tail(
            source,
            Following {
                stream,
                conn,
                fence,
                observed,
            },
        )
        .await
    }

    /// Every commit past the fence, until the condition holds for a tab or
    /// the stream goes away. A whole commit is applied to every tab before
    /// any is checked, so of several a commit satisfies, the first wins.
    async fn tail(&self, source: &Source, mut following: Following) -> Result<Watched, CliError> {
        let incarnation = following.stream.session_id().to_string();
        let lost = |why: String| {
            Ok(Watched::Lost(Loss {
                incarnation: incarnation.clone(),
                why,
            }))
        };
        let mut tick = tokio::time::interval_at(Instant::now() + self.interval, self.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut reread = true;
        loop {
            if reread {
                if let Some(dropped) = self
                    .dump(&mut following.conn, &mut following.observed)
                    .await?
                {
                    return lost(dropped);
                }
                tick.reset();
            }
            if following.winner(self.want).is_some() {
                return Ok(Watched::Held(Box::new(following)));
            }
            self.check_deadline(Some(&following.observed))?;
            // `EventStream::next` keeps a part-read frame in its own
            // buffer, so losing the race to the tick or the deadline
            // drops nothing.
            reread = tokio::select! {
                () = sleep_until(self.bound.deadline()) => false,
                frame = following.stream.next() => match frame {
                    Ok(Some(EventFrame::Batch(batch))) => {
                        let mut touched = false;
                        if batch.revision > following.fence {
                            for tab in &mut following.observed {
                                touched |= tab.apply(&batch);
                            }
                        }
                        touched
                    }
                    Ok(Some(EventFrame::Stopping(stopping))) => {
                        return Err(CliError::Connection(format!(
                            "{}: the session is stopping (reason: {})",
                            source.socket.display(),
                            stopping.reason
                        )));
                    }
                    Ok(Some(EventFrame::Ended(ended))) => {
                        return lost(format!("the stream ended ({})", ended.reason));
                    }
                    Ok(None) => return lost("the stream closed".into()),
                    Err(error) => return lost(error.to_string()),
                },
                _ = tick.tick(), if self.want.text.is_some() => true,
            };
        }
    }

    /// Re-read `--text`'s needle, when there is one, in the one tab
    /// `--text` allows. No event carries a tab's output, so this is the
    /// only way to see it. `Some` is the connection lost mid-call.
    async fn dump(
        &self,
        conn: &mut IpcClient,
        observed: &mut [Observed],
    ) -> Result<Option<String>, CliError> {
        let Some(needle) = &self.want.text else {
            return Ok(None);
        };
        let [Observed { id, seen, .. }] = observed else {
            return Err(CliError::Usage(
                "--text watches one tab: pass a single --tab".into(),
            ));
        };
        if !seen.exists {
            seen.text = false;
            return Ok(None);
        }
        let dumped = self.bound.within(dump_contains(conn, *id, needle)).await;
        let Some(dumped) = dumped else {
            return Err(self.cut(ops::TAB_DUMP));
        };
        match dumped {
            Ok(found) => {
                seen.text = found;
                Ok(None)
            }
            Err(error) => match CliError::from(error) {
                CliError::Connection(dropped) => Ok(Some(dropped)),
                refused => Err(refused),
            },
        }
    }
}

/// What `wait` and `tab prompt` answer a source with no stream: a Roost
/// older than the stream, or a session-backed UI that could not resolve
/// its session's socket. Neither polls — a poll misses a state that comes
/// and goes between two `tab.list` calls — so this is the answer, before
/// anything is subscribed or written.
fn no_stream(source: &Source) -> CliError {
    CliError::Unsupported(format!(
        "this Roost serves no event stream ({}): update Roost to the version this roostctl \
         came with; a UI under local-backend = session that names no session socket serves \
         none either — `roostctl session status` says why",
        source.socket.display()
    ))
}

/// Whether the tab's viewport contains `needle`. A tab that closed between
/// the snapshot and the dump does not, yet.
async fn dump_contains(
    client: &mut IpcClient,
    tab_id: i64,
    needle: &str,
) -> Result<bool, ClientError> {
    let dumped = client
        .call::<_, TabDumpResult>(
            ops::TAB_DUMP,
            TabDumpParams {
                tab_id: WireTabRef::Local(tab_id),
                ..Default::default()
            },
        )
        .await;
    match dumped {
        Ok(dump) => Ok(dump.rows_text.join("\n").contains(needle)),
        Err(ClientError::Server { code, .. }) if code == codes::NOT_FOUND => Ok(false),
        Err(error) => Err(error),
    }
}

/// A failure to resolve again after a lost stream: whatever the resolve's
/// own code, the wait ended because its stream went away. A timeout is
/// still a timeout.
fn after_loss(lost: &Loss, error: CliError) -> CliError {
    if matches!(error, CliError::Timeout(_)) {
        return error;
    }
    CliError::Connection(format!(
        "could not resolve the Roost again after the event stream was lost: {}: {} (the \
         stream: {})",
        error.code(),
        error.message(),
        lost.why
    ))
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::fake::{Fake, Instead, Phase};
    use serde_json::json;

    async fn wait(fake: &Fake, argv: &[&str], tab_env: Option<&str>) -> Result<i32, CliError> {
        wait_on(&fake.socket(), argv, tab_env).await
    }

    async fn wait_on(socket: &str, argv: &[&str], tab_env: Option<&str>) -> Result<i32, CliError> {
        let argv = ["roostctl", "--socket", socket, "wait"]
            .into_iter()
            .chain(argv.iter().copied());
        let args = <crate::Args as clap::Parser>::try_parse_from(argv).expect("the argv parses");
        let environment = crate::window::Environment::default();
        let run = crate::run(args, tab_env, None, &environment);
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the wait never returned")
    }

    fn timed_out(exit: &Result<i32, CliError>) -> bool {
        matches!(exit, Err(CliError::Timeout(_)))
    }

    // ------------------------------------------------------------------
    // The two legs, and the fence between them
    // ------------------------------------------------------------------

    /// A change committed between the two legs is in the snapshot when the
    /// stream came first. Taken the other way round it lands after the
    /// snapshot and before the stream's revision, where neither can see it.
    #[tokio::test]
    async fn a_change_between_the_legs_is_seen_because_the_stream_comes_first() {
        let fake = Fake::ui("legs");
        let mut first_leg = true;
        let mut injected = false;
        fake.hook(move |world, op, phase| {
            if phase != Phase::Before || !matches!(op, "events.subscribe" | "tab.list") {
                return;
            }
            if !first_leg && !injected {
                world.set_state(7, "idle");
                injected = true;
            }
            first_leg = false;
        });
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "1"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
    }

    /// Two commits the snapshot already holds, still queued on the stream:
    /// a stale `idle` behind the `running` that followed it.
    fn stale_idle_behind_running(fake: &Fake) {
        fake.on("tab.list", 1, Phase::Before, |world| {
            world.set_state(7, "idle");
            world.set_state(7, "running");
        });
    }

    #[tokio::test]
    async fn a_batch_the_snapshot_already_holds_is_discarded() {
        let fake = Fake::ui("stale");
        stale_idle_behind_running(&fake);
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "0.5"],
            None,
        )
        .await;
        assert!(timed_out(&exit), "{exit:?}");
    }

    #[tokio::test]
    async fn a_batch_past_the_snapshot_is_applied() {
        let fake = Fake::ui("fresh");
        stale_idle_behind_running(&fake);
        fake.on("tab.list", 1, Phase::After, |world| {
            world.set_state(7, "idle");
        });
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
    }

    /// The stream is acked by the process that is going away and the
    /// second connection reaches its replacement, which hangs up on a
    /// snapshot asked for under the old ack. Compared first, that is a
    /// retry against the replacement, not a lost stream.
    #[tokio::test]
    async fn a_second_leg_on_another_process_is_retried_before_its_snapshot() {
        let fake = Fake::ui("replaced");
        fake.with(|world| {
            world.ack_id = "ui-0".into();
            world.tabs.insert(7, "idle");
        });
        fake.hook(|world, op, phase| {
            if op == "tab.list" && phase == Phase::Before && world.ack_id == "ui-0" {
                world.instead = Some(Instead::HangUp);
            }
        });
        fake.on("events.subscribe", 2, Phase::Before, |world| {
            world.ack_id = "ui-1".into();
        });
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify events.subscribe identify tab.list"
        );
    }

    /// A snapshot older than its subscription leaves the commits between
    /// the two on neither, so it fences nothing — here, a `--gone` read off
    /// a list that predates the tab.
    #[tokio::test]
    async fn a_snapshot_older_than_the_subscription_is_a_lost_stream() {
        let fake = Fake::ui("behind");
        fake.with(|world| {
            world.revision = 42;
            world.snapshot_behind = 2;
            world.tabs.clear();
        });
        let exit = wait(&fake, &["--tab", "7", "--gone", "--timeout", "5"], None).await;
        let Err(CliError::Connection(message)) = exit else {
            panic!("{exit:?}")
        };
        assert!(
            message.contains(
                "the tab.list snapshot (revision 40) is older than the subscription (revision 42)"
            ),
            "{message}"
        );
        assert!(message.contains("lost twice"), "{message}");
        assert_eq!(fake.with(|world| world.count("events.subscribe")), 2);
    }

    // ------------------------------------------------------------------
    // Losing the stream
    // ------------------------------------------------------------------

    fn changed_roost(exit: &Result<i32, CliError>) -> bool {
        matches!(exit, Err(CliError::Connection(message))
            if message.contains("the Roost serving tab 7 changed")
                && message.contains("tab ids do not carry across"))
    }

    /// A UI that, once the wait holds its snapshot, ends its stream for a
    /// backend switch and names the session its tabs moved to, where tab 7
    /// is `session`'s own tab 7 — whatever that is.
    fn switch_to(ui: &Fake, session: &Fake) {
        let path = session.socket();
        ui.on("tab.list", 1, Phase::After, move |world| {
            world.identify["local_session_socket"] = json!(path);
            world.end_streams(Some(&json!({
                "event": "stream.ended", "data": { "reason": "backend-switch" },
            })));
        });
    }

    /// The session's tab 7 is in the state asked for, and is still not the
    /// tab the wait was asked about.
    #[tokio::test]
    async fn a_stream_ended_by_a_switch_ends_the_wait_rather_than_reading_another_roosts_tab() {
        let session = Fake::session("switched-to");
        session.with(|world| world.tabs.insert(7, "idle"));
        let ui = Fake::ui("switched-from");
        switch_to(&ui, &session);
        let exit = wait(
            &ui,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        assert!(changed_roost(&exit), "{exit:?}");
        assert_eq!(
            session.with(|world| world.ops().join(" ")),
            "events.subscribe session.identify tab.list",
            "the wait did resolve again, and stopped at the identity"
        );
    }

    /// `--gone` is the dangerous one: another process's snapshot without a
    /// tab 7 says nothing about this tab 7 — across a switch, or across a
    /// restart on the same socket.
    #[tokio::test]
    async fn gone_is_never_read_off_a_different_roost() {
        let session = Fake::session("gone-switched-to");
        session.with(|world| world.tabs.clear());
        let ui = Fake::ui("gone-switched-from");
        switch_to(&ui, &session);
        let exit = wait(&ui, &["--tab", "7", "--gone", "--timeout", "5"], None).await;
        assert!(changed_roost(&exit), "{exit:?}");

        let restarted = Fake::ui("gone-restarted");
        restarted.on("tab.list", 1, Phase::After, |world| {
            world.ack_id = "ui-2".into();
            world.identify["instance_id"] = json!("ui-2");
            world.tabs.clear();
            world.end_streams(None);
        });
        let exit = wait(
            &restarted,
            &["--tab", "7", "--gone", "--timeout", "5"],
            None,
        )
        .await;
        assert!(changed_roost(&exit), "{exit:?}");
        assert_eq!(restarted.with(|world| world.count("events.subscribe")), 2);
    }

    /// Resolved again after a loss, a Roost that serves no stream at all
    /// ends the wait on the loss: there is nothing left to read tab 7 off,
    /// and an empty `tab.list` there would be a `--gone` that never was.
    #[tokio::test]
    async fn a_roost_that_lost_its_stream_and_serves_none_ends_the_wait() {
        let downgraded = Fake::ui("gone-downgraded");
        downgraded.on("tab.list", 1, Phase::After, |world| {
            world.identify = crate::events::fake::identify(&[], None);
            world.tabs.clear();
            world.end_streams(None);
        });
        let exit = wait(
            &downgraded,
            &["--tab", "7", "--gone", "--timeout", "5"],
            None,
        )
        .await;
        let Err(error) = exit else { panic!("{exit:?}") };
        assert_eq!(error.code(), "connection", "{error:?}");
        assert!(
            error.message().contains(
                "after the event stream was lost: unsupported: this Roost serves no event stream"
            ),
            "{error:?}"
        );
        assert_eq!(downgraded.with(|world| world.count("tab.list")), 1);
    }

    /// A subscriber that falls behind is closed with a bare EOF; so is one
    /// that skips a revision. Either way the wait resolves again, finds the
    /// same process, and carries on.
    #[tokio::test]
    async fn a_lagged_or_gapped_stream_is_resolved_again_once() {
        let lagged = Fake::ui("lag");
        lagged.on("events.subscribe", 1, Phase::After, |world| {
            world.retitle(9);
            world.end_streams(None);
        });
        on_second_list_idle(&lagged);
        let exit = wait(
            &lagged,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(lagged.with(|world| world.count("events.subscribe")), 2);

        let gapped = Fake::ui("gap");
        gapped.on("events.subscribe", 1, Phase::After, |world| {
            let skipped = json!({ "revision": world.revision + 2, "events": [] });
            world.push(&skipped.to_string());
        });
        on_second_list_idle(&gapped);
        let exit = wait(
            &gapped,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(gapped.with(|world| world.count("events.subscribe")), 2);
    }

    fn on_second_list_idle(fake: &Fake) {
        fake.on("tab.list", 2, Phase::Before, |world| {
            world.tabs.insert(7, "idle");
        });
    }

    #[tokio::test]
    async fn a_second_loss_is_a_connection_failure() {
        let fake = Fake::ui("twice");
        fake.hook(|world, op, phase| {
            if op == "events.subscribe" && phase == Phase::After {
                world.end_streams(None);
            }
        });
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        let Err(CliError::Connection(message)) = exit else {
            panic!("{exit:?}")
        };
        assert!(message.contains("lost twice"), "{message}");
        assert_eq!(fake.with(|world| world.count("events.subscribe")), 2);
    }

    /// A subscription whose second connection drops before its snapshot
    /// is a lost stream like any other: resolved again once.
    #[tokio::test]
    async fn a_second_connection_dropped_while_opening_is_resolved_again_once() {
        let once = Fake::ui("open-drop");
        once.with(|world| world.tabs.insert(7, "idle"));
        once.on("tab.list", 1, Phase::Before, |world| {
            world.instead = Some(Instead::HangUp);
        });
        let argv = ["--tab", "7", "--state", "idle", "--timeout", "5"];
        assert_eq!(wait(&once, &argv, None).await, Ok(0));
        assert_eq!(
            once.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify tab.list identify events.subscribe identify tab.list"
        );

        let twice = Fake::ui("open-drop-twice");
        twice.hook(|world, op, phase| {
            if op == "tab.list" && phase == Phase::Before {
                world.instead = Some(Instead::HangUp);
            }
        });
        let exit = wait(&twice, &argv, None).await;
        let Err(CliError::Connection(message)) = exit else {
            panic!("{exit:?}")
        };
        assert!(message.contains("lost twice"), "{message}");
        assert_eq!(twice.with(|world| world.count("events.subscribe")), 2);
    }

    /// Resolving again is part of the wait's own recovery, so however it
    /// fails, the wait failed on a lost stream: `connection`, carrying the
    /// resolve's own code and message.
    #[tokio::test]
    async fn a_failed_resolve_after_a_loss_is_a_connection_failure_naming_why() {
        let argv = ["--tab", "7", "--state", "idle", "--timeout", "5"];
        let refused = Fake::ui("again-refused");
        refused.on("events.subscribe", 1, Phase::After, |world| {
            world.end_streams(None);
        });
        refused.on("events.subscribe", 2, Phase::Before, |world| {
            world.instead = Some(Instead::Refuse("not-implemented", "no stream after all"));
        });
        let error = wait(&refused, &argv, None).await.unwrap_err();
        assert_eq!(error.code(), "connection", "{error:?}");
        assert!(
            error
                .message()
                .contains("after the event stream was lost: not-implemented: no stream after all"),
            "{error:?}"
        );

        let vanished = Fake::ui("again-vanished");
        let socket = vanished.socket.clone();
        vanished.on("tab.list", 1, Phase::After, move |world| {
            std::fs::remove_file(&socket).expect("unlink the fake's socket");
            world.end_streams(None);
        });
        let error = wait(&vanished, &argv, None).await.unwrap_err();
        assert_eq!(error.code(), "connection", "{error:?}");
        assert!(
            error
                .message()
                .contains("after the event stream was lost: connection: "),
            "{error:?}"
        );

        let lost = Loss {
            incarnation: "ui-1".into(),
            why: "the stream closed".into(),
        };
        let no_target = CliError::from(roost_ipc::target::TargetError::NoLiveTarget {
            tried: vec!["/nothing.sock".into()],
        });
        let error = after_loss(&lost, no_target);
        assert_eq!(error.code(), "connection", "{error:?}");
        assert!(
            error
                .message()
                .contains("after the event stream was lost: no-target: "),
            "{error:?}"
        );
        let timeout = CliError::Timeout("5s".into());
        assert_eq!(after_loss(&lost, timeout.clone()), timeout);
    }

    #[tokio::test]
    async fn a_session_that_stops_ends_the_wait_with_its_reason() {
        let fake = Fake::session("stopping");
        fake.on("events.subscribe", 1, Phase::After, |world| {
            world.end_streams(Some(&json!({
                "event": "session.stopping", "data": { "reason": "stop" },
            })));
        });
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "5"],
            None,
        )
        .await;
        let Err(CliError::Connection(message)) = exit else {
            panic!("{exit:?}")
        };
        assert!(
            message.contains("the session is stopping (reason: stop)"),
            "{message}"
        );
        assert_eq!(fake.with(|world| world.count("events.subscribe")), 1);
    }

    #[tokio::test]
    async fn a_wait_during_a_backend_switch_subscribes_once_it_settles() {
        let fake = Fake::ui("settle");
        fake.with(|world| world.identify["local_backend_switch"] = json!("preparing"));
        fake.on("identify", 3, Phase::Before, |world| {
            world.identify["local_backend_switch"] = serde_json::Value::Null;
            world.tabs.insert(7, "idle");
        });
        let exit = wait(
            &fake,
            &[
                "--tab",
                "7",
                "--state",
                "idle",
                "--interval-ms",
                "10",
                "--timeout",
                "5",
            ],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify identify identify events.subscribe identify tab.list"
        );
    }

    #[tokio::test]
    async fn a_subscribe_refused_busy_is_held_off_until_the_switch_settles() {
        let fake = Fake::ui("busy");
        fake.with(|world| world.tabs.insert(7, "idle"));
        fake.on("identify", 1, Phase::After, |world| {
            world.identify["local_backend_switch"] = json!("preparing");
        });
        fake.on("identify", 3, Phase::Before, |world| {
            world.identify["local_backend_switch"] = serde_json::Value::Null;
        });
        let exit = wait(
            &fake,
            &[
                "--tab",
                "7",
                "--state",
                "idle",
                "--interval-ms",
                "10",
                "--timeout",
                "5",
            ],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify identify events.subscribe identify tab.list"
        );
    }

    #[tokio::test]
    async fn an_older_servers_host_unavailable_during_a_switch_is_held_off() {
        let fake = Fake::ui("unavailable-switching");
        fake.with(|world| world.tabs.insert(7, "idle"));
        fake.refuses_unavailable_on_the_first_subscribe(true);
        fake.on("identify", 3, Phase::Before, |world| {
            world.identify["local_backend_switch"] = serde_json::Value::Null;
        });
        let argv = ["--tab", "7", "--state", "idle", "--interval-ms", "10"];
        let exit = wait(&fake, &[&argv[..], &["--timeout", "5"]].concat(), None).await;
        assert_eq!(exit, Ok(0));
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify identify events.subscribe identify tab.list"
        );
    }

    /// Tab 7 is already idle, so a subscribe tried again would succeed.
    #[tokio::test]
    async fn host_unavailable_with_no_switch_is_the_answer() {
        let fake = Fake::ui("unavailable");
        fake.with(|world| world.tabs.insert(7, "idle"));
        fake.refuses_unavailable_on_the_first_subscribe(false);
        let argv = ["--tab", "7", "--state", "idle", "--interval-ms", "10"];
        let exit = wait(&fake, &[&argv[..], &["--timeout", "5"]].concat(), None).await;
        let Err(error) = exit else { panic!("{exit:?}") };
        assert_eq!(
            error,
            CliError::Server {
                code: codes::HOST_UNAVAILABLE.into(),
                message: roost_ipc::local_route::SLOT_UNAVAILABLE.into(),
            }
        );
        assert_eq!(error.exit_code(), 1);
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify",
            "identify is read again once, and nothing is held off"
        );
    }

    /// The hold-off sleeps no further than the deadline, and a deadline
    /// that passed in it is a timeout — even for a switch that has settled
    /// by then onto a tab already in the state asked for.
    #[tokio::test]
    async fn a_switch_that_outlasts_the_timeout_times_out_on_time() {
        let fake = Fake::ui("settle-late");
        fake.with(|world| {
            world.identify["local_backend_switch"] = json!("preparing");
            world.tabs.insert(7, "idle");
        });
        fake.on("identify", 2, Phase::Before, |world| {
            world.identify["local_backend_switch"] = serde_json::Value::Null;
        });
        let argv = [
            "--tab",
            "7",
            "--state",
            "idle",
            "--timeout",
            "1",
            "--interval-ms",
            "60000",
        ];
        let started = std::time::Instant::now();
        let exit = tokio::time::timeout(Duration::from_secs(5), wait(&fake, &argv, None))
            .await
            .expect("the hold-off slept past the deadline");
        assert!(timed_out(&exit), "{exit:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(fake.with(|world| world.count("events.subscribe")), 0);
    }

    // ------------------------------------------------------------------
    // Timeouts
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn timeout_0_checks_once_on_the_stream() {
        let held = Fake::ui("once-held");
        held.with(|world| world.tabs.insert(7, "idle"));
        let exit = wait(
            &held,
            &["--tab", "7", "--state", "idle", "--timeout", "0"],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));

        let unheld = Fake::ui("once-unheld");
        let started = std::time::Instant::now();
        let exit = wait(
            &unheld,
            &["--tab", "7", "--state", "idle", "--timeout", "0"],
            None,
        )
        .await;
        assert!(timed_out(&exit), "{exit:?}");
        assert_eq!(exit.unwrap_err().exit_code(), 4);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(unheld.with(|world| world.count("tab.list")), 1);
    }

    #[test]
    fn a_positive_timeout_is_a_deadline_and_the_rest_the_ceiling() {
        let before = Instant::now();
        let Ok(Bound::Deadline(deadline)) = Bound::new(2.5, false) else {
            panic!("2.5 s is a deadline")
        };
        let span = Duration::from_millis(2500);
        assert!(deadline >= before + span && deadline <= Instant::now() + span);
        assert_eq!(Bound::new(0.0, false), Ok(Bound::Ceiling));
        assert_eq!(Bound::new(-1.0, false), Ok(Bound::Ceiling));
        assert_eq!(Bound::new(5.0, true), Ok(Bound::Ceiling));
        for refused in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1e300, 1e19] {
            let error = Bound::new(refused, false).expect_err("never forever");
            assert_eq!(error.exit_code(), 2, "{refused}: {error:?}");
        }
    }

    #[tokio::test]
    async fn a_timeout_that_is_not_a_finite_number_of_seconds_is_usage() {
        let fake = Fake::ui("non-finite");
        for timeout in ["--timeout=inf", "--timeout=nan", "--timeout=-inf"] {
            let exit = wait(&fake, &["--tab", "7", "--gone", timeout], None).await;
            let Err(error) = exit else {
                panic!("{timeout}: {exit:?}")
            };
            assert_eq!((error.exit_code(), error.code()), (2, "usage"), "{error:?}");
            assert!(error.message().contains("finite"), "{error:?}");
        }
        assert!(fake.with(|world| world.log.is_empty()));
    }

    /// Exit 4 for `--timeout 1`, inside two seconds, naming the call the
    /// deadline cut.
    fn cut_at_the_deadline(
        exit: &Result<i32, CliError>,
        started: std::time::Instant,
        tab: &str,
        op: &str,
    ) {
        let elapsed = started.elapsed();
        let Err(error) = exit else { panic!("{exit:?}") };
        assert_eq!(
            (error.exit_code(), error.code()),
            (4, "timeout"),
            "{error:?}"
        );
        assert_eq!(
            error.message(),
            format!("timed out after 1s waiting for {tab} ({op} did not answer)")
        );
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    fn never_answers(fake: &Fake, op: &'static str) {
        fake.hook(move |world, seen, phase| {
            if seen == op && phase == Phase::Before {
                world.instead = Some(Instead::Never);
            }
        });
    }

    #[tokio::test]
    async fn a_dump_that_never_answers_times_out_on_time() {
        let fake = Fake::ui("dump-never");
        never_answers(&fake, "tab.dump");
        let started = std::time::Instant::now();
        let argv = ["--tab", "7", "--text", "OK", "--timeout", "1"];
        let exit = wait(&fake, &argv, None).await;
        cut_at_the_deadline(&exit, started, "tab 7", "tab.dump");
        assert_eq!(fake.with(|world| world.count("tab.dump")), 1);
    }

    /// The first `identify`, whether or not `--tab` named the tab, and the
    /// one that checks the stream's second connection.
    #[tokio::test]
    async fn an_identify_that_never_answers_times_out_on_time() {
        for (nth, tab_flag, tab) in [
            (1, &["--tab", "7"][..], "tab 7"),
            (1, &[][..], "the active tab"),
            (2, &["--tab", "7"][..], "tab 7"),
        ] {
            let fake = Fake::ui("identify-never");
            fake.on("identify", nth, Phase::Before, |world| {
                world.instead = Some(Instead::Never);
            });
            let started = std::time::Instant::now();
            let argv = [tab_flag, &["--state", "idle", "--timeout", "1"]].concat();
            let exit = wait(&fake, &argv, None).await;
            cut_at_the_deadline(&exit, started, tab, "identify");
            assert_eq!(fake.with(|world| world.count("identify")), nth, "{tab}");
        }
    }

    /// A Unix socket completes a dial from its listen backlog, so a socket
    /// that never accepts is cut at the `identify` the dial carries.
    #[tokio::test]
    async fn a_socket_that_never_accepts_times_out_on_time() {
        let socket = crate::tests::short_socket_dir("never-accept").join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        let started = std::time::Instant::now();
        let argv = ["--tab", "7", "--gone", "--timeout", "1"];
        let exit = wait_on(&socket.display().to_string(), &argv, None).await;
        cut_at_the_deadline(&exit, started, "tab 7", "identify");
    }

    /// A small budget can run out before the wait has read anything at all,
    /// and that is a timeout too.
    #[tokio::test]
    async fn a_budget_spent_in_a_slow_identify_times_out() {
        let fake = Fake::ui("identify-slow");
        fake.on("identify", 1, Phase::Before, |world| {
            world.instead = Some(Instead::Late(Duration::from_secs(2)));
        });
        let started = std::time::Instant::now();
        let argv = ["--tab", "7", "--state", "running", "--timeout", "0.05"];
        let Err(error) = wait(&fake, &argv, None).await else {
            panic!("the answer came too late")
        };
        assert_eq!(
            error,
            CliError::Timeout(
                "timed out after 0.05s waiting for tab 7 (identify did not answer)".into()
            )
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    /// With no deadline to pass, a call left unanswered past the ceiling is
    /// a dead connection, not a timeout — here the first call of all, and a
    /// dump on a stream the wait already holds, which ends the wait rather
    /// than resolving the stream again.
    #[tokio::test]
    async fn without_a_deadline_a_call_that_never_answers_is_a_dead_connection() {
        for (bound, op) in [
            (&["--timeout", "0"][..], "identify"),
            (&["--no-timeout"][..], "identify"),
            (&["--no-timeout"][..], "tab.dump"),
        ] {
            let fake = Fake::ui("dead");
            never_answers(&fake, op);
            let started = std::time::Instant::now();
            let argv = [&["--tab", "7", "--text", "OK"][..], bound].concat();
            let exit = wait(&fake, &argv, None).await;
            let elapsed = started.elapsed();
            let Err(error) = exit else {
                panic!("{bound:?} {op}: {exit:?}")
            };
            assert_eq!(
                (error.exit_code(), error.code()),
                (1, "connection"),
                "{error:?}"
            );
            assert_eq!(error.message(), format!("{op} did not answer within 1s"));
            assert!(elapsed >= call_ceiling(), "{bound:?} {op}: {elapsed:?}");
            assert_eq!(
                fake.with(|world| world.count("events.subscribe")),
                usize::from(op == "tab.dump")
            );
        }
    }

    #[test]
    fn no_timeout_and_timeout_cannot_both_be_given() {
        let parsed = <crate::Args as clap::Parser>::try_parse_from([
            "roostctl",
            "wait",
            "--gone",
            "--timeout",
            "3",
            "--no-timeout",
        ]);
        let error = parsed.expect_err("the two conflict");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(<crate::Args as clap::Parser>::try_parse_from([
            "roostctl",
            "wait",
            "--gone",
            "--no-timeout",
        ])
        .is_ok());
    }

    // ------------------------------------------------------------------
    // `--text`, `--gone`, and what `--json` reports
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn text_is_read_again_on_an_event_for_the_tab() {
        let fake = Fake::ui("text-event");
        fake.on("tab.dump", 1, Phase::After, |world| {
            world.dump = "BUILD OK".into();
            world.retitle(7);
        });
        let argv = ["--tab", "7", "--text", "BUILD OK", "--interval-ms", "60000"];
        let exit = wait(&fake, &[&argv[..], &["--timeout", "2"]].concat(), None).await;
        assert_eq!(exit, Ok(0));
        assert_eq!(fake.with(|world| world.count("tab.dump")), 2);

        let elsewhere = Fake::ui("text-elsewhere");
        elsewhere.on("tab.dump", 1, Phase::After, |world| {
            world.retitle(9);
            world.retitle(7);
            world.retitle(9);
        });
        let exit = wait(
            &elsewhere,
            &[&argv[..], &["--timeout", "0.5"]].concat(),
            None,
        )
        .await;
        assert!(timed_out(&exit), "{exit:?}");
        assert_eq!(
            elsewhere.with(|world| world.count("tab.dump")),
            2,
            "one dump for the snapshot and one for tab 7's event; none for tab 9's"
        );
    }

    #[tokio::test]
    async fn text_is_read_again_on_the_interval_with_no_event_at_all() {
        let fake = Fake::ui("text-tick");
        fake.on("tab.dump", 1, Phase::After, |world| {
            world.dump = "BUILD OK".into()
        });
        let exit = wait(
            &fake,
            &[
                "--tab",
                "7",
                "--text",
                "BUILD OK",
                "--interval-ms",
                "20",
                "--timeout",
                "5",
            ],
            None,
        )
        .await;
        assert_eq!(exit, Ok(0));
        assert_eq!(fake.with(|world| world.count("events.subscribe")), 1);
    }

    #[tokio::test]
    async fn gone_is_seen_on_the_stream() {
        let fake = Fake::ui("gone");
        fake.on("tab.list", 1, Phase::After, |world| {
            world.tabs.remove(&7);
            world.commit(&json!([{ "event": "tab.closed", "data": { "tab_id": "7" } }]));
        });
        let exit = wait(&fake, &["--tab", "7", "--gone", "--timeout", "5"], None).await;
        assert_eq!(exit, Ok(0));
    }

    #[test]
    fn json_names_what_held_and_nulls_what_was_not_asked() {
        let seen = Seen {
            exists: true,
            state: Some(TabState::Idle),
            text: true,
        };
        let want = Want {
            states: vec![TabState::Idle],
            text: Some("OK".into()),
            gone: false,
        };
        assert_eq!(
            satisfied(7, &want, &seen, Duration::from_millis(12)),
            json!({
                "tab_id": "7",
                "satisfied": { "state": "idle", "text": "OK", "gone": null },
                "after_ms": 12,
            })
        );
        let gone = Want {
            gone: true,
            ..Want::default()
        };
        assert_eq!(
            satisfied(7, &gone, &Seen::default(), Duration::ZERO)["satisfied"],
            json!({ "state": null, "text": null, "gone": true })
        );
    }

    // ------------------------------------------------------------------
    // Where the wait reads, and which tab
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn a_ui_that_streams_serves_both_legs() {
        let fake = Fake::ui("ui-source");
        fake.with(|world| world.tabs.insert(7, "idle"));
        assert_eq!(
            wait(&fake, &["--tab", "7", "--state", "idle"], None).await,
            Ok(0)
        );
        let log = fake.with(|world| world.log.clone());
        let ops: Vec<&str> = log.iter().map(|(_, op)| op.as_str()).collect();
        assert_eq!(
            ops,
            ["identify", "events.subscribe", "identify", "tab.list"]
        );
        assert_ne!(
            log[1].0, log[2].0,
            "the snapshot is not on the pushed connection"
        );
        assert_eq!(log[2].0, log[3].0);
    }

    /// Exit 1 `unsupported` off the one `identify`, whichever way the
    /// Roost has no stream, and whichever condition was asked — the tab is
    /// already in the state asked for, so a poll would have answered 0.
    #[tokio::test]
    async fn a_roost_without_the_stream_is_refused_without_a_read() {
        for fake in [
            Fake::without_stream("no-stream-in-process"),
            Fake::session_backed_without_a_session("no-stream-session"),
        ] {
            fake.with(|world| {
                world.tabs.insert(7, "idle");
                world.dump = "OK".into();
            });
            for condition in [&["--state", "idle"][..], &["--text", "OK"]] {
                let argv = [&["--tab", "7", "--timeout", "5"][..], condition].concat();
                let Err(error) = wait(&fake, &argv, None).await else {
                    panic!("{argv:?}: a Roost with no stream was read")
                };
                assert_eq!(
                    (error.exit_code(), error.code()),
                    (1, "unsupported"),
                    "{error:?}"
                );
                assert!(
                    error
                        .message()
                        .starts_with("this Roost serves no event stream"),
                    "{error:?}"
                );
            }
            assert_eq!(
                fake.with(|world| world.ops().join(" ")),
                "identify identify",
                "one identify per wait, and nothing after it"
            );
        }
    }

    /// Under `local-backend = session` a bare id on the UI socket already
    /// means the session's tab, and so does the active tab `identify`
    /// reports — so the id resolved there is the one both legs use on the
    /// session.
    #[tokio::test]
    async fn under_a_session_backend_the_uis_tab_id_is_the_sessions() {
        let session = Fake::session("slot");
        session.with(|world| {
            world.tabs.insert(7, "idle");
            world.dump = "on the session".into();
        });
        let ui = Fake::ui("slot-ui");
        ui.with(|world| {
            world.identify["local_session_socket"] = json!(session.socket());
            world.tabs.clear();
        });
        let exit = wait(&ui, &["--state", "idle", "--text", "on the session"], None).await;
        assert_eq!(exit, Ok(0));
        assert_eq!(ui.with(|world| world.ops().join(" ")), "identify");
        assert_eq!(
            session.with(|world| world.ops().join(" ")),
            "events.subscribe session.identify tab.list tab.dump"
        );
    }

    #[tokio::test]
    async fn a_host_tab_is_refused_before_anything_is_dialled() {
        let fake = Fake::ui("host-tab");
        for (argv, env) in [
            (vec!["--tab", "h1.7", "--state", "idle"], None),
            (vec!["--state", "idle"], Some("h1.7")),
        ] {
            let exit = wait(&fake, &argv, env).await;
            let Err(error) = exit else {
                panic!("{argv:?} {env:?}")
            };
            assert_eq!(error.exit_code(), 2, "{error:?}");
            assert!(error.message().contains("host tab h1.7"), "{error:?}");
        }
        assert!(fake.with(|world| world.log.is_empty()));
    }

    // ------------------------------------------------------------------
    // Several tabs
    // ------------------------------------------------------------------

    /// The wait up to what it prints, for what it saw.
    async fn run_to_end(fake: &Fake, argv: &[&str]) -> Result<Ended, CliError> {
        let socket = fake.socket();
        let full = ["roostctl", "--socket", &socket, "wait"]
            .into_iter()
            .chain(argv.iter().copied());
        let parsed = <crate::Args as clap::Parser>::try_parse_from(full).expect("the argv parses");
        let crate::Cmd::Wait(args) = parsed.command else {
            panic!("{argv:?} is not a wait")
        };
        let selector = fake.selector();
        let environment = crate::window::Environment::default();
        let mut ui = UiSocket::new(&selector, &environment, false);
        tokio::time::timeout(Duration::from_secs(20), waited(&mut ui, &args, None))
            .await
            .expect("the wait never returned")
    }

    /// Tabs 7, 8 and 9, all running.
    fn three_running(tag: &str) -> Fake {
        let fake = Fake::ui(tag);
        fake.with(|world| {
            for tab in [7, 8, 9] {
                world.tabs.insert(tab, "running");
            }
        });
        fake
    }

    fn ids(ended: &Ended) -> Vec<i64> {
        ended.following.observed.iter().map(|tab| tab.id).collect()
    }

    #[tokio::test]
    async fn the_first_of_several_tabs_to_qualify_ends_the_wait() {
        let fake = three_running("several-first");
        fake.on("tab.list", 1, Phase::After, |world| {
            world.set_state(9, "idle");
            world.set_state(8, "needs_input");
        });
        let argv = [
            "--tab",
            "7,8",
            "--tab",
            "9",
            "--state",
            "idle",
            "--state",
            "needs_input",
        ];
        let ended = run_to_end(&fake, &[&argv[..], &["--timeout", "5"]].concat())
            .await
            .expect("tab 9 went idle");
        assert_eq!(ended.winner().id, 9);
        assert_eq!(ids(&ended), [7, 8, 9]);
        assert_eq!(ended.line(), "tab 9: idle");
        let json = ended.json(0);
        assert_eq!(json["tab_id"], "9");
        assert_eq!(json["reason"], "state");
        assert_eq!(json["satisfied"]["state"], "idle");
        assert_eq!(json["tabs"][2]["state"], "idle");
        assert_eq!(
            json["tabs"][1]["state"], "running",
            "the later commit is not read"
        );
    }

    #[tokio::test]
    async fn a_tab_that_already_qualifies_ends_the_wait_at_once() {
        let fake = three_running("several-already");
        fake.with(|world| world.tabs.insert(8, "idle"));
        let ended = run_to_end(
            &fake,
            &["--tab", "7,8,9", "--state", "idle", "--timeout", "0"],
        )
        .await
        .expect("tab 8 is already idle");
        assert_eq!(ended.winner().id, 8);
        assert_eq!(
            fake.with(|world| world.ops().join(" ")),
            "identify events.subscribe identify tab.list"
        );
    }

    /// A snapshot or a commit that satisfies several tabs at once ends the
    /// wait on the first of them in `--tab` order, whatever order the
    /// commit names them in.
    #[tokio::test]
    async fn a_tie_goes_to_the_first_tab_in_tab_order() {
        for (tabs, first) in [("7,8", 7), ("8,7", 8)] {
            let fake = three_running(&format!("tie-batch-{first}"));
            fake.on("tab.list", 1, Phase::After, |world| {
                world.commit(&json!([
                    { "event": "tab.state_changed", "data": { "tab_id": "8", "state": "idle" } },
                    { "event": "tab.state_changed", "data": { "tab_id": "7", "state": "idle" } },
                ]));
            });
            let ended = run_to_end(&fake, &["--tab", tabs, "--state", "idle", "--timeout", "5"])
                .await
                .expect("both went idle");
            assert_eq!(ended.winner().id, first, "{tabs}");
            let json = ended.json(0);
            assert_eq!(
                json["tabs"][1]["state"], "idle",
                "{tabs}: the loser saw the batch too"
            );

            let fake = three_running(&format!("tie-snapshot-{first}"));
            fake.with(|world| {
                world.tabs.insert(7, "idle");
                world.tabs.insert(8, "idle");
            });
            let ended = run_to_end(&fake, &["--tab", tabs, "--state", "idle", "--timeout", "0"])
                .await
                .expect("both are idle");
            assert_eq!(ended.winner().id, first, "{tabs}");
        }
    }

    #[tokio::test]
    async fn state_or_gone_holds_for_a_listed_state_or_a_closed_tab() {
        let close = |tab: i64| {
            move |world: &mut crate::events::fake::World| {
                world.tabs.remove(&tab);
                world.commit(
                    &json!([{ "event": "tab.closed", "data": { "tab_id": tab.to_string() } }]),
                );
            }
        };
        let argv = ["--state", "idle", "--gone", "--timeout", "5"];

        let one_closed = Fake::ui("state-gone-one-closed");
        one_closed.on("tab.list", 1, Phase::After, close(7));
        let ended_one = run_to_end(&one_closed, &[&["--tab", "7"][..], &argv].concat())
            .await
            .expect("tab 7 closed");
        let json = ended_one.json(0);
        assert_eq!(json["reason"], "gone");
        assert_eq!(
            json["satisfied"],
            json!({ "state": null, "text": null, "gone": true })
        );

        let one_idle = Fake::ui("state-gone-one-idle");
        one_idle.on("tab.list", 1, Phase::After, |world| {
            world.set_state(7, "idle")
        });
        let ended_one = run_to_end(&one_idle, &[&["--tab", "7"][..], &argv].concat())
            .await
            .expect("tab 7 went idle");
        let json = ended_one.json(0);
        assert_eq!(json["reason"], "state");
        assert_eq!(
            json["satisfied"],
            json!({ "state": "idle", "text": null, "gone": null })
        );

        let several = three_running("state-gone-several");
        several.on("tab.list", 1, Phase::After, close(8));
        let ended_several = run_to_end(&several, &[&["--tab", "7,8,9"][..], &argv].concat())
            .await
            .expect("tab 8 closed");
        assert_eq!(ended_several.winner().id, 8);
        assert_eq!(ended_several.line(), "tab 8: gone");
        let json = ended_several.json(0);
        assert_eq!(json["reason"], "gone");
        assert_eq!(
            json["tabs"][1],
            json!({
                "tab_id": "8", "exists": false, "state": null, "lifecycle": null,
                "detail": null, "status": null, "last_report_age_s": null,
            })
        );
    }

    /// Without `--gone`, a watched tab that closes can no longer satisfy
    /// the wait, and the others still can.
    #[tokio::test]
    async fn a_watched_tab_that_closes_without_gone_is_passed_over() {
        let fake = three_running("several-closed");
        fake.on("tab.list", 1, Phase::After, |world| {
            world.tabs.remove(&7);
            world.commit(&json!([{ "event": "tab.closed", "data": { "tab_id": "7" } }]));
            world.set_state(8, "idle");
        });
        let ended = run_to_end(
            &fake,
            &["--tab", "7,8", "--state", "idle", "--timeout", "5"],
        )
        .await
        .expect("tab 8 went idle");
        assert_eq!(ended.winner().id, 8);
        assert_eq!(ended.json(0)["tabs"][0]["exists"], false);
    }

    /// A tab id that is not there never satisfies a state, `none`
    /// included, and satisfies `--gone` at once.
    #[tokio::test]
    async fn a_missing_tab_never_satisfies_a_state_and_is_gone_at_once() {
        let fake = Fake::ui("several-missing");
        let exit = wait(
            &fake,
            &["--tab", "42", "--state", "none", "--timeout", "0"],
            None,
        )
        .await;
        assert!(timed_out(&exit), "{exit:?}");

        let ended = run_to_end(
            &fake,
            &[
                "--tab",
                "7,42",
                "--state",
                "idle",
                "--gone",
                "--timeout",
                "0",
            ],
        )
        .await
        .expect("tab 42 is not there");
        assert_eq!(ended.winner().id, 42);
        assert_eq!(ended.json(0)["reason"], "gone");
    }

    /// Every one of these is refused before anything is dialled.
    #[tokio::test]
    async fn a_command_line_run_refuses_is_usage_before_anything_is_dialled() {
        let fake = Fake::ui("several-usage");
        for (argv, says) in [
            (
                &["--tab", "7,8", "--text", "OK"][..],
                "--text watches one tab",
            ),
            (
                &["--tab", "7", "--tab", "8", "--text", "OK"],
                "--text watches one tab",
            ),
            (
                &["--tab", "7", "--gone", "--text", "OK"],
                "--gone cannot be combined with --text",
            ),
            (&["--tab", "7,,8", "--state", "idle"], "empty element"),
            (&["--tab", ",7", "--state", "idle"], "empty element"),
            (&["--tab", "7,", "--state", "idle"], "empty element"),
            (&["--tab", "", "--state", "idle"], "empty element"),
            (&["--tab", "7,h1.8", "--state", "idle"], "host tab h1.8"),
            (
                &["--tab", "7,x", "--state", "idle"],
                "invalid --tab reference: x",
            ),
            (&["--tab", "7,8"], "at least one of"),
        ] {
            let Err(error) = wait(&fake, argv, None).await else {
                panic!("{argv:?} was accepted")
            };
            assert_eq!(
                (error.exit_code(), error.code()),
                (2, "usage"),
                "{argv:?}: {error:?}"
            );
            assert!(error.message().contains(says), "{argv:?}: {error:?}");
        }
        assert!(fake.with(|world| world.log.is_empty()));
    }

    #[test]
    fn duplicate_tabs_collapse_keeping_their_first_position() {
        let parsed = <crate::Args as clap::Parser>::try_parse_from([
            "roostctl", "wait", "--tab", "8,7,8", "--tab", "7", "--tab", "9,8", "--state", "idle",
            "--state", "idle", "--text", "x",
        ]);
        let crate::Cmd::Wait(args) = parsed.expect("the argv parses").command else {
            panic!("not a wait")
        };
        assert_eq!(
            check(&args).map(|checked| checked.tabs).unwrap_err().code(),
            "usage",
            "three tabs and --text"
        );
        let args = Args { text: None, ..args };
        let checked = check(&args).expect("the argv checks");
        assert_eq!(checked.tabs, [8, 7, 9]);
        assert_eq!(checked.want.states, [TabState::Idle]);

        let one = Args {
            tab: vec!["7,7".into()],
            text: Some("x".into()),
            ..args
        };
        assert_eq!(check(&one).expect("one tab, twice").tabs, [7]);
    }

    /// A tab blocked on a permission, as Claude Code's trust dialog
    /// reports it through program status.
    fn blocked_on_trust() -> serde_json::Value {
        json!({
            "agent_lifecycle": "waiting",
            "ownership": {
                "source": "claude", "session_id": "s", "last_event_at": 1000, "detail": "Bash",
            },
            "program_status": {
                "effective_lifecycle": "waiting", "decided_by": "records", "children": 0,
                "record": {
                    "state": "blocked", "kind": "permission", "msg": "trust this folder",
                    "updated_at": 1010,
                },
            },
        })
    }

    #[tokio::test]
    async fn tabs_carry_each_agents_last_report_as_it_arrives() {
        let fake = three_running("several-report");
        fake.with(|world| {
            world
                .tab_fields
                .insert(9, json!({ "shell_state": "foreground_process" }));
        });
        fake.on("tab.list", 1, Phase::After, |world| {
            world.report(8, "needs_input", blocked_on_trust());
        });
        let ended = run_to_end(
            &fake,
            &["--tab", "7,8,9", "--state", "needs_input", "--timeout", "5"],
        )
        .await
        .expect("tab 8 needs input");
        assert_eq!(
            ended.line(),
            "tab 8: needs_input (permission: trust this folder)"
        );
        let json = ended.json(1015);
        assert_eq!(
            json["tabs"],
            json!([
                {
                    "tab_id": "7", "exists": true, "state": "running", "lifecycle": null,
                    "detail": null, "status": null, "last_report_age_s": null,
                },
                {
                    "tab_id": "8", "exists": true, "state": "needs_input",
                    "lifecycle": "waiting", "detail": "Bash",
                    "status": { "state": "blocked", "kind": "permission", "msg": "trust this folder" },
                    "last_report_age_s": 5,
                },
                {
                    "tab_id": "9", "exists": true, "state": "running", "lifecycle": "working",
                    "detail": null, "status": null, "last_report_age_s": null,
                },
            ]),
            "tab 7 is running with no lifecycle axis sent; tab 9 runs a foreground process"
        );
    }

    #[tokio::test]
    async fn agent_text_is_one_line_in_plain_output_and_raw_in_json() {
        let fake = three_running("several-report-newline");
        fake.on("tab.list", 1, Phase::After, |world| {
            let fields = json!({
                "agent_lifecycle": "waiting",
                "ownership": { "source": "claude", "detail": "Approve\nthis\r\n\tnow" },
            });
            world.report(8, "needs_input", fields);
        });
        let ended = run_to_end(
            &fake,
            &["--tab", "7,8", "--state", "needs_input", "--timeout", "5"],
        )
        .await
        .expect("tab 8 needs input");
        assert_eq!(ended.line(), "tab 8: needs_input (Approve this now)");
        assert_eq!(ended.json(0)["tabs"][1]["detail"], "Approve\nthis\r\n\tnow");
    }

    #[tokio::test]
    async fn a_line_is_printed_for_several_tabs_or_state_with_gone() {
        for (nth, (argv, prints)) in [
            (&["--tab", "7,8", "--state", "running"][..], true),
            (&["--tab", "7", "--state", "running", "--gone"], true),
            (&["--tab", "8", "--state", "idle", "--gone"], true),
            (&["--tab", "7", "--state", "running"], false),
            (&["--tab", "8", "--gone"], false),
            (&["--tab", "7", "--text", ""], false),
        ]
        .into_iter()
        .enumerate()
        {
            let fake = Fake::ui(&format!("prints-a-line-{nth}"));
            let full = [argv, &["--timeout", "0"]].concat();
            let ended = run_to_end(&fake, &full)
                .await
                .unwrap_or_else(|error| panic!("{argv:?}: {error:?}"));
            assert_eq!(ended.prints_a_line(), prints, "{argv:?}");
        }
    }

    #[tokio::test]
    async fn tabs_carry_the_report_the_snapshot_already_holds() {
        let fake = three_running("several-report-snapshot");
        fake.with(|world| {
            world.tabs.insert(8, "needs_input");
            world.tab_fields.insert(
                8,
                json!({
                    "agent_lifecycle": "waiting",
                    "ownership": { "source": "claude", "last_event_at": 1000, "detail": "Bash" },
                }),
            );
        });
        let ended = run_to_end(
            &fake,
            &["--tab", "7,8", "--state", "needs_input", "--timeout", "0"],
        )
        .await
        .expect("tab 8 needs input");
        assert_eq!(ended.line(), "tab 8: needs_input (Bash)");
        let tab = &ended.json(990)["tabs"][1];
        assert_eq!(
            (
                &tab["lifecycle"],
                &tab["detail"],
                &tab["status"],
                &tab["last_report_age_s"]
            ),
            (&json!("waiting"), &json!("Bash"), &json!(null), &json!(0)),
            "an age is never negative"
        );
    }

    #[tokio::test]
    async fn one_tabs_json_gains_reason_and_tabs_and_nothing_else() {
        let fake = Fake::ui("one-json");
        fake.with(|world| world.tabs.insert(7, "idle"));
        let ended = run_to_end(&fake, &["--tab", "7", "--state", "idle"])
            .await
            .expect("idle");
        let json = ended.json(0);
        let mut keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["after_ms", "reason", "satisfied", "tab_id", "tabs"]);
        assert_eq!(json["tabs"].as_array().map(Vec::len), Some(1));
    }

    /// A stream lost under a wait for several tabs is resolved again once,
    /// like one tab's, and a different process ends it naming them all.
    #[tokio::test]
    async fn a_lost_stream_is_resolved_again_for_several_tabs() {
        let lagged = three_running("several-lag");
        lagged.on("events.subscribe", 1, Phase::After, |world| {
            world.end_streams(None)
        });
        lagged.on("tab.list", 2, Phase::Before, |world| {
            world.tabs.insert(9, "idle");
        });
        let ended = run_to_end(
            &lagged,
            &["--tab", "7,9", "--state", "idle", "--timeout", "5"],
        )
        .await
        .expect("tab 9 is idle on the second stream");
        assert_eq!(ended.winner().id, 9);
        assert_eq!(lagged.with(|world| world.count("events.subscribe")), 2);

        let restarted = three_running("several-restarted");
        restarted.on("tab.list", 1, Phase::After, |world| {
            world.ack_id = "ui-2".into();
            world.identify["instance_id"] = json!("ui-2");
            world.end_streams(None);
        });
        let Err(CliError::Connection(message)) =
            run_to_end(&restarted, &["--tab", "7,9", "--gone", "--timeout", "5"]).await
        else {
            panic!("a different process answered")
        };
        assert!(
            message.contains("the Roost serving tabs 7, 9 changed"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_timeout_over_several_tabs_names_each_with_its_state() {
        let fake = Fake::ui("several-timeout");
        for (timeout, shown) in [("0.3", "0.3"), ("0", "0")] {
            let exit = wait(
                &fake,
                &["--tab", "7,8", "--state", "idle", "--timeout", timeout],
                None,
            )
            .await;
            assert_eq!(
                exit,
                Err(CliError::Timeout(format!(
                    "timed out after {shown}s waiting for tabs 7 (running), 8 (closed)"
                )))
            );
        }
        let exit = wait(
            &fake,
            &["--tab", "7", "--state", "idle", "--timeout", "0"],
            None,
        )
        .await;
        assert_eq!(
            exit,
            Err(CliError::Timeout(
                "timed out after 0s waiting for tab 7".into()
            )),
            "one tab's message is unchanged"
        );
    }
}
