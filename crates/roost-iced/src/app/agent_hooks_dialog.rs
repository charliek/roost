//! The "Agent integration" card (plan 064 §3.5, reshaped by DL-36 and
//! DL-38): opened from `Agent Integration…` in the command palette, with
//! a switch and a status line per agent Roost connects.
//!
//! There is no first-run card: Claude Code and OpenCode connect through
//! the tab environment and Codex and Grok report over OSC 7501, none of
//! which touches a user file, so every agent is on by default and there
//! is nothing to ask before the user does.
//!
//! Pure on purpose, like [`super::bootstrap`] and
//! [`super::host_notice`]: the status wording and the ring are the parts
//! that have to be right for every combination, and a table test is the
//! only way to say that once. `app.rs` renders what these answer and adds
//! nothing. The strings live here rather than at the widgets so
//! `app.dialog_dump` and the card cannot disagree.

use iced::keyboard::key::Named;
use iced::keyboard::{self, Key};
use roost_agent::{Agent, ALL_AGENTS};
use roost_agent_install::{Delivery, Status};
use roost_ipc::messages::AgentSetHooksAgents;

pub(crate) const TITLE: &str = "Agent integration";

/// What `app.dialog_dump` reports as the card's `mode`: the one mode
/// left, kept on the wire for the clients that read it.
pub(crate) const WIRE_MODE: &str = "preferences";

const LEDE: &str = "Roost shows what your coding agents are doing in the sidebar, the Agents \
     panel and notifications, without changing any agent's own settings.";

const FOOTER: &str = "These switches apply to this machine.";

/// The agents with no Roost row: they speak OSC 7501 and Roost has
/// nothing to switch for them.
pub(crate) const BUILT_IN_LINE: &str =
    "Also built in: crush, pi and Antigravity report their status on their own.";

const CLAUDE_BLOCKED: &str = "Skipped: blocked by your organization's Claude policy";

/// One agent's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentHooksRow {
    pub(crate) agent: Agent,
    pub(crate) on: bool,
    pub(crate) found: bool,
    pub(crate) delivery: Delivery,
    pub(crate) status: Option<String>,
}

impl AgentHooksRow {
    /// The chip beside the name.
    pub(crate) fn chip(&self) -> &'static str {
        if self.found {
            "found here"
        } else {
            "not found here"
        }
    }
}

/// The display name for each agent — what a person calls the product,
/// not the `source` token the wire and the config key use.
pub(crate) fn display_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "Claude Code",
        Agent::Codex => "Codex",
        Agent::Grok => "Grok",
        Agent::Cursor => "Cursor",
        Agent::Opencode => "OpenCode",
    }
}

/// The sentence under each row: how the agent is connected.
pub(crate) fn note(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => {
            "Connected inside Roost tabs only. Nothing is written to ~/.claude. Needs Claude \
             Code 2.1.280 or newer."
        }
        Agent::Opencode => {
            "Connected inside Roost tabs only. Nothing is written to ~/.config/opencode."
        }
        Agent::Codex => "Built in. Codex reports its status to the terminal itself.",
        Agent::Grok => {
            "Built in. Grok, and a cursor-agent updated to Grok Build, reports its status to \
             the terminal itself."
        }
        Agent::Cursor => "No longer connected: an updated cursor-agent is Grok Build.",
    }
}

/// The status line under each row, then what the retire left behind or
/// what came back after it.
pub(crate) fn row_status(status: &Status, claude_blocked: bool) -> String {
    let mut line = if !status.present {
        "not found".to_string()
    } else if !status.on {
        "Off".to_string()
    } else {
        match Delivery::of(status.agent) {
            Delivery::Env if status.agent == Agent::Claude && claude_blocked => {
                CLAUDE_BLOCKED.to_string()
            }
            Delivery::Env => "Connected · nothing written".to_string(),
            Delivery::Osc7501 => "Built in".to_string(),
            Delivery::Retired => "No longer connected".to_string(),
        }
    };
    if status.came_back {
        line.push_str(&format!(
            " · an old Roost entry came back after Roost removed it (synced from an older \
             Roost?): roostctl agent uninstall {} removes it",
            status.agent.source()
        ));
    } else if let Some(left) = status.retired.as_ref().filter(|r| !r.leftovers.is_empty()) {
        let count = left.leftovers.len();
        line.push_str(&format!(
            " · {count} old Roost entr{} left in {} that Roost can't be sure it added: \
             roostctl agent status lists {}",
            if count == 1 { "y" } else { "ies" },
            left.leftovers[0].file,
            if count == 1 { "it" } else { "them" }
        ));
    }
    line
}

fn row(status: &Status, claude_blocked: bool) -> AgentHooksRow {
    AgentHooksRow {
        agent: status.agent,
        on: status.on,
        found: status.present,
        delivery: Delivery::of(status.agent),
        status: Some(row_status(status, claude_blocked)),
    }
}

/// Where the card's Tab traversal sits.
///
/// Its own ring rather than the toolkit's, for [`super::host_dialog`]'s
/// reason — iced 0.14 cannot focus a button — but with none of Add
/// Host's widget-tree probing: this card has no text input, so nothing
/// in it can take the caret and the stored ring is never stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardFocus {
    Switch(usize),
    Confirm,
    Cancel,
}

/// What a key press means once the ring has been consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardKey {
    Toggle(usize),
    Confirm,
    Cancel,
    Nothing,
}

/// Advance the ring one stop, wrapping.
///
/// The order is the form's: the rows in reading order, then the primary
/// action, then the dismiss — the same rule Add Host's ring follows, so
/// Cancel still comes last however the row is drawn.
pub(crate) fn step(at: CardFocus, backwards: bool, switches: usize) -> CardFocus {
    let stops = switches + 2;
    let index = match at {
        CardFocus::Switch(index) if index < switches => index,
        CardFocus::Switch(_) => 0,
        CardFocus::Confirm => switches,
        CardFocus::Cancel => switches + 1,
    };
    let next = if backwards {
        (index + stops - 1) % stops
    } else {
        (index + 1) % stops
    };
    stop_at(next, switches)
}

fn stop_at(index: usize, switches: usize) -> CardFocus {
    match index.checked_sub(switches) {
        None => CardFocus::Switch(index),
        Some(0) => CardFocus::Confirm,
        Some(_) => CardFocus::Cancel,
    }
}

/// Whether this press is a bare Tab or Shift+Tab, and which way it goes.
pub(crate) fn tab_step_direction(event: &keyboard::Event) -> Option<bool> {
    super::host_dialog::tab_step_direction(event)
}

/// What Enter, Space or Escape means to the card.
///
/// Space is the button-activation key and so is also what toggles a
/// switch — that is the platform convention for a focused control, and
/// it takes no modifier for Add Host's reason (Ctrl/Alt/Super+Space
/// belong to a compositor's input switcher and the app's accelerators).
///
/// Enter is the **dialog's primary action wherever the ring sits**,
/// including on a switch: that is what Enter means in a dialog, and it
/// is the same rule Add Host follows from a field. A user who wants to
/// flip a switch from the keyboard presses Space, which is what the
/// switch itself responds to.
pub(crate) fn key_action(event: &keyboard::Event, at: CardFocus) -> CardKey {
    let keyboard::Event::KeyPressed {
        key,
        repeat: false,
        modifiers,
        ..
    } = event
    else {
        return CardKey::Nothing;
    };
    let bare = !(modifiers.control() || modifiers.alt() || modifiers.logo());
    match (key.as_ref(), at) {
        (Key::Named(Named::Escape), _) => CardKey::Cancel,
        (Key::Named(Named::Enter), CardFocus::Cancel) => CardKey::Cancel,
        (Key::Named(Named::Enter), _) => CardKey::Confirm,
        (Key::Named(Named::Space), CardFocus::Switch(index)) if bare => CardKey::Toggle(index),
        (Key::Named(Named::Space), CardFocus::Confirm) if bare => CardKey::Confirm,
        (Key::Named(Named::Space), CardFocus::Cancel) if bare => CardKey::Cancel,
        _ => CardKey::Nothing,
    }
}

/// The card's live contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentHooksDraft {
    rows: Vec<AgentHooksRow>,
    focus: CardFocus,
}

impl AgentHooksDraft {
    /// The card for `statuses`, one row per agent Roost connects, in
    /// `ALL_AGENTS` order; a retired agent has no switch and no row.
    pub(crate) fn new(statuses: &[Status], claude_blocked: bool) -> Self {
        Self {
            rows: statuses
                .iter()
                .filter(|status| ALL_AGENTS.contains(&status.agent))
                .map(|status| row(status, claude_blocked))
                .collect(),
            focus: CardFocus::Switch(0),
        }
    }

    pub(crate) fn lede(&self) -> &'static str {
        LEDE
    }

    pub(crate) fn footer(&self) -> &'static str {
        FOOTER
    }

    pub(crate) fn built_in_line(&self) -> &'static str {
        BUILT_IN_LINE
    }

    pub(crate) fn rows(&self) -> &[AgentHooksRow] {
        &self.rows
    }

    pub(crate) fn focus(&self) -> CardFocus {
        self.focus
    }

    pub(crate) fn step_focus(&mut self, backwards: bool) {
        self.focus = step(self.focus, backwards, self.rows.len());
    }

    /// Flip one switch, and move the ring onto it — the ring must never
    /// be drawn somewhere the user is not acting.
    pub(crate) fn toggle(&mut self, index: usize) {
        let Some(row) = self.rows.get_mut(index) else {
            return;
        };
        row.on = !row.on;
        self.focus = CardFocus::Switch(index);
    }

    /// `app.dialog_answer`'s `toggle:<agent>`. By name rather than by
    /// index so the harness names what it means; an agent no row carries
    /// is an error rather than a silent no-op.
    pub(crate) fn toggle_named(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .rows
            .iter()
            .position(|row| row.agent.source() == name)
            .ok_or_else(|| format!("the agent-hooks card has no row for {name:?}"))?;
        self.toggle(index);
        Ok(())
    }

    pub(crate) fn on_count(&self) -> usize {
        self.rows.iter().filter(|row| row.on).count()
    }

    /// What confirming sends to `agent.set_hooks`: every agent that is
    /// on, in `ALL_AGENTS` order.
    ///
    /// Every agent off is the word `off`, not an empty list: the op
    /// refuses an empty `agents`, and `off` is the spelling that says
    /// "the user answered, and the answer was nothing".
    pub(crate) fn wire_agents(&self) -> AgentSetHooksAgents {
        let names: Vec<String> = self
            .rows
            .iter()
            .filter(|row| row.on)
            .map(|row| row.agent.source().to_string())
            .collect();
        if names.is_empty() {
            AgentSetHooksAgents::Off
        } else {
            AgentSetHooksAgents::List(names)
        }
    }

    pub(crate) fn dismiss_label(&self) -> &'static str {
        "Cancel"
    }

    /// Zero has its own spelling, since a bare "Apply" would hide that it
    /// writes `off`.
    pub(crate) fn confirm_label(&self) -> String {
        if self.on_count() == 0 {
            "Apply: turn off".to_string()
        } else {
            "Apply".to_string()
        }
    }

    /// Both buttons in render order, the dismissing one first — what
    /// `app.dialog_dump` reports and what the row draws.
    pub(crate) fn buttons(&self) -> Vec<String> {
        vec![self.dismiss_label().to_string(), self.confirm_label()]
    }

    /// Which button the ring is drawn around, if either.
    pub(super) fn button_ring(&self) -> super::host_dialog::ButtonRing {
        super::host_dialog::ButtonRing {
            cancel: self.focus == CardFocus::Cancel,
            confirm: self.focus == CardFocus::Confirm,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roost_agent_install::retire::{Leftover, LeftoverReason, Retired};

    fn status(agent: Agent) -> Status {
        Status {
            agent,
            present: true,
            wired: None,
            entries_on_disk: false,
            up_to_date: false,
            noticed: false,
            allowed: false,
            files: Vec::new(),
            skipped: None,
            warnings: Vec::new(),
            on: true,
            retired: None,
            came_back: false,
        }
    }

    /// What the survey's status walk hands the card: every adapter,
    /// retired ones included.
    fn all() -> Vec<Status> {
        roost_agent::every_agent().map(status).collect()
    }

    fn agents(card: &AgentHooksDraft) -> Vec<Agent> {
        card.rows().iter().map(|row| row.agent).collect()
    }

    /// The card has a switch per connected agent, prefilled from the
    /// switches, and no row for a retired one.
    #[test]
    fn the_card_has_a_switch_per_connected_agent_from_the_switches() {
        let mut statuses = all();
        statuses[3].on = false;
        let card = AgentHooksDraft::new(&statuses, false);
        assert_eq!(agents(&card), ALL_AGENTS.to_vec());
        assert_eq!(
            card.rows().iter().map(|row| row.on).collect::<Vec<_>>(),
            [true, true, true, false]
        );
        assert_eq!(card.buttons(), ["Cancel", "Apply"]);
        assert_eq!(
            card.wire_agents(),
            AgentSetHooksAgents::List(["claude", "codex", "grok"].map(String::from).to_vec())
        );
        let mut card = card;
        assert!(card.toggle_named("cursor").is_err(), "no row for cursor");
    }

    #[test]
    fn every_switch_off_is_the_word_off() {
        let mut statuses = all();
        for status in &mut statuses {
            status.on = false;
        }
        let card = AgentHooksDraft::new(&statuses, false);
        assert_eq!(card.buttons(), ["Cancel", "Apply: turn off"]);
        assert_eq!(card.wire_agents(), AgentSetHooksAgents::Off);
    }

    /// The status line says how each agent is connected.
    #[test]
    fn the_status_line_says_the_delivery() {
        let line = |status: &Status, blocked| row_status(status, blocked);
        assert_eq!(
            line(&status(Agent::Claude), false),
            "Connected · nothing written"
        );
        assert_eq!(line(&status(Agent::Claude), true), CLAUDE_BLOCKED);
        assert_eq!(
            line(&status(Agent::Opencode), true),
            "Connected · nothing written",
            "the policy is Claude's alone"
        );
        assert_eq!(line(&status(Agent::Codex), false), "Built in");
        let mut off = status(Agent::Grok);
        off.on = false;
        assert_eq!(line(&off, false), "Off");
        let mut absent = status(Agent::Grok);
        absent.present = false;
        assert_eq!(line(&absent, false), "not found");
        assert_eq!(line(&status(Agent::Cursor), false), "No longer connected");
    }

    /// What the retire left, or what came back after it, is on the line.
    #[test]
    fn leftovers_and_a_comeback_are_named() {
        let mut left = status(Agent::Claude);
        left.retired = Some(Retired {
            version: 4,
            at: 0,
            complete: true,
            misses: 0,
            changed: Vec::new(),
            backups: Vec::new(),
            leftovers: vec![Leftover {
                file: "/home/u/.claude/settings.json".into(),
                event: Some("Stop".into()),
                reason: LeftoverReason::Annotated,
            }],
            noticed: false,
        });
        let line = row_status(&left, false);
        assert!(
            line.starts_with(
                "Connected · nothing written · 1 old Roost entry left in \
                 /home/u/.claude/settings.json"
            ),
            "{line}"
        );
        let mut back = status(Agent::Claude);
        back.came_back = true;
        assert!(
            row_status(&back, false).contains("roostctl agent uninstall claude"),
            "{}",
            row_status(&back, false)
        );
    }

    fn draft(on: [bool; 4]) -> AgentHooksDraft {
        let mut statuses = all();
        for (status, on) in statuses.iter_mut().zip(on) {
            status.on = on;
        }
        AgentHooksDraft::new(&statuses, false)
    }

    /// A toggle by name is the harness's spelling; an agent no row
    /// carries is an error rather than a silent no-op.
    #[test]
    fn a_toggle_names_its_agent() {
        let mut card = draft([false; 4]);
        card.toggle_named("codex").unwrap();
        assert!(card.rows()[1].on);
        assert_eq!(
            card.focus(),
            CardFocus::Switch(1),
            "the ring follows the act"
        );
        card.toggle_named("codex").unwrap();
        assert!(!card.rows()[1].on, "a second toggle switches it back off");
        assert!(card.toggle_named("gemini").unwrap_err().contains("gemini"));
    }

    /// The switches, then the primary, then the dismiss — and back.
    #[test]
    fn tab_walks_the_switches_then_the_buttons_and_wraps() {
        let mut at = CardFocus::Switch(0);
        let mut walked = vec![at];
        for _ in 0..7 {
            at = step(at, false, 5);
            walked.push(at);
        }
        assert_eq!(
            walked,
            vec![
                CardFocus::Switch(0),
                CardFocus::Switch(1),
                CardFocus::Switch(2),
                CardFocus::Switch(3),
                CardFocus::Switch(4),
                CardFocus::Confirm,
                CardFocus::Cancel,
                CardFocus::Switch(0),
            ]
        );
        assert_eq!(step(CardFocus::Switch(0), true, 5), CardFocus::Cancel);
        assert_eq!(step(CardFocus::Cancel, true, 5), CardFocus::Confirm);
    }

    fn press(key: Key, modifiers: keyboard::Modifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Space),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    /// Space acts on whatever the ring is on; Enter is the dialog's
    /// primary action wherever it sits, which is what Enter means in a
    /// dialog — a switch is flipped with Space.
    #[test]
    fn space_acts_on_the_ring_and_enter_is_always_the_primary() {
        let bare = keyboard::Modifiers::default();
        assert_eq!(
            key_action(&press(Key::Named(Named::Space), bare), CardFocus::Switch(3)),
            CardKey::Toggle(3)
        );
        assert_eq!(
            key_action(&press(Key::Named(Named::Space), bare), CardFocus::Confirm),
            CardKey::Confirm
        );
        assert_eq!(
            key_action(&press(Key::Named(Named::Space), bare), CardFocus::Cancel),
            CardKey::Cancel
        );
        assert_eq!(
            key_action(&press(Key::Named(Named::Enter), bare), CardFocus::Switch(3)),
            CardKey::Confirm
        );
        assert_eq!(
            key_action(&press(Key::Named(Named::Enter), bare), CardFocus::Cancel),
            CardKey::Cancel
        );
        for at in [CardFocus::Switch(0), CardFocus::Confirm, CardFocus::Cancel] {
            assert_eq!(
                key_action(&press(Key::Named(Named::Escape), bare), at),
                CardKey::Cancel
            );
        }
    }

    /// Space takes no modifier, for `host_dialog`'s reason.
    #[test]
    fn a_modified_space_acts_on_nothing() {
        for modifiers in [
            keyboard::Modifiers::CTRL,
            keyboard::Modifiers::ALT,
            keyboard::Modifiers::LOGO,
        ] {
            assert_eq!(
                key_action(
                    &press(Key::Named(Named::Space), modifiers),
                    CardFocus::Switch(0)
                ),
                CardKey::Nothing,
                "{modifiers:?}+Space must not flip a switch"
            );
        }
    }

    /// The ring is drawn on at most one button, and on neither while it
    /// sits on a switch.
    #[test]
    fn the_button_ring_follows_the_focus() {
        let mut card = draft([false; 4]);
        assert_eq!(
            card.button_ring(),
            super::super::host_dialog::ButtonRing::default(),
            "no button is ringed while the ring sits on a switch"
        );
        for _ in 0..4 {
            card.step_focus(false);
        }
        assert_eq!(card.focus(), CardFocus::Confirm);
        assert!(card.button_ring().confirm && !card.button_ring().cancel);
        card.step_focus(false);
        assert!(card.button_ring().cancel && !card.button_ring().confirm);
    }
}
