//! New/edit issue dialog state: field ordering, focus and text editing.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::style::{Modifier, Style};
use ratatui_textarea::{CursorMove, TextArea, WrapMode};

use crate::external::linear::LinearIssue;
use crate::types::{
    AgentKind, AgentMode, Column, Issue, IssueKind, LinkedGithubPr, LinkedLinearProject,
};
use crate::ui::styles;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogField {
    Kind,
    Agent,
    Mode,
    Linear,
    LinearProject,
    GithubPr,
    Title,
    Prompt,
}

pub struct DialogState {
    pub kind: IssueKind,
    /// Always a single line. Read it with `title_text`.
    pub title: TextArea<'static>,
    pub prompt: TextArea<'static>,
    pub available_agents: Vec<AgentKind>,
    pub agent_mode: AgentMode,
    pub agent_kind: AgentKind,
    /// The agent shown when the dialog opened (post-normalization). Submit
    /// compares against this to tell a user-made switch from the silent
    /// fallback `resolve_agent_kind` applies when the stored agent isn't
    /// available — only the former should kill a live session.
    pub initial_agent_kind: AgentKind,
    /// The focused field. Always one of `ordered_fields`: a field only
    /// disappears while the focus is on the field that hides it.
    pub focused: DialogField,
    /// ID of the issue being edited, `None` for a new issue. Submit resolves
    /// the issue by id, since background merges can reorder issues while the
    /// dialog is open.
    pub editing_issue_id: Option<String>,
    pub target_column: Option<Column>,
    pub linear_issues: Vec<LinearIssue>,
    pub linear_detached: bool,
    pub linear_available: bool,
    pub linear_projects: Vec<LinkedLinearProject>,
    /// Set once the user adds or removes a project, so submit only writes
    /// the list back when it was actually changed here.
    pub linear_projects_edited: bool,
    pub github_prs: Vec<LinkedGithubPr>,
    pub github_stack: Option<u32>,
    pub github_pr_cleared: bool,
    pub github_available: bool,
    /// Stored session ids that can't be resumed anymore, so the picker hides
    /// their resume marker. Detected once at open; keyed by id so a new
    /// session landing while the dialog is up shows again.
    pub lost_sessions: BTreeMap<AgentKind, String>,
    /// Agents whose stored session the user dropped; submit forgets them so
    /// the next launch starts fresh.
    pub forgotten_sessions: BTreeSet<AgentKind>,
}

/// A dialog text field holding `lines`, with the cursor at the end.
fn make_textarea(lines: Vec<String>, wrap: WrapMode) -> TextArea<'static> {
    let mut ta = TextArea::new(lines);
    ta.set_cursor_line_style(Style::default());
    ta.set_cursor_style(
        Style::default()
            .fg(styles::ACCENT)
            .add_modifier(Modifier::REVERSED),
    );
    ta.set_block(ratatui::widgets::Block::default());
    ta.set_wrap_mode(wrap);
    ta.move_cursor(CursorMove::Bottom);
    ta.move_cursor(CursorMove::End);
    ta
}

fn make_prompt_textarea(text: &str) -> TextArea<'static> {
    make_textarea(text.lines().map(String::from).collect(), WrapMode::Word)
}

/// The title wraps anywhere, since it is one line that can be one long word.
fn make_title_textarea(text: &str) -> TextArea<'static> {
    let line = text.replace(['\n', '\r'], " ");
    make_textarea(vec![line], WrapMode::Glyph)
}

impl DialogState {
    pub fn new(
        agent_kind: AgentKind,
        agent_mode: AgentMode,
        available_agents: Vec<AgentKind>,
        linear_available: bool,
        github_available: bool,
    ) -> Self {
        let kind = IssueKind::Agentic;
        let resolved_agent = Self::resolve_agent_kind(agent_kind, &available_agents);
        DialogState {
            kind,
            title: make_title_textarea(""),
            prompt: make_prompt_textarea(""),
            available_agents,
            agent_mode: Self::normalize_mode_for_agent(agent_mode, resolved_agent),
            agent_kind: resolved_agent,
            initial_agent_kind: resolved_agent,
            focused: DialogField::Title,
            editing_issue_id: None,
            target_column: None,
            linear_issues: Vec::new(),
            linear_detached: false,
            linear_available,
            linear_projects: Vec::new(),
            linear_projects_edited: false,
            github_prs: Vec::new(),
            github_stack: None,
            github_pr_cleared: false,
            github_available,
            lost_sessions: BTreeMap::new(),
            forgotten_sessions: BTreeSet::new(),
        }
    }

    pub fn from_issue(
        issue: &Issue,
        available_agents: Vec<AgentKind>,
        linear_available: bool,
        github_available: bool,
    ) -> Self {
        let prompt_text = issue.prompt.as_deref().unwrap_or("");

        let linear_issues: Vec<LinearIssue> = issue
            .linear_links
            .iter()
            .map(|link| LinearIssue {
                id: link.id.clone(),
                identifier: link.identifier.clone(),
                title: issue.title.clone(),
                url: link.url.clone(),
                branch_name: String::new(),
                priority: 0,
                state_name: String::new(),
                team_key: String::new(),
            })
            .collect();

        let github_prs = issue.github_pr_links.clone();

        let resolved_agent = Self::resolve_agent_kind(issue.agent_kind, &available_agents);
        DialogState {
            kind: issue.kind,
            title: make_title_textarea(&issue.title),
            prompt: make_prompt_textarea(prompt_text),
            available_agents,
            agent_mode: Self::normalize_mode_for_agent(issue.agent_mode, resolved_agent),
            agent_kind: resolved_agent,
            initial_agent_kind: resolved_agent,
            focused: DialogField::Title,
            editing_issue_id: Some(issue.id.clone()),
            target_column: None,
            linear_issues,
            linear_detached: false,
            linear_available,
            linear_projects: issue.linear_projects.clone(),
            linear_projects_edited: false,
            github_prs,
            github_stack: issue.github_stack,
            github_pr_cleared: false,
            github_available,
            lost_sessions: BTreeMap::new(),
            forgotten_sessions: BTreeSet::new(),
        }
    }

    fn resolve_agent_kind(preferred: AgentKind, available_agents: &[AgentKind]) -> AgentKind {
        if available_agents.contains(&preferred) {
            return preferred;
        }
        available_agents.first().copied().unwrap_or(preferred)
    }

    fn normalize_mode_for_agent(mode: AgentMode, agent_kind: AgentKind) -> AgentMode {
        // Pi has a single mode; pin it to Build so a stale Plan/Yolo from
        // another agent never carries over (and no mode picker is shown).
        if !agent_kind.has_modes() {
            return AgentMode::Build;
        }
        if agent_kind == AgentKind::OpenCode && mode == AgentMode::Yolo {
            AgentMode::Build
        } else {
            mode
        }
    }

    fn set_agent_at(&mut self, index: usize) {
        self.agent_kind = self.available_agents[index];
        self.agent_mode = Self::normalize_mode_for_agent(self.agent_mode, self.agent_kind);
    }

    fn cycle_agent_next(&mut self) {
        let len = self.available_agents.len();
        if len == 0 {
            return;
        }
        let idx = self.agent_index();
        self.set_agent_at((idx + 1) % len);
    }

    fn cycle_agent_prev(&mut self) {
        let len = self.available_agents.len();
        if len == 0 {
            return;
        }
        let idx = self.agent_index();
        self.set_agent_at(if idx == 0 { len - 1 } else { idx - 1 });
    }

    fn agent_index(&self) -> usize {
        self.available_agents
            .iter()
            .position(|kind| *kind == self.agent_kind)
            .unwrap_or(0)
    }

    pub fn prompt_text(&self) -> String {
        self.prompt.lines().join("\n")
    }

    pub fn set_prompt_text(&mut self, text: &str) {
        self.prompt = make_prompt_textarea(text);
    }

    pub fn title_text(&self) -> &str {
        &self.title.lines()[0]
    }

    /// Whether the dialog edits an existing issue rather than creating one.
    pub fn is_editing(&self) -> bool {
        self.editing_issue_id.is_some()
    }

    pub fn current_field(&self) -> DialogField {
        self.focused
    }

    pub(crate) fn ordered_fields(&self) -> Vec<DialogField> {
        let mut fields = vec![DialogField::Kind];
        if self.linear_available {
            fields.push(DialogField::Linear);
        }
        // Only orchestrators drive Linear projects.
        if self.linear_available && self.kind.links_linear_projects() {
            fields.push(DialogField::LinearProject);
        }
        // Orchestrators coordinate other issues and have no PR of their own.
        if self.github_available && self.kind != IssueKind::Orchestrator {
            fields.push(DialogField::GithubPr);
        }
        if self.kind.is_agentic() {
            fields.push(DialogField::Agent);
            if !self.available_agents.is_empty() && self.agent_kind.has_modes() {
                fields.push(DialogField::Mode);
            }
        }
        fields.push(DialogField::Title);
        fields.push(DialogField::Prompt);
        fields
    }

    pub fn is_on_linear_field(&self) -> bool {
        self.current_field() == DialogField::Linear
    }

    pub fn is_on_linear_project_field(&self) -> bool {
        self.current_field() == DialogField::LinearProject
    }

    pub fn is_on_github_field(&self) -> bool {
        self.current_field() == DialogField::GithubPr
    }

    pub fn is_on_agent_field(&self) -> bool {
        self.current_field() == DialogField::Agent
    }

    /// Whether the resume marker should show for `agent`, given the live
    /// issue's stored sessions.
    pub fn shows_session(&self, agent: AgentKind, sessions: &BTreeMap<AgentKind, String>) -> bool {
        sessions
            .get(&agent)
            .is_some_and(|sid| self.lost_sessions.get(&agent) != Some(sid))
            && !self.forgotten_sessions.contains(&agent)
    }

    pub fn next_field(&mut self) {
        self.step_field(1);
    }

    pub fn prev_field(&mut self) {
        self.step_field(-1);
    }

    /// Moves the focus `step` fields along `ordered_fields`, wrapping round.
    fn step_field(&mut self, step: isize) {
        let fields = self.ordered_fields();
        let current = fields
            .iter()
            .position(|field| *field == self.focused)
            .unwrap_or(0);
        let next = (current as isize + step).rem_euclid(fields.len() as isize);
        self.focused = fields[next as usize];
    }

    /// The text field under the cursor, if the focus is on one.
    fn focused_text(&mut self) -> Option<&mut TextArea<'static>> {
        match self.focused {
            DialogField::Title => Some(&mut self.title),
            DialogField::Prompt => Some(&mut self.prompt),
            _ => None,
        }
    }

    pub fn push_char(&mut self, c: char) {
        match self.current_field() {
            // Cloud cards keep their kind; the selector never offers Cloud.
            DialogField::Kind if self.kind == IssueKind::Cloud => {}
            DialogField::Kind => {
                const KIND_ORDER: [IssueKind; 3] = [
                    IssueKind::Agentic,
                    IssueKind::Orchestrator,
                    IssueKind::NonAgentic,
                ];
                let idx = KIND_ORDER.iter().position(|k| *k == self.kind).unwrap_or(0);
                match c {
                    ' ' => self.kind = KIND_ORDER[(idx + 1) % KIND_ORDER.len()],
                    'h' => self.kind = KIND_ORDER[idx.saturating_sub(1)],
                    'l' => self.kind = KIND_ORDER[(idx + 1).min(KIND_ORDER.len() - 1)],
                    _ => {}
                }
                if self.kind.is_agentic() {
                    self.agent_kind =
                        Self::resolve_agent_kind(self.agent_kind, &self.available_agents);
                    self.agent_mode =
                        Self::normalize_mode_for_agent(self.agent_mode, self.agent_kind);
                }
            }
            DialogField::Agent => match c {
                ' ' | 'l' => self.cycle_agent_next(),
                'h' => self.cycle_agent_prev(),
                _ => {}
            },
            DialogField::Mode => {
                if self.available_agents.is_empty() {
                    return;
                }
                if c == ' ' || c == 'h' || c == 'l' {
                    // Yolo agents cycle Plan→Build→Yolo; the rest toggle
                    // Plan↔Build. Pi has a single mode and no Mode field, so
                    // its toggle is unreachable in practice but a safe no-op.
                    self.agent_mode = if crate::external::agent::supports_yolo(self.agent_kind) {
                        self.agent_mode.next_for_yolo_agents()
                    } else {
                        self.agent_mode.toggle()
                    };
                }
            }
            DialogField::Linear | DialogField::LinearProject | DialogField::GithubPr => {}
            // The title stays one line: line breaks and other control
            // characters (a pasted newline, a tab) are dropped.
            DialogField::Title if c.is_control() => {}
            DialogField::Title => self.title.insert_char(c),
            DialogField::Prompt => self.prompt.insert_char(c),
        }
    }

    pub fn delete_char(&mut self) {
        if let Some(text) = self.focused_text() {
            text.delete_char();
        }
    }

    pub fn delete_char_forward(&mut self) {
        if let Some(text) = self.focused_text() {
            text.delete_next_char();
        }
    }

    pub fn move_cursor_left(&mut self) {
        self.move_cursor(CursorMove::Back);
    }

    pub fn move_cursor_right(&mut self) {
        self.move_cursor(CursorMove::Forward);
    }

    pub fn move_cursor_start(&mut self) {
        self.move_cursor(CursorMove::Head);
    }

    pub fn move_cursor_end(&mut self) {
        self.move_cursor(CursorMove::End);
    }

    fn move_cursor(&mut self, cursor_move: CursorMove) {
        if let Some(text) = self.focused_text() {
            text.move_cursor(cursor_move);
        }
    }

    pub fn delete_word_backward(&mut self) {
        match self.current_field() {
            DialogField::Title => delete_to_word_start(&mut self.title),
            DialogField::Prompt => {
                self.prompt.delete_word();
            }
            _ => {}
        }
    }

    pub fn clear_to_start(&mut self) {
        if let Some(text) = self.focused_text() {
            text.delete_line_by_head();
        }
    }
}

/// Deletes back to the start of the word before the cursor, where a word is
/// anything between whitespace (`TextArea::delete_word` also stops at
/// punctuation, which is too fine for a title like `fix: foo-bar`).
fn delete_to_word_start(text: &mut TextArea<'static>) {
    let (row, cursor) = (text.cursor().0, text.cursor().1);
    let chars: Vec<char> = text.lines()[row].chars().collect();
    let mut start = cursor.min(chars.len());
    while start > 0 && chars[start - 1].is_whitespace() {
        start -= 1;
    }
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    text.move_cursor(CursorMove::Jump(row as u16, start as u16));
    text.delete_str(cursor - start);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog() -> DialogState {
        DialogState::new(
            AgentKind::Claude,
            AgentMode::Build,
            vec![AgentKind::Claude, AgentKind::Pi],
            true,
            true,
        )
    }

    fn type_text(dialog: &mut DialogState, text: &str) {
        for c in text.chars() {
            dialog.push_char(c);
        }
    }

    #[test]
    fn a_new_dialog_starts_on_the_title() {
        assert_eq!(dialog().current_field(), DialogField::Title);
    }

    #[test]
    fn title_takes_typed_text_at_the_cursor() {
        let mut d = dialog();
        type_text(&mut d, "helo");
        d.move_cursor_left();
        d.push_char('l');
        assert_eq!(d.title_text(), "hello");
    }

    #[test]
    fn title_drops_line_breaks_and_control_characters() {
        let mut d = dialog();
        type_text(&mut d, "one\ntwo\r\tthree");
        assert_eq!(d.title_text(), "onetwothree");
        assert_eq!(d.title.lines().len(), 1);
    }

    #[test]
    fn a_title_with_line_breaks_opens_as_one_line() {
        let issue = Issue::new("bork-1", "two\nlines", Column::Todo, AgentKind::Claude);
        let d = DialogState::from_issue(&issue, vec![AgentKind::Claude], false, false);
        assert_eq!(d.title_text(), "two lines");
    }

    #[test]
    fn title_backspace_and_delete_stay_on_the_one_line() {
        let mut d = dialog();
        type_text(&mut d, "abc");
        d.delete_char();
        assert_eq!(d.title_text(), "ab");
        d.delete_char_forward();
        assert_eq!(d.title_text(), "ab");
        d.move_cursor_start();
        d.delete_char();
        assert_eq!(d.title_text(), "ab");
        d.delete_char_forward();
        assert_eq!(d.title_text(), "b");
    }

    #[test]
    fn ctrl_a_and_ctrl_e_move_to_the_ends_of_the_title() {
        let mut d = dialog();
        type_text(&mut d, "middle");
        d.move_cursor_start();
        d.push_char('<');
        d.move_cursor_end();
        d.push_char('>');
        assert_eq!(d.title_text(), "<middle>");
    }

    #[test]
    fn ctrl_w_deletes_the_whitespace_delimited_word_before_the_cursor() {
        let mut d = dialog();
        type_text(&mut d, "fix: foo-bar baz  ");
        d.delete_word_backward();
        assert_eq!(d.title_text(), "fix: foo-bar ");
        d.delete_word_backward();
        assert_eq!(d.title_text(), "fix: ");
        d.delete_word_backward();
        d.delete_word_backward();
        assert_eq!(d.title_text(), "");
    }

    #[test]
    fn ctrl_w_keeps_the_text_after_the_cursor() {
        let mut d = dialog();
        type_text(&mut d, "h\u{e9}llo w\u{f6}rld");
        d.move_cursor_left();
        d.move_cursor_left();
        d.delete_word_backward();
        assert_eq!(d.title_text(), "h\u{e9}llo ld");
    }

    #[test]
    fn ctrl_u_clears_from_the_cursor_to_the_start() {
        let mut d = dialog();
        type_text(&mut d, "keep this");
        d.move_cursor_left();
        d.move_cursor_left();
        d.clear_to_start();
        assert_eq!(d.title_text(), "is");
        d.clear_to_start();
        assert_eq!(d.title_text(), "is");
    }

    #[test]
    fn focus_follows_the_field_when_the_field_list_changes_shape() {
        let mut d = dialog();
        d.focused = DialogField::Kind;
        // Agentic -> Orchestrator adds the Projects field and drops GitHub.
        d.push_char('l');
        assert_eq!(d.kind, IssueKind::Orchestrator);
        assert_eq!(d.current_field(), DialogField::Kind);
        d.next_field();
        assert_eq!(d.current_field(), DialogField::Linear);
        d.next_field();
        assert_eq!(d.current_field(), DialogField::LinearProject);
    }

    #[test]
    fn next_and_prev_wrap_around_the_ordered_fields() {
        let mut d = dialog();
        assert_eq!(
            d.ordered_fields(),
            [
                DialogField::Kind,
                DialogField::Linear,
                DialogField::GithubPr,
                DialogField::Agent,
                DialogField::Mode,
                DialogField::Title,
                DialogField::Prompt,
            ]
        );
        d.next_field();
        assert_eq!(d.current_field(), DialogField::Prompt);
        d.next_field();
        assert_eq!(d.current_field(), DialogField::Kind);
        d.prev_field();
        assert_eq!(d.current_field(), DialogField::Prompt);
    }

    #[test]
    fn choosing_a_single_mode_agent_hides_mode_and_keeps_the_focus() {
        let mut d = dialog();
        d.focused = DialogField::Agent;
        d.push_char('l');
        assert_eq!(d.agent_kind, AgentKind::Pi);
        assert!(!d.ordered_fields().contains(&DialogField::Mode));
        assert_eq!(d.current_field(), DialogField::Agent);
        d.next_field();
        assert_eq!(d.current_field(), DialogField::Title);
    }

    #[test]
    fn editing_is_told_by_the_issue_id() {
        let issue = Issue::new("bork-1", "Existing", Column::Todo, AgentKind::Claude);
        let d = DialogState::from_issue(&issue, vec![AgentKind::Claude], false, false);
        assert!(d.is_editing());
        assert_eq!(d.title_text(), "Existing");
        assert_eq!(d.title.cursor().1, 8);
        assert!(!dialog().is_editing());
    }
}
