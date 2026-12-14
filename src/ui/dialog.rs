use std::collections::BTreeMap;

use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap};
use ratatui::Frame;
use ratatui_textarea::TextArea;

use crate::app::{App, DialogField, MessageKind};
use crate::dialog_state::KIND_ORDER;
use crate::types::{AgentMode, IssueKind};
use crate::ui::styles;

const DIALOG_HEIGHT: u16 = 34;
// Wide enough for the Kind row's three radio options plus the field label.
const DIALOG_MIN_WIDTH: u16 = 54;
const DIALOG_MAX_WIDTH: u16 = 80;
const LABEL_WIDTH: u16 = 10;
/// The title always takes this many rows, so the prompt below it stays put
/// while the title grows. A longer title scrolls.
const TITLE_ROWS: u16 = 2;
/// Inner height below which the title drops to one row: with every field
/// shown, a second title row would push the prompt under the footer.
const ROOMY_HEIGHT: u16 = 20;
const PROMPT_VISIBLE_LINES: u16 = 12;

pub fn render_dialog(frame: &mut Frame, app: &App) {
    let dialog = match &app.dialog {
        Some(d) => d,
        None => return,
    };

    let width = (frame.area().width * 60 / 100).clamp(DIALOG_MIN_WIDTH, DIALOG_MAX_WIDTH);
    let dialog_title = if dialog.is_editing() {
        "Edit Issue"
    } else {
        "New Issue"
    };
    let inner = styles::popup(frame, dialog_title, width, DIALOG_HEIGHT);

    if inner.height < 12 || inner.width < 10 {
        return;
    }

    let focused = dialog.current_field();
    let mut next_row: u16 = 1;
    // The next field's row: `height` rows plus a blank one below.
    let mut field_area = |height: u16| {
        let area = Rect::new(inner.x + 1, inner.y + next_row, inner.width - 2, height);
        next_row += height + 1;
        area
    };

    let kind_field = if dialog.kind == IssueKind::Cloud {
        // Cloud cards keep their kind; the selector never offers Cloud.
        RadioField {
            label: "Kind:",
            options: vec![kind_label(IssueKind::Cloud)],
            selected: Some(0),
            note: "locked",
        }
    } else {
        RadioField {
            label: "Kind:",
            options: KIND_ORDER.map(kind_label).to_vec(),
            selected: KIND_ORDER.iter().position(|kind| *kind == dialog.kind),
            note: "",
        }
    };
    render_radio_field(
        frame,
        field_area(1),
        &kind_field,
        focused == DialogField::Kind,
    );

    if dialog.linear_available {
        let identifiers: Vec<String> = dialog
            .linear_issues
            .iter()
            .map(|issue| issue.identifier.clone())
            .collect();
        render_tag_field(
            frame,
            field_area(1),
            "Linear:",
            None,
            &identifiers,
            focused == DialogField::Linear,
        );
    }

    // Takes the PR row's place: orchestrators have projects instead of PRs.
    if dialog.linear_available && dialog.kind.links_linear_projects() {
        let names: Vec<String> = dialog
            .linear_projects
            .iter()
            .map(|project| project.name.clone())
            .collect();
        render_tag_field(
            frame,
            field_area(1),
            "Projects:",
            None,
            &names,
            focused == DialogField::LinearProject,
        );
    }

    if dialog.github_available && dialog.kind != IssueKind::Orchestrator {
        let numbers: Vec<String> = dialog
            .github_prs
            .iter()
            .map(|pr| format!("#{}", pr.number))
            .collect();
        render_tag_field(
            frame,
            field_area(1),
            "GitHub:",
            dialog.github_stack.map(|number| format!("Stack #{number}")),
            &numbers,
            focused == DialogField::GithubPr,
        );
    }

    // Resume markers come from the live issue, not a dialog-open snapshot:
    // background launch results and external merges can change the sessions
    // map while the dialog is up.
    let no_sessions = BTreeMap::new();
    let sessions = dialog
        .editing_issue_id
        .as_deref()
        .and_then(|id| {
            let lower = id.to_lowercase();
            app.active_project()
                .issues
                .iter()
                .find(|issue| issue.id.to_lowercase() == lower)
        })
        .map_or(&no_sessions, |issue| &issue.sessions);

    if dialog.kind.is_agentic() {
        if !dialog.available_agents.is_empty() {
            let agents = RadioField {
                label: "Agent:",
                options: dialog
                    .available_agents
                    .iter()
                    .map(|agent| {
                        // ↺ = this agent has a session to resume.
                        if dialog.shows_session(*agent, sessions) {
                            format!("{agent} \u{21ba}")
                        } else {
                            agent.to_string()
                        }
                    })
                    .collect(),
                selected: dialog
                    .available_agents
                    .iter()
                    .position(|agent| *agent == dialog.agent_kind),
                note: "",
            };
            render_radio_field(frame, field_area(1), &agents, focused == DialogField::Agent);
        }

        let mut modes = vec![AgentMode::Plan, AgentMode::Build];
        if crate::external::agent::supports_yolo(dialog.agent_kind) {
            modes.push(AgentMode::Yolo);
        }
        let mode_field = RadioField {
            label: "Mode:",
            options: modes.iter().map(|mode| mode.to_string()).collect(),
            selected: modes.iter().position(|mode| *mode == dialog.agent_mode),
            note: "",
        };
        render_radio_field(
            frame,
            field_area(1),
            &mode_field,
            focused == DialogField::Mode,
        );
    }

    let title_rows = if inner.height < ROOMY_HEIGHT {
        1
    } else {
        TITLE_ROWS
    };
    render_text_field(
        frame,
        field_area(title_rows),
        "Title:",
        &dialog.title,
        focused == DialogField::Title,
    );

    let prompt_label = if dialog.kind == IssueKind::NonAgentic {
        "Notes:"
    } else {
        "Prompt:"
    };
    let is_prompt_focused = focused == DialogField::Prompt;
    let prompt_rows = inner
        .height
        .saturating_sub(next_row + 2)
        .clamp(1, PROMPT_VISIBLE_LINES);
    let prompt_area = Rect::new(
        inner.x + 1,
        inner.y + next_row,
        inner.width - 2,
        prompt_rows,
    );
    let prompt_text_area = render_text_field(
        frame,
        prompt_area,
        prompt_label,
        &dialog.prompt,
        is_prompt_focused,
    );
    render_scrollbar(frame, &dialog.prompt, prompt_text_area);

    let footer_y = inner.y + inner.height - 2;
    let on_external_field = matches!(
        focused,
        DialogField::Linear | DialogField::LinearProject | DialogField::GithubPr
    );
    let submit_hint = if dialog.is_editing() || dialog.kind == IssueKind::NonAgentic {
        "save"
    } else {
        "start"
    };

    // The app footer is hidden behind the dialog, so warnings raised from
    // here (e.g. nothing to attach) take the hint row until they expire.
    let footer =
        if let Some((message, kind @ (MessageKind::Warning | MessageKind::Error))) = &app.message {
            let color = if *kind == MessageKind::Error {
                Color::Red
            } else {
                Color::Yellow
            };
            Line::from(Span::styled(message.as_str(), Style::default().fg(color)))
        } else {
            let mut hints = Vec::new();
            if on_external_field {
                hints.extend([("Space", "attach"), ("Bksp", "detach")]);
            } else if is_prompt_focused {
                hints.extend([("Tab", "next"), ("Ctrl+e", "editor")]);
            } else {
                hints.push(("Enter", "next"));
            }
            if focused == DialogField::Agent && dialog.shows_session(dialog.agent_kind, sessions) {
                hints.push(("Bksp", "new session"));
            }
            hints.extend([("Ctrl+S", submit_hint), ("Esc", "cancel")]);
            styles::key_hints(&hints)
        };
    let footer_area = Rect::new(inner.x + 1, footer_y, inner.width - 2, 1);
    frame.render_widget(Paragraph::new(footer), footer_area);
}

fn kind_label(kind: IssueKind) -> String {
    let label = match kind {
        IssueKind::Agentic => "Agentic",
        IssueKind::Orchestrator => "Orchestrator",
        IssueKind::NonAgentic => "Todo",
        IssueKind::Cloud => "Cloud",
    };
    label.to_string()
}

fn field_label(label: &str, focused: bool) -> Span<'static> {
    let style = if focused {
        styles::accent_bold()
    } else {
        styles::dim_style()
    };
    Span::styled(
        format!("{label:<width$}", width = LABEL_WIDTH as usize),
        style,
    )
}

/// A multi-line text field: the label, then the editor in the rest of
/// `area`. Unfocused it shows the text dimmed without a cursor. Returns the
/// area the text takes.
fn render_text_field(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    text: &TextArea,
    focused: bool,
) -> Rect {
    frame.render_widget(
        Paragraph::new(field_label(label, focused)),
        Rect { height: 1, ..area },
    );
    let text_area = Rect {
        x: area.x + LABEL_WIDTH,
        width: area.width.saturating_sub(LABEL_WIDTH),
        ..area
    };
    if focused {
        frame.render_widget(text, text_area);
    } else {
        let lines: Vec<Line> = text.lines().iter().map(Line::raw).collect();
        frame.render_widget(
            Paragraph::new(lines)
                .style(styles::dim_style())
                .wrap(Wrap { trim: false }),
            text_area,
        );
    }
    text_area
}

fn render_scrollbar(frame: &mut Frame, text: &TextArea, area: Rect) {
    if area.is_empty() {
        return;
    }
    let content = text.lines().len().max(area.height as usize);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .thumb_style(Style::default().fg(styles::ACCENT))
        .track_style(styles::dim_style());
    let mut state = ScrollbarState::new(content).position(text.cursor().0);
    frame.render_stateful_widget(scrollbar, area, &mut state);
}

/// A labelled row of radio buttons: `[● chosen]  [○ other]`, with an
/// optional dim `note` after them.
struct RadioField<'a> {
    label: &'a str,
    options: Vec<String>,
    selected: Option<usize>,
    note: &'a str,
}

fn render_radio_field(frame: &mut Frame, area: Rect, field: &RadioField, focused: bool) {
    let mut spans = vec![field_label(field.label, focused)];
    for (index, option) in field.options.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let (indicator, style) = if field.selected == Some(index) {
            ("\u{25cf}", styles::accent_bold())
        } else {
            ("\u{25cb}", styles::dim_style())
        };
        spans.push(Span::styled(format!("[{indicator} {option}]"), style));
    }
    if !field.note.is_empty() {
        spans.push(Span::styled(
            format!("  {}", field.note),
            styles::dim_style(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// A labelled row of comma-separated tags that collapses the overflow into
/// `+N`, after an optional `lead` tag that is always shown. A dash stands in
/// when there is nothing to show.
fn render_tag_field(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    lead: Option<String>,
    tags: &[String],
    focused: bool,
) {
    let mut spans = vec![field_label(label, focused)];
    if lead.is_none() && tags.is_empty() {
        spans.push(Span::styled("\u{2014}", styles::dim_style()));
    }
    if let Some(lead) = lead {
        spans.push(Span::styled(format!("{lead}  "), styles::accent_bold()));
    }

    let available = area.width as usize;
    let mut used: usize = spans.iter().map(Span::width).sum();
    for (index, tag) in tags.iter().enumerate() {
        let separator = if index > 0 { ", " } else { "" };
        let tag = Span::styled(tag.clone(), styles::accent_bold());
        let hidden_after = tags.len() - index - 1;
        let counter_width = if hidden_after > 0 {
            format!("+{hidden_after}").len()
        } else {
            0
        };
        if index > 0 && used + separator.len() + tag.width() + counter_width > available {
            spans.push(Span::styled(
                format!("+{}", tags.len() - index),
                styles::dim_style(),
            ));
            break;
        }
        used += separator.len() + tag.width();
        spans.push(Span::styled(separator, styles::dim_style()));
        spans.push(tag);
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::DialogState;
    use crate::config::AppState;
    use crate::test_support::{test_config, test_issue_titled};
    use crate::types::{AgentKind, Column, LinkedGithubPr};

    fn row_of(width: u16, draw: impl FnOnce(&mut Frame, Rect)) -> String {
        let row = crate::ui::test_screen(width, 1, |frame| draw(frame, frame.area())).remove(0);
        row.trim_end().to_string()
    }

    fn tags(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn radio_field_marks_the_selected_option() {
        let field = RadioField {
            label: "Mode:",
            options: tags(&["plan", "build", "yolo"]),
            selected: Some(1),
            note: "",
        };
        let row = row_of(60, |frame, area| {
            render_radio_field(frame, area, &field, false)
        });
        assert_eq!(
            row,
            "Mode:     [\u{25cb} plan]  [\u{25cf} build]  [\u{25cb} yolo]"
        );
    }

    #[test]
    fn radio_field_shows_its_note() {
        let field = RadioField {
            label: "Kind:",
            options: tags(&["Cloud"]),
            selected: Some(0),
            note: "locked",
        };
        let row = row_of(60, |frame, area| {
            render_radio_field(frame, area, &field, true)
        });
        assert_eq!(row, "Kind:     [\u{25cf} Cloud]  locked");
    }

    #[test]
    fn tag_field_shows_a_dash_when_empty() {
        let row = row_of(40, |frame, area| {
            render_tag_field(frame, area, "Linear:", None, &[], false)
        });
        assert_eq!(row, "Linear:   \u{2014}");
    }

    #[test]
    fn tag_field_collapses_what_does_not_fit() {
        let all = tags(&["ENG-1", "ENG-2", "ENG-3", "ENG-4"]);
        let wide = row_of(60, |frame, area| {
            render_tag_field(frame, area, "Linear:", None, &all, false)
        });
        assert_eq!(wide, "Linear:   ENG-1, ENG-2, ENG-3, ENG-4");

        let narrow = row_of(26, |frame, area| {
            render_tag_field(frame, area, "Linear:", None, &all, false)
        });
        assert_eq!(narrow, "Linear:   ENG-1, ENG-2+2");
    }

    #[test]
    fn tag_field_counts_the_lead_tag_against_the_width() {
        let numbers = tags(&["#11", "#12", "#13"]);
        let lead = || Some("Stack #7".to_string());
        let row = row_of(30, |frame, area| {
            render_tag_field(frame, area, "GitHub:", lead(), &numbers, false)
        });
        assert_eq!(row, "GitHub:   Stack #7  #11, #12+1");

        let only_stack = row_of(30, |frame, area| {
            render_tag_field(frame, area, "GitHub:", lead(), &[], false)
        });
        assert_eq!(only_stack, "GitHub:   Stack #7");
    }

    #[test]
    fn tag_field_keeps_room_for_the_whole_overflow_count() {
        let all = tags(&["ENG-1", "ENG-2", "ENG-3"]);
        // `ENG-1, ENG-2` fits in 22 columns, but `+1` would not fit after it.
        let row = row_of(23, |frame, area| {
            render_tag_field(frame, area, "Linear:", None, &all, false)
        });
        assert_eq!(row, "Linear:   ENG-1+2");
    }

    #[test]
    fn prompt_stays_above_the_footer_in_a_short_terminal() {
        let mut dialog = DialogState::new(
            AgentKind::Claude,
            AgentMode::Build,
            vec![AgentKind::Claude, AgentKind::Codex],
            true,
            true,
        );
        dialog.focused = DialogField::Prompt;
        let app = app_with_dialog(dialog);
        let rows = crate::ui::test_screen(100, 18, |frame| render_dialog(frame, &app));
        let prompt = row_with(&rows, "Prompt:");
        let footer = row_with(&rows, "Ctrl+S:start");
        assert!(prompt < footer, "{}", rows.join("\n"));
        let bottom_border = rows
            .iter()
            .rposition(|row| row.contains('\u{2514}'))
            .unwrap();
        assert!(
            rows[bottom_border].trim_end().ends_with("\u{2500}\u{2518}"),
            "the prompt scrollbar ran over the border:\n{}",
            rows.join("\n")
        );
    }

    fn dialog_screen(app: &App) -> Vec<String> {
        crate::ui::test_screen(100, 40, |frame| render_dialog(frame, app))
    }

    fn app_with_dialog(dialog: DialogState) -> App {
        let mut app = App::new(test_config(), AppState::default());
        app.dialog = Some(dialog);
        app
    }

    fn row_with(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{}", rows.join("\n")))
    }

    #[test]
    fn prompt_stays_put_as_the_title_grows() {
        let mut dialog = DialogState::new(
            AgentKind::Claude,
            AgentMode::Build,
            vec![AgentKind::Claude],
            false,
            false,
        );
        let short = dialog_screen(&app_with_dialog(dialog));

        dialog = DialogState::new(
            AgentKind::Claude,
            AgentMode::Build,
            vec![AgentKind::Claude],
            false,
            false,
        );
        dialog.title.insert_str("long title ".repeat(30));
        let long = dialog_screen(&app_with_dialog(dialog));

        assert_eq!(row_with(&short, "Prompt:"), row_with(&long, "Prompt:"));
        assert_eq!(
            row_with(&long, "Prompt:"),
            row_with(&long, "Title:") + TITLE_ROWS as usize + 1
        );
    }

    #[test]
    fn edit_dialog_shows_the_issue_fields() {
        let mut issue = test_issue_titled("bork-1", "Existing title", Column::Todo);
        issue.prompt = Some("Do the thing".into());
        issue.github_pr_links = vec![LinkedGithubPr {
            number: 42,
            imported: false,
            import_source: None,
        }];
        let dialog = DialogState::from_issue(&issue, vec![AgentKind::Claude], true, true);
        let screen = dialog_screen(&app_with_dialog(dialog)).join("\n");

        assert!(screen.contains(" Edit Issue "), "{screen}");
        assert!(screen.contains("Kind:     [\u{25cf} Agentic]"), "{screen}");
        assert!(screen.contains("Linear:   \u{2014}"), "{screen}");
        assert!(screen.contains("GitHub:   #42"), "{screen}");
        assert!(screen.contains("Title:    Existing title"), "{screen}");
        assert!(screen.contains("Prompt:   Do the thing"), "{screen}");
        assert!(
            screen.contains("Enter:next  Ctrl+S:save  Esc:cancel"),
            "{screen}"
        );
    }
}
