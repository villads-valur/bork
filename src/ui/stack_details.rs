use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, Project};
use crate::text::count_of;
use crate::types::{GithubStackPullRequest, PrState};
use crate::ui::{card, status_bar, styles};

pub fn render(frame: &mut Frame, app: &App) {
    let Some(details) = &app.stack_details else {
        return;
    };
    let Some(project) = app.find_project(&details.project_id) else {
        return;
    };
    let Some(issue) = project
        .issues
        .iter()
        .find(|issue| issue.id == details.issue_id)
    else {
        return;
    };
    let is_stack = issue.github_stack.is_some();
    if is_stack && (project.live.gh_missing || project.live.stacks_unsupported) {
        return;
    }
    let size = frame.area();
    let width = size.width.saturating_sub(4).min(100);
    let height = size.height.saturating_sub(4).min(24);
    if width < 10 || height < 5 {
        return;
    }
    let title = match issue.github_stack {
        Some(number) => format!("Stack #{number} · {}", issue.id),
        None => format!("PRs · {}", issue.id),
    };
    let inner = styles::popup(frame, &title, width, height);
    let footer_area = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);

    let refresh_error = project
        .live
        .github_error
        .as_ref()
        .map(|error| format!("Refresh failed: {error} · showing last known data"));
    if !is_stack {
        let members = project.linked_pr_members(issue);
        let summary = refresh_error.unwrap_or_else(|| {
            format!(
                "{} · CI: {}",
                count_of(members.len(), "PR"),
                project.member_checks(&members).label()
            )
        });
        render_members(
            frame,
            app,
            project,
            details.selected,
            inner,
            &summary,
            &members,
        );
        return;
    }
    let Some(stack) = project.attached_stack(issue) else {
        let loading = project.live.github_loading();
        let hints: &[(&str, &str)] = if loading {
            &[("Esc", "close")]
        } else {
            frame.render_widget(
                Paragraph::new(format!(
                    "Stack {} · {}",
                    project.live.missing_github_status(),
                    project.live.github_error.as_deref().unwrap_or("")
                )),
                inner,
            );
            &[("P", "refresh"), ("Esc", "close")]
        };
        let fetching = loading && project.live.github_fetching();
        let hint_area = status_bar::footer_with_spinner(frame, app, footer_area, fetching);
        frame.render_widget(Paragraph::new(styles::key_hints(hints)), hint_area);
        return;
    };
    let summary = if let Some(error) = refresh_error {
        error
    } else if project.live.stacks_available {
        format!(
            "{} · base {} · CI: {}",
            count_of(stack.pull_requests.len(), "PR"),
            stack.base_ref,
            project.stack_checks(stack).label()
        )
    } else {
        "Showing last known members · P refresh".to_string()
    };
    render_members(
        frame,
        app,
        project,
        details.selected,
        inner,
        &summary,
        &project.detail_members(issue),
    );
}

fn render_members(
    frame: &mut Frame,
    app: &App,
    project: &Project,
    selected: usize,
    inner: Rect,
    summary: &str,
    members: &[GithubStackPullRequest],
) {
    let missing_statuses = members
        .iter()
        .filter(|pr| pr.state == PrState::Open && project.pr_by_number(pr.number).is_none())
        .count();
    let loading =
        project.live.github_fetching() && (missing_statuses > 0 || project.live.pr_refreshing);
    frame.render_widget(
        Paragraph::new(styles::truncate(summary, inner.width as usize)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    let visible = inner.height.saturating_sub(3) as usize;
    let offset = selected
        .min(members.len().saturating_sub(1))
        .saturating_sub(visible.saturating_sub(1));
    for (row, member) in members.iter().skip(offset).take(visible).enumerate() {
        let pr = project.pr_by_number(member.number);
        let mut status_spans = if member.state != PrState::Open {
            vec![Span::styled(
                format!(" {}", member.state),
                styles::dim_style(),
            )]
        } else if pr.is_none() && project.live.github_loading() {
            Vec::new()
        } else {
            pr.map(card::pr_spans).unwrap_or_else(|| {
                vec![Span::styled(
                    format!(" {}", project.live.missing_github_status()),
                    styles::dim_style(),
                )]
            })
        };
        if project.review_pending_for(member.number) {
            status_spans.push(Span::styled(
                " · your review",
                Style::default().fg(styles::ACCENT),
            ));
        }
        let pointer = if offset + row == selected { "▸" } else { " " };
        let prefix = format!("{pointer}{:>2} #{} ", offset + row + 1, member.number);
        let title = pr
            .map(|pr| pr.title.as_str())
            .unwrap_or(&member.head_branch);
        let budget = (inner.width as usize).saturating_sub(
            prefix.chars().count() + status_spans.iter().map(Span::width).sum::<usize>() + 2,
        );
        let mut spans = vec![
            Span::styled(prefix, styles::dim_style()),
            Span::raw(styles::truncate(title, budget)),
        ];
        spans.extend(status_spans);
        let line = Line::from(spans);
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(inner.x, inner.y + row as u16 + 2, inner.width, 1),
        );
    }
    let footer = if let Some((message, _)) = &app.message {
        Line::styled(message.clone(), styles::dim_style())
    } else {
        let mut hints = styles::key_hints(&[
            ("j/k", "move"),
            ("o", "open"),
            ("O", "open all"),
            ("R", "review all"),
            ("P", "refresh"),
            ("Esc", "close"),
        ]);
        hints.push_span(Span::styled(
            format!(
                "  {}/{}",
                (offset + visible).min(members.len()),
                members.len()
            ),
            styles::dim_style(),
        ));
        hints
    };
    let footer_area = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);
    let content_area = status_bar::footer_with_spinner(frame, app, footer_area, loading);
    frame.render_widget(Paragraph::new(footer), content_area);
}
