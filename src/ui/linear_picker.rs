use std::collections::HashSet;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::Frame;

use crate::app::{App, GithubPickerEntry, ImportSource, LinearPickerContext, MessageKind, Project};
use crate::external::linear::{LinearIssue, LinearProject};
use crate::types::PrState;
use crate::ui::picker::{self, Picker};
use crate::ui::styles;

pub fn render_import_picker(frame: &mut Frame, app: &App) {
    let Some(state) = &app.linear_picker else {
        return;
    };
    let project = app.active_project();
    let attach = app.linear_picker_context == LinearPickerContext::Attach;
    let width = picker::row_width(frame.area());

    let (title, rows, empty_message) = match app.picker_tab {
        ImportSource::Linear => (
            if attach {
                "Attach Linear Issues"
            } else {
                "Import Linear Issue"
            },
            linear_rows(app, project, &app.filtered_linear_issues(), width),
            if project.live.linear_issues.is_empty() {
                "No issues loaded"
            } else {
                "No matching issues"
            },
        ),
        ImportSource::LinearProject => (
            if attach {
                "Attach Linear Projects"
            } else {
                "Import Linear Project"
            },
            linear_project_rows(app, project, &app.filtered_linear_projects(), width),
            if project.live.linear_projects.is_empty() {
                "No projects loaded"
            } else {
                "No matching projects"
            },
        ),
        ImportSource::GitHub => (
            if attach {
                "Attach GitHub PRs"
            } else {
                "Import GitHub PR"
            },
            github_rows(app, project, &app.filtered_github_prs(), width),
            if project.live.pr_statuses.is_empty() {
                "No PRs loaded"
            } else {
                "No matching PRs"
            },
        ),
    };

    let on_github = app.picker_tab == ImportSource::GitHub;
    let notice = if !on_github || project.live.gh_missing {
        ""
    } else if let Some((message, MessageKind::Warning | MessageKind::Error)) = &app.message {
        message.as_str()
    } else {
        project.live.github_error.as_deref().unwrap_or("")
    };

    let tabs = app.picker_tabs();
    let stacks_available = project.live.stacks_available && !project.live.gh_missing;
    picker::render(
        frame,
        app,
        Picker {
            title,
            tabs: (tabs.len() > 1).then(|| tab_bar(&tabs, app.picker_tab)),
            search: &state.search,
            rows,
            selected: state.selected,
            empty_message,
            notice,
            hints: &picker_hints(app.picker_tab, attach, stacks_available),
            optional_hint: Some(("Ctrl+r", "refresh")),
            loading: on_github && project.live.github_fetching(),
        },
    );
}

fn picker_hints(
    source: ImportSource,
    attach: bool,
    stacks_available: bool,
) -> Vec<(&'static str, &'static str)> {
    let mut hints = vec![("Enter", if attach { "toggle" } else { "import" })];
    if source == ImportSource::GitHub && stacks_available {
        hints.push(("Ctrl+s", "stack"));
    }
    hints.push(("Esc", "close"));
    hints
}

fn tab_bar(tabs: &[ImportSource], active: ImportSource) -> Line<'static> {
    let active_style = styles::accent_bold();
    let bracket_style = Style::default().fg(styles::ACCENT);
    let inactive_style = styles::dim_style();

    let mut spans = Vec::new();
    for (index, tab) in tabs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        if *tab == active {
            spans.push(Span::styled("[", bracket_style));
            spans.push(Span::styled(tab.label(), active_style));
            spans.push(Span::styled("]", bracket_style));
        } else {
            spans.push(Span::styled(tab.label(), inactive_style));
        }
    }
    Line::from(spans)
}

/// Marker in a row's first column: picked in the open dialog, already on the
/// board, or the row's own `otherwise`.
fn marker(picked: bool, on_board: bool, otherwise: &'static str) -> &'static str {
    if picked {
        "\u{25cf}"
    } else if on_board {
        "\u{2713}"
    } else {
        otherwise
    }
}

fn title_style(dimmed: bool) -> Style {
    if dimmed {
        styles::dim_style()
    } else {
        Style::default().fg(styles::TEXT)
    }
}

fn linear_rows<'a>(
    app: &App,
    project: &Project,
    issues: &[&'a LinearIssue],
    width: usize,
) -> Vec<Line<'a>> {
    let on_board: HashSet<&str> = project
        .issues
        .iter()
        .flat_map(|issue| issue.linear_links.iter().map(|link| link.id.as_str()))
        .collect();
    let picked: HashSet<&str> = picked_in_dialog(app, |dialog| {
        dialog.linear_issues.iter().map(|issue| issue.id.as_str())
    });

    issues
        .iter()
        .map(|issue| {
            let is_on_board = on_board.contains(issue.id.as_str());
            let is_picked = picked.contains(issue.id.as_str());
            let priority = match issue.priority {
                1 => "!!!",
                2 => "!!",
                3 => "!",
                _ => "",
            };
            let lead_style = if is_picked || is_on_board {
                Style::default().fg(styles::ACCENT)
            } else {
                Style::default().fg(Color::Yellow)
            };
            let lead = Span::styled(
                format!("{:<4}", marker(is_picked, is_on_board, priority)),
                lead_style,
            );
            let identifier = Span::styled(format!("{} ", issue.identifier), styles::dim_style());
            let state = if is_on_board {
                " \u{25cf} on board".to_string()
            } else {
                format!(" \u{25cf} {}", issue.state_name)
            };
            let state = Span::styled(state, styles::dim_style());
            let budget = picker::remaining_width(width, &[&lead, &identifier, &state]);
            Line::from(vec![
                lead,
                identifier,
                Span::styled(
                    styles::truncate(&issue.title, budget),
                    title_style(is_on_board),
                ),
                state,
            ])
        })
        .collect()
}

fn linear_project_rows<'a>(
    app: &App,
    project: &Project,
    projects: &[&'a LinearProject],
    width: usize,
) -> Vec<Line<'a>> {
    let on_board: HashSet<&str> = project
        .issues
        .iter()
        .flat_map(|issue| issue.linear_projects.iter().map(|p| p.id.as_str()))
        .collect();
    let picked: HashSet<&str> = picked_in_dialog(app, |dialog| {
        dialog.linear_projects.iter().map(|p| p.id.as_str())
    });
    let attach = app.linear_picker_context == LinearPickerContext::Attach;

    projects
        .iter()
        .map(|linear_project| {
            let is_on_board = on_board.contains(linear_project.id.as_str());
            let is_picked = picked.contains(linear_project.id.as_str());
            let lead = Span::styled(
                format!("{:<2}", marker(is_picked, is_on_board, "")),
                Style::default().fg(styles::ACCENT),
            );
            let state = if is_on_board {
                " \u{25cf} on board".to_string()
            } else {
                format!(" \u{25cf} {}", linear_project.status_name)
            };
            let state = Span::styled(state, styles::dim_style());
            let budget = picker::remaining_width(width, &[&lead, &state]);
            Line::from(vec![
                lead,
                Span::styled(
                    styles::truncate(&linear_project.name, budget),
                    title_style(is_on_board && !attach),
                ),
                state,
            ])
        })
        .collect()
}

fn github_rows<'a>(
    app: &App,
    project: &'a Project,
    prs: &[GithubPickerEntry<'a>],
    width: usize,
) -> Vec<Line<'a>> {
    let live = &project.live;
    let on_board: HashSet<u32> = project
        .issues
        .iter()
        .flat_map(|issue| issue.pr_numbers())
        .collect();
    let picked: HashSet<u32> =
        picked_in_dialog(app, |dialog| dialog.github_prs.iter().map(|pr| pr.number));
    // Stacks already taken: the dialog's own when attaching, any card's
    // when importing.
    let attached_stacks: HashSet<u32> = if app.linear_picker_context == LinearPickerContext::Attach
    {
        app.dialog
            .iter()
            .filter_map(|dialog| dialog.github_stack)
            .collect()
    } else {
        project
            .issues
            .iter()
            .filter_map(|issue| issue.github_stack)
            .collect()
    };

    prs.iter()
        .map(|pr| {
            let is_on_board = on_board.contains(&pr.number);
            let is_picked = picked.contains(&pr.number);
            let draft = if pr.status.is_some_and(|status| status.is_draft) {
                "\u{25cb}"
            } else {
                ""
            };
            let lead_style = if is_picked || is_on_board {
                Style::default().fg(styles::ACCENT)
            } else {
                Style::default()
            };
            let lead = Span::styled(
                format!("{:<2}", marker(is_picked, is_on_board, draft)),
                lead_style,
            );
            let number = Span::styled(format!("#{} ", pr.number), styles::dim_style());
            let author = Span::styled(
                pr.status
                    .map(|status| format!(" @{}", status.author))
                    .unwrap_or_default(),
                styles::dim_style(),
            );
            let stack = project
                .stack_for_pr(pr.number)
                .filter(|_| live.stacks_available)
                .map(|stack| {
                    let label = if attached_stacks.contains(&stack.number) {
                        "attached"
                    } else {
                        "stack"
                    };
                    format!(
                        " {label} #{} · {} PRs",
                        stack.number,
                        stack.pull_requests.len()
                    )
                })
                .unwrap_or_default();
            let stack = Span::styled(stack, Style::default().fg(styles::ACCENT));
            let state = if is_on_board {
                " \u{25cf} on board"
            } else {
                match pr.status.map(|status| status.state) {
                    Some(PrState::Merged) => " \u{25cf} merged",
                    Some(PrState::Closed) => " \u{25cf} closed",
                    _ => "",
                }
            };
            let state = Span::styled(state, styles::dim_style());

            let title = if live.gh_missing || (pr.status.is_none() && live.github_loading()) {
                ""
            } else if pr.status.is_none() {
                live.missing_github_status()
            } else {
                pr.title()
            };
            let budget = picker::remaining_width(width, &[&lead, &number, &author, &stack, &state]);
            Line::from(vec![
                lead,
                number,
                Span::styled(styles::truncate(title, budget), title_style(is_on_board)),
                author,
                stack,
                state,
            ])
        })
        .collect()
}

/// Ids already picked in the dialog this picker attaches to. Empty when
/// importing: there is no dialog selection to mark then.
fn picked_in_dialog<'a, T, I>(
    app: &'a App,
    ids: impl Fn(&'a crate::app::DialogState) -> I,
) -> HashSet<T>
where
    T: std::hash::Hash + Eq,
    I: Iterator<Item = T>,
{
    if app.linear_picker_context != LinearPickerContext::Attach {
        return HashSet::new();
    }
    app.dialog.iter().flat_map(ids).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_shortcut_is_only_offered_on_github_when_stacks_are_available() {
        let keys = |source, stacks| -> Vec<&str> {
            picker_hints(source, true, stacks)
                .iter()
                .map(|(key, _)| *key)
                .collect()
        };
        assert_eq!(keys(ImportSource::GitHub, true), ["Enter", "Ctrl+s", "Esc"]);
        assert_eq!(keys(ImportSource::GitHub, false), ["Enter", "Esc"]);
        assert_eq!(keys(ImportSource::Linear, true), ["Enter", "Esc"]);
    }

    #[test]
    fn enter_toggles_when_attaching_and_imports_otherwise() {
        assert_eq!(
            picker_hints(ImportSource::Linear, true, false)[0],
            ("Enter", "toggle")
        );
        assert_eq!(
            picker_hints(ImportSource::Linear, false, false)[0],
            ("Enter", "import")
        );
    }
}
