use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::app::CardSize;
use crate::attention::Attention;
use crate::text::count_of;
use crate::types::{
    AgentStatus, Issue, IssueKind, PrState, PrStatus, ReportOutcome, WorktreeStatus,
};
use crate::ui::card_facts::{AgentReport, CardFacts, CardPr, CardPrs};
use crate::ui::styles;

pub const CARD_HEIGHT: u16 = 7;
pub const CARD_HEIGHT_MEDIUM: u16 = 6;
/// Columns the session mark and the agent symbol take before the status
/// label: "▶ ◈ ".
const STATUS_LABEL_INDENT: usize = 4;

pub struct CardContext<'a> {
    pub issue: &'a Issue,
    pub selected: bool,
    pub marked: bool,
    pub session_alive: bool,
    pub agent_status: AgentStatus,
    pub activity: Option<&'a str>,
    pub git_status: Option<&'a WorktreeStatus>,
    pub ports: Option<&'a Vec<u16>>,
    pub search_query: &'a str,
    /// What the card shows, gathered from the project by the board.
    pub facts: CardFacts<'a>,
}

pub fn render_card(frame: &mut Frame, ctx: &CardContext, area: Rect, card_size: CardSize) {
    if area.width < 10 || area.height < 3 {
        return;
    }

    let border_style = styles::card_border_style(
        ctx.selected,
        ctx.marked,
        ctx.issue.kind == IssueKind::Orchestrator,
    );
    let title_style = styles::card_title_style(ctx.selected);

    let id_text = if ctx.marked {
        format!(" [x] {} ", ctx.issue.id)
    } else {
        format!(" {} ", ctx.issue.id)
    };
    let (type_label, type_style) = kind_badge(ctx.issue).unwrap_or(("", title_style));
    let id_text = styles::truncate(
        &id_text,
        (area.width as usize).saturating_sub(Span::raw(type_label).width() + 3),
    );
    let mut title = highlight_spans(&id_text, ctx.search_query, title_style);
    if !type_label.is_empty() {
        title.push(Span::styled(type_label, type_style));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Line::from(title));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let CardFacts {
        review_request,
        attention,
        need: _,
        // Drawn by `agent_line`, which the August card shares.
        agent: _,
        prs,
        missing_pr_status,
        comments,
        pruned,
        roll_up,
    } = &ctx.facts;
    let max_width = inner.width as usize;
    let title_text = styles::truncate(&ctx.issue.title, max_width);
    let title_line = Line::from(highlight_spans(&title_text, ctx.search_query, title_style));

    let compact = card_size == CardSize::Medium;
    let pr_row_limit = if compact {
        1
    } else {
        inner.height.saturating_sub(3) as usize
    };
    let mut lines = vec![
        title_line,
        format_status_line(ctx, *review_request, *attention, max_width),
    ];
    if inner.height > 2 {
        lines.extend(
            format_pr_rows(prs, *missing_pr_status, max_width, compact)
                .into_iter()
                .take(pr_row_limit),
        );
    }
    // What the agent asks goes under the status when a row is free. A card
    // tall enough for the bottom line keeps its last row for it.
    let rows_above_bottom = inner.height as usize - usize::from(inner.height > 3);
    if lines.len() < rows_above_bottom {
        if let Some(detail) = agent_detail_line(ctx, STATUS_LABEL_INDENT, max_width) {
            lines.insert(2, detail);
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);

    if inner.height > 3 {
        let bottom_area = Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1);
        frame.render_widget(
            Paragraph::new(format_bottom_line(
                ctx,
                *comments,
                pruned.as_deref(),
                *roll_up,
                max_width,
            )),
            bottom_area,
        );
    }
}

/// The badge after a card's heading that names its kind, or `None` for a
/// plain agent card.
pub(crate) fn kind_badge(issue: &Issue) -> Option<(&'static str, Style)> {
    match issue.kind {
        IssueKind::Orchestrator => Some(("· orch ", styles::orchestrator_badge_style())),
        IssueKind::NonAgentic => Some(("· todo ", styles::dim_style())),
        IssueKind::Agentic => None,
    }
}

/// Splits `text` into spans, highlighting the first case-insensitive match of
/// `query` with the search highlight style. Non-matching portions use `base_style`.
pub fn highlight_spans(text: &str, query: &str, base_style: Style) -> Vec<Span<'static>> {
    if query.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let text_lower = text.to_lowercase();
    let query_lower = query.to_lowercase();

    let Some(start) = text_lower.find(&query_lower) else {
        return vec![Span::styled(text.to_string(), base_style)];
    };

    let end = start + query_lower.len();
    let highlight_style = styles::search_highlight_style();

    let mut spans = Vec::with_capacity(3);
    if start > 0 {
        spans.push(Span::styled(text[..start].to_string(), base_style));
    }
    spans.push(Span::styled(text[start..end].to_string(), highlight_style));
    if end < text.len() {
        spans.push(Span::styled(text[end..].to_string(), base_style));
    }
    spans
}

pub(crate) fn link_badge(issue: &Issue) -> Option<Span<'static>> {
    if !issue.has_links() {
        return None;
    }
    Some(Span::styled(
        format!("\u{221e}{}", issue.linked_issues.len()),
        Style::default().fg(Color::Cyan),
    ))
}

pub(crate) fn roll_up_spans(hidden: usize, need_you: usize, room: usize) -> Vec<Span<'static>> {
    let styled = |count: String, attention: String| {
        let mut spans = vec![Span::styled(count, Style::default().fg(Color::Cyan))];
        if need_you > 0 {
            spans.push(Span::styled(
                attention,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        spans
    };
    let in_words = styled(
        format!("\u{25b8} {hidden} hidden"),
        format!(", {need_you} need you"),
    );
    if in_words.iter().map(Span::width).sum::<usize>() <= room {
        return in_words;
    }
    styled(format!("\u{25b8}{hidden}"), format!(" !{need_you}"))
}

fn format_status_line(
    ctx: &CardContext,
    review_request: bool,
    attention: Option<Attention>,
    max_width: usize,
) -> Line<'static> {
    if ctx.issue.kind == IssueKind::NonAgentic {
        return Line::from(attention_spans(attention));
    }

    let session_indicator = if ctx.session_alive { "▶" } else { " " };
    let session_style = if ctx.session_alive {
        styles::session_alive_style()
    } else {
        styles::dim_style()
    };

    let mut trailing = Vec::new();
    if review_request {
        trailing.push(Span::raw(" "));
        trailing.push(Span::styled("review", Style::default().fg(Color::Yellow)));
    }
    trailing.extend(attention_spans(attention));
    let git_spans = format_git_status(ctx.git_status);
    if !git_spans.is_empty() {
        trailing.push(Span::raw(" "));
        trailing.extend(git_spans);
    }

    let agent = agent_line(ctx);
    let mut spans = vec![
        Span::styled(session_indicator, session_style),
        Span::raw(" "),
        Span::styled(agent.symbol, Style::default().fg(agent.symbol_color)),
        Span::raw(" "),
    ];
    let used = spans
        .iter()
        .chain(&trailing)
        .map(Span::width)
        .sum::<usize>();
    spans.push(Span::styled(
        styles::truncate(&agent.label, max_width.saturating_sub(used)),
        agent.label_style,
    ));
    spans.extend(trailing);

    Line::from(spans)
}

/// What a card says about its agent: a short status and, when the agent
/// asks something, the text for the row below it.
pub(crate) struct AgentLine<'a> {
    pub symbol: &'static str,
    pub symbol_color: Color,
    pub label: String,
    pub label_style: Style,
    pub detail: Option<&'a str>,
}

pub(crate) fn agent_line<'a>(ctx: &CardContext<'a>) -> AgentLine<'a> {
    let AgentReport {
        prompt,
        unread_reply,
        quiet_for,
        report,
        report_age,
    } = ctx.facts.agent;
    let status_color = styles::agent_status_color(&ctx.agent_status);
    let waiting = |label: String, detail: Option<&'a str>| AgentLine {
        symbol: ctx.agent_status.symbol(),
        symbol_color: status_color,
        label,
        label_style: Style::default()
            .fg(status_color)
            .add_modifier(Modifier::BOLD),
        detail,
    };
    let tool = ctx.activity.unwrap_or_default();

    match ctx.agent_status {
        AgentStatus::WaitingInput => return waiting("question".to_string(), prompt),
        AgentStatus::WaitingApproval => return waiting("approve plan".to_string(), prompt),
        AgentStatus::WaitingPermission => {
            // The hook records "Bash: rm -rf build": the tool goes in the
            // status and what it acts on below.
            let subject = prompt
                .and_then(|prompt| prompt.strip_prefix(tool))
                .and_then(|rest| rest.strip_prefix(": "));
            let label = if tool.is_empty() || tool == "permission" {
                "approve".to_string()
            } else {
                format!("approve {tool}")
            };
            return waiting(label, subject);
        }
        _ => {}
    }

    // A question at the end of the turn came after "done", so it goes first.
    let asked = unread_reply.is_some_and(|reply| reply.question.is_some());
    if let Some(report) = report {
        let label = match report_age {
            Some(age) => format!("{} {}", report.outcome, humanize_age(age)),
            None => report.outcome.to_string(),
        };
        let detail = Some(report.text.as_str());
        if report.outcome == ReportOutcome::Blocked {
            let color = styles::agent_status_color(&AgentStatus::WaitingInput);
            return AgentLine {
                symbol: AgentStatus::WaitingInput.symbol(),
                symbol_color: color,
                label,
                label_style: Style::default().fg(color).add_modifier(Modifier::BOLD),
                detail,
            };
        }
        if !asked {
            let unread = unread_reply.is_some();
            return AgentLine {
                symbol: if unread {
                    styles::UNREAD_SYMBOL
                } else {
                    ctx.agent_status.symbol()
                },
                symbol_color: if unread { styles::UNREAD } else { status_color },
                label,
                label_style: Style::default().fg(styles::TEXT),
                detail,
            };
        }
    }

    if let Some(reply) = unread_reply {
        let verb = if reply.question.is_some() {
            "asked"
        } else {
            "replied"
        };
        let label = match reply.age_secs {
            Some(age) => format!("{verb} {}", humanize_age(age)),
            None => verb.to_string(),
        };
        return AgentLine {
            symbol: styles::UNREAD_SYMBOL,
            symbol_color: styles::UNREAD,
            label,
            label_style: Style::default().fg(styles::TEXT),
            detail: reply.question,
        };
    }

    if let Some(quiet) = quiet_for {
        return AgentLine {
            symbol: AgentStatus::Busy.symbol(),
            symbol_color: status_color,
            label: format!("busy \u{b7} quiet {}", crate::ops::format_age(quiet)),
            label_style: styles::dim_style(),
            detail: None,
        };
    }

    let label = match ctx.activity {
        Some(activity) if !activity.is_empty() && ctx.agent_status == AgentStatus::Busy => {
            activity.to_string()
        }
        _ => ctx.agent_status.to_string(),
    };
    AgentLine {
        symbol: ctx.agent_status.symbol(),
        symbol_color: status_color,
        label,
        label_style: styles::dim_style(),
        detail: None,
    }
}

/// What the agent asks, as the row under a status that starts `indent`
/// columns in. `None` on a todo card, which has no agent.
pub(crate) fn agent_detail_line(
    ctx: &CardContext,
    indent: usize,
    max_width: usize,
) -> Option<Line<'static>> {
    if ctx.issue.kind == IssueKind::NonAgentic {
        return None;
    }
    let detail = agent_line(ctx).detail?;
    Some(Line::from(vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(
            styles::truncate(detail, max_width.saturating_sub(indent)),
            styles::dim_style(),
        ),
    ]))
}

fn attention_spans(attention: Option<Attention>) -> Vec<Span<'static>> {
    let Some((badge, color)) = attention.and_then(styles::attention_badge) else {
        return Vec::new();
    };
    vec![
        Span::raw(" "),
        Span::styled(
            badge,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]
}

pub(crate) fn comments_badge(count: u32) -> Option<Span<'static>> {
    if count == 0 {
        return None;
    }
    Some(Span::styled(
        format!("\u{270e}{count}"),
        Style::default().fg(Color::Yellow),
    ))
}

fn format_bottom_line(
    ctx: &CardContext,
    comments: u32,
    pruned: Option<&str>,
    roll_up: Option<(usize, usize)>,
    max_width: usize,
) -> Line<'static> {
    let issue = ctx.issue;
    let mut right = Vec::new();
    if let Some(text) = pruned {
        right.push(text.to_string());
    }
    if ctx.ports.is_some_and(|ports| !ports.is_empty()) {
        right.push("🔌".to_string());
    }
    // Drop secondary indicators first when the footer gets narrow.
    while right.len() > 1 && Span::raw(right.join(" ")).width() + 10 > max_width {
        right.remove(0);
    }
    let right = Span::styled(right.join(" "), styles::dim_style());
    let left_budget = max_width.saturating_sub(right.width() + 2);
    let mut left = vec![Span::raw("  ")];
    if let Some(badge) = link_badge(issue) {
        left.push(badge);
        left.push(Span::raw(" "));
    }
    if let Some((hidden, need_you)) = roll_up {
        let used = left.iter().map(Span::width).sum::<usize>();
        left.extend(roll_up_spans(
            hidden,
            need_you,
            left_budget.saturating_sub(used),
        ));
        left.push(Span::raw(" "));
    }
    // Comments arrive after the first poll, so they go after the Linear IDs to
    // avoid shifting them. Their width is reserved so the IDs truncate first.
    let comments = comments_badge(comments);
    let comments_width = comments.as_ref().map_or(0, |badge| badge.width() + 1);
    let used = left.iter().map(Span::width).sum::<usize>() + comments_width;
    if issue.has_linear() && left_budget > used + 2 {
        let identifiers = issue.linear_identifiers().join(", ");
        left.push(Span::styled(
            styles::truncate(&format!("◈ {identifiers}"), left_budget - used),
            Style::default().fg(Color::Blue),
        ));
        left.push(Span::raw(" "));
    }
    let used = left.iter().map(Span::width).sum::<usize>() + comments_width;
    if !issue.linear_projects.is_empty() && left_budget > used + 2 {
        let names: Vec<&str> = issue
            .linear_projects
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        left.push(Span::styled(
            styles::truncate(&format!("▤ {}", names.join(", ")), left_budget - used),
            Style::default().fg(Color::Blue),
        ));
        left.push(Span::raw(" "));
    }
    if let Some(badge) = comments {
        left.push(badge);
    }
    let used = left.iter().map(Span::width).sum::<usize>();
    if right.width() > 0 && used + right.width() < max_width {
        left.push(Span::raw(" ".repeat(max_width - used - right.width() - 1)));
        left.push(right);
        left.push(Span::raw(" "));
    }
    Line::from(left)
}

/// "pruned 3d ago" indicator. Only shown when the issue has been pruned and
/// no new worktree has been attached since.
pub(crate) fn pruned_indicator_text(issue: &Issue) -> Option<String> {
    if issue.worktree.is_some() {
        return None;
    }
    let pruned_at = issue.pruned_at?;
    let now = crate::clock::unix_now();
    Some(format!(
        "pruned {}",
        humanize_age(now.saturating_sub(pruned_at))
    ))
}

pub(crate) fn humanize_age(secs: u64) -> String {
    if secs < 60 {
        return "just now".to_string();
    }
    if secs < 3600 {
        return format!("{}m ago", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}h ago", secs / 3600);
    }
    if secs < 30 * 86_400 {
        return format!("{}d ago", secs / 86_400);
    }
    format!("{}mo ago", secs / (30 * 86_400))
}

fn format_git_status(status: Option<&WorktreeStatus>) -> Vec<Span<'static>> {
    let Some(status) = status else {
        return Vec::new();
    };

    if status.is_clean() {
        return Vec::new();
    }

    let mut spans = Vec::new();

    if status.staged > 0 {
        spans.push(Span::styled(
            format!("+{}", status.staged),
            Style::default().fg(Color::Green),
        ));
    }

    if status.staged > 0 && status.unstaged > 0 {
        spans.push(Span::styled("/", styles::dim_style()));
    }

    if status.unstaged > 0 {
        spans.push(Span::styled(
            format!("-{}", status.unstaged),
            Style::default().fg(Color::Yellow),
        ));
    }

    spans
}

fn format_pr_rows(
    prs: &CardPrs,
    missing_pr_status: Option<&str>,
    width: usize,
    compact: bool,
) -> Vec<Line<'static>> {
    let (stack, members, members_known, checks) = match prs {
        CardPrs::None => return Vec::new(),
        CardPrs::StackPending { number } => {
            let Some(missing) = missing_pr_status else {
                return vec![Line::styled(
                    format!("  Stack #{number}"),
                    styles::dim_style(),
                )];
            };
            return vec![Line::styled(
                styles::truncate(&format!("  Stack #{number} · {missing}"), width),
                styles::dim_style(),
            )];
        }
        CardPrs::Linked(linked) => {
            return format_linked_pr_rows(linked, missing_pr_status, width, compact)
        }
        CardPrs::Stack {
            stack,
            members,
            members_known,
            checks,
        } => (*stack, members, *members_known, checks),
    };
    let count = stack.pull_requests.len();
    if !compact && count <= 2 && count > 0 && members_known {
        return members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let connector = if count == 1 {
                    "─"
                } else if index == 0 {
                    "┌"
                } else {
                    "└"
                };
                let mut spans = vec![
                    Span::styled(format!("  {connector} "), Style::default().fg(Color::Cyan)),
                    Span::styled(format!("#{}", member.number), styles::dim_style()),
                ];
                if member.state != PrState::Open {
                    let (label, color) = styles::pr_state_style(&member.state);
                    spans.push(Span::styled(
                        format!(" {label}"),
                        Style::default().fg(color),
                    ));
                } else if let Some(pr) = member.status {
                    spans.extend(pr_spans(pr));
                } else if let Some(missing) = missing_pr_status {
                    spans.push(Span::styled(format!(" {missing}"), styles::dim_style()));
                }
                Line::from(spans)
            })
            .collect();
    }
    let mut header = vec![Span::styled(
        format!("  {count} PRs"),
        Style::default().fg(Color::Cyan),
    )];
    let mut status = Vec::new();
    if !members_known {
        let Some(missing) = missing_pr_status else {
            return vec![Line::from(header)];
        };
        status.push(Span::styled(missing.to_string(), styles::dim_style()));
    } else {
        let states = [
            (checks.failed, "✗", "failed", Color::Red),
            (checks.pending, "◌", "pending", Color::Yellow),
            (checks.unknown, "?", "unknown", styles::DIM),
            (checks.passed, "✓", "passed", Color::Green),
        ];
        let single_state = states.iter().filter(|(count, ..)| *count > 0).count() == 1;
        for (count, symbol, label, color) in states {
            if count > 0 {
                let text = if single_state {
                    format!("{symbol} {count} {label}")
                } else {
                    format!("{symbol} {count}")
                };
                status.push(Span::styled(text, Style::default().fg(color)));
            }
        }
        if status.is_empty() {
            let merged = stack
                .pull_requests
                .iter()
                .filter(|pr| pr.state == PrState::Merged)
                .count();
            status.push(Span::styled(
                format!("{merged} merged · {} closed", count - merged),
                styles::dim_style(),
            ));
        }
    }
    for (index, span) in status.iter().enumerate() {
        let used = header.iter().map(Span::width).sum::<usize>();
        let remaining = if index + 1 < status.len() { 2 } else { 0 };
        if used + 3 + span.width() + remaining > width {
            if used + 2 <= width {
                header.push(Span::styled(" …", styles::dim_style()));
            }
            break;
        }
        header.push(Span::styled(" · ", styles::dim_style()));
        header.push(span.clone());
    }
    vec![Line::from(header)]
}

fn format_linked_pr_rows(
    linked: &[CardPr],
    missing_pr_status: Option<&str>,
    width: usize,
    compact: bool,
) -> Vec<Line<'static>> {
    let limit = if compact { 1 } else { 2 };
    linked
        .iter()
        .take(limit)
        .enumerate()
        .map(|(index, linked_pr)| {
            let suffix = if index + 1 == limit && linked.len() > limit {
                format!("  +{}", count_of(linked.len() - limit, "PR"))
            } else {
                String::new()
            };
            let mut spans = vec![Span::styled(
                format!("  #{}", linked_pr.number),
                styles::dim_style(),
            )];
            let mut status = linked_pr.status.map(pr_spans).unwrap_or_else(|| {
                missing_pr_status
                    .map(|missing| Span::styled(format!(" {missing}"), styles::dim_style()))
                    .into_iter()
                    .collect()
            });
            if let Some(pr) = linked_pr
                .status
                .filter(|pr| !pr.is_draft && pr.state != PrState::Merged)
            {
                status.push(Span::styled(
                    format!(" +{}", pr.additions),
                    Style::default().fg(Color::Green),
                ));
                status.push(Span::styled(
                    format!("/-{}", pr.deletions),
                    Style::default().fg(Color::Red),
                ));
            }
            while !status.is_empty()
                && spans.iter().map(Span::width).sum::<usize>()
                    + status.iter().map(Span::width).sum::<usize>()
                    + suffix.len()
                    > width
            {
                status.pop();
            }
            spans.extend(status);
            spans.push(Span::styled(suffix, Style::default().fg(Color::Cyan)));
            Line::from(spans)
        })
        .collect()
}

pub(crate) fn pr_spans(pr: &PrStatus) -> Vec<Span<'static>> {
    if pr.state != PrState::Open {
        let (label, color) = styles::pr_state_style(&pr.state);
        return vec![Span::styled(
            format!(" {label}"),
            Style::default().fg(color),
        )];
    }
    let mut spans = Vec::new();
    let (checks, checks_color) = styles::checks_icon(pr.checks);
    let (review, review_color) = styles::review_icon(pr.review);
    spans.push(Span::styled(
        format!(" {checks}"),
        Style::default().fg(checks_color),
    ));
    spans.push(Span::styled(
        format!(" {review}"),
        Style::default().fg(review_color),
    ));
    if pr.is_draft {
        spans.push(Span::styled(" draft", styles::dim_style()));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn roll_up_text(hidden: usize, need_you: usize, room: usize) -> String {
        roll_up_spans(hidden, need_you, room)
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn roll_up_badge_spells_out_the_counts_when_there_is_room() {
        assert_eq!(roll_up_text(5, 2, 40), "▸ 5 hidden, 2 need you");
        assert_eq!(roll_up_text(5, 0, 40), "▸ 5 hidden");
    }

    #[test]
    fn roll_up_badge_shortens_on_a_narrow_card() {
        assert_eq!(roll_up_text(5, 2, 21), "▸5 !2");
        assert_eq!(roll_up_text(5, 0, 9), "▸5");
    }

    /// The card of bork-1 as `check` sees it.
    fn with_card<T>(app: &crate::app::App, check: impl FnOnce(&CardContext) -> T) -> T {
        let project = app.project();
        let issue = &project.issues[0];
        check(&CardContext {
            issue,
            selected: false,
            marked: false,
            session_alive: true,
            agent_status: project.resolved_agent_status(issue),
            activity: project.resolved_activity(issue),
            git_status: None,
            ports: None,
            search_query: "",
            facts: CardFacts::gather(project, issue, None),
        })
    }

    /// The status line of bork-1's card, `width` columns wide.
    fn status_line(app: &crate::app::App, width: usize) -> String {
        with_card(app, |ctx| {
            let facts = &ctx.facts;
            let line = format_status_line(ctx, facts.review_request, facts.attention, width);
            assert!(line.width() <= width, "{line:?} overflows {width}");
            line.spans.iter().map(|s| s.content.as_ref()).collect()
        })
    }

    /// The rows inside bork-1's card, drawn `width` by `height` with its
    /// border.
    fn card_rows(app: &crate::app::App, width: u16, height: u16) -> Vec<String> {
        let rows = with_card(app, |ctx| {
            crate::ui::test_screen(width, height, |frame| {
                render_card(frame, ctx, frame.area(), CardSize::Full)
            })
        });
        let inside = |row: &String| {
            let cells: Vec<char> = row.chars().collect();
            let text: String = cells[1..cells.len() - 1].iter().collect();
            text.trim_end().to_string()
        };
        rows[1..rows.len() - 1].iter().map(inside).collect()
    }

    fn app_with_status(info: crate::types::AgentStatusInfo) -> crate::app::App {
        use crate::test_support::{test_app, test_issue};
        let mut app = test_app(vec![test_issue("bork-1", crate::types::Column::InProgress)]);
        let live = &mut app.project_mut().live;
        live.active_sessions.insert("bork-bork-1".to_string());
        live.agent_statuses.insert("bork-bork-1".to_string(), info);
        app
    }

    fn app_asking(question: &str) -> crate::app::App {
        app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::WaitingInput,
            activity: Some("AskUserQuestion".to_string()),
            prompt: Some(question.to_string()),
            ..Default::default()
        })
    }

    /// bork-1's session was last looked at `at` seconds since the epoch.
    fn seen_at(app: &mut crate::app::App, at: u64) {
        let seen = std::collections::HashMap::from([("bork-bork-1".to_string(), at)]);
        app.project_mut().apply_sessions_seen(&seen);
    }

    #[test]
    fn a_waiting_card_says_question_and_shows_it_on_the_row_below() {
        let app = app_asking("Which colour do you prefer, red or blue?");

        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ◈ question");
        assert_eq!(rows[2], "    Which colour do you prefer, red or blue?");
    }

    #[test]
    fn a_card_without_a_free_row_keeps_only_the_status() {
        let app = app_asking("Which colour do you prefer, red or blue?");

        let rows = card_rows(&app, 50, 4);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], "▶ ◈ question");
    }

    #[test]
    fn a_permission_prompt_names_the_tool_and_shows_the_command_below() {
        let app = app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::WaitingPermission,
            activity: Some("Bash".to_string()),
            prompt: Some("Bash: rm -rf build".to_string()),
            ..Default::default()
        });

        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ◈ approve Bash");
        assert_eq!(rows[2], "    rm -rf build");
    }

    #[test]
    fn an_unread_question_shows_asked_with_its_age_until_the_session_is_seen() {
        let mut app = app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::Idle,
            reply: Some("Should I open a PR?".to_string()),
            replied_at: Some(100_000),
            ..Default::default()
        });
        app.project_mut().live.polled_at = 100 + 12 * 60;

        seen_at(&mut app, 50);
        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ◉ asked 12m ago");
        assert_eq!(rows[2], "    Should I open a PR?");

        seen_at(&mut app, 150);
        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ○ idle");
        assert_eq!(rows[2], "");
    }

    #[test]
    fn a_report_shows_its_outcome_and_text_but_not_over_a_later_question() {
        use crate::types::{IssueReport, ReportOutcome};
        let mut app = app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::Idle,
            replied_at: Some(100_000),
            ..Default::default()
        });
        app.project_mut().live.polled_at = 99 + 12 * 60;
        let mut report = IssueReport {
            outcome: ReportOutcome::Done,
            text: "PR is open".into(),
            at: 99_000,
        };
        app.project_mut().issues[0].report = Some(report.clone());
        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ○ done 12m ago");
        assert_eq!(rows[2], "    PR is open");

        seen_at(&mut app, 50);
        assert_eq!(card_rows(&app, 50, 6)[1], "▶ ◉ done 12m ago");

        let live = &mut app.project_mut().live;
        let info = live.agent_statuses.get_mut("bork-bork-1").unwrap();
        info.reply = Some("Shall I merge?".into());
        assert_eq!(card_rows(&app, 50, 6)[2], "    Shall I merge?");

        report.outcome = ReportOutcome::Blocked;
        app.project_mut().issues[0].report = Some(report);
        assert_eq!(card_rows(&app, 50, 6)[1], "▶ ◈ blocked 12m ago");
    }

    #[test]
    fn an_unread_reply_without_a_question_shows_no_text() {
        let mut app = app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::Idle,
            replied_at: Some(100_000),
            ..Default::default()
        });
        app.project_mut().live.polled_at = 100 + 12 * 60;
        seen_at(&mut app, 50);

        let rows = card_rows(&app, 50, 6);
        assert_eq!(rows[1], "▶ ◉ replied 12m ago");
        assert_eq!(rows[2], "");
    }

    #[test]
    fn a_busy_agent_gone_quiet_stays_busy_with_how_long() {
        let mut app = app_with_status(crate::types::AgentStatusInfo {
            status: AgentStatus::Busy,
            activity: Some("Bash".to_string()),
            updated_at: 100_000,
            ..Default::default()
        });
        let live = &mut app.project_mut().live;
        live.session_created.insert("bork-bork-1".to_string(), 10);
        live.polled_at = 100 + 2 * 3600;

        assert_eq!(status_line(&app, 60), "▶ ● busy · quiet 2h");
    }

    #[test]
    fn a_live_session_that_never_reported_shows_no_status() {
        let mut app = app_with_status(Default::default());
        let live = &mut app.project_mut().live;
        live.agent_statuses.clear();
        live.session_created.insert("bork-bork-1".to_string(), 10);

        assert_eq!(status_line(&app, 60), "▶ ○ no status");
    }

    #[test]
    fn humanize_age_seconds() {
        assert_eq!(humanize_age(0), "just now");
        assert_eq!(humanize_age(30), "just now");
    }

    #[test]
    fn humanize_age_minutes() {
        assert_eq!(humanize_age(60), "1m ago");
        assert_eq!(humanize_age(3599), "59m ago");
    }

    #[test]
    fn humanize_age_hours() {
        assert_eq!(humanize_age(3600), "1h ago");
        assert_eq!(humanize_age(86_399), "23h ago");
    }

    #[test]
    fn humanize_age_days() {
        assert_eq!(humanize_age(86_400), "1d ago");
        assert_eq!(humanize_age(7 * 86_400), "7d ago");
    }

    #[test]
    fn humanize_age_months() {
        assert_eq!(humanize_age(30 * 86_400), "1mo ago");
        assert_eq!(humanize_age(90 * 86_400), "3mo ago");
    }

    fn issue_for_prune_indicator(worktree: Option<&str>, pruned_at: Option<u64>) -> Issue {
        Issue {
            worktree: worktree.map(String::from),
            pruned_at,
            ..crate::test_support::test_issue("bork-1", crate::types::Column::Done)
        }
    }

    #[test]
    fn pruned_indicator_none_when_worktree_still_attached() {
        let issue = issue_for_prune_indicator(Some("wt"), Some(1_700_000_000));
        assert!(pruned_indicator_text(&issue).is_none());
    }

    #[test]
    fn pruned_indicator_none_when_never_pruned() {
        let issue = issue_for_prune_indicator(None, None);
        assert!(pruned_indicator_text(&issue).is_none());
    }

    #[test]
    fn pruned_indicator_set_when_pruned_and_detached() {
        let issue = issue_for_prune_indicator(None, Some(0));
        let text = pruned_indicator_text(&issue).expect("expected pruned indicator");
        assert!(text.starts_with("pruned "));
    }

    #[test]
    fn highlight_spans_no_query_returns_single_span() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix login bug", "", base);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "Fix login bug");
    }

    #[test]
    fn highlight_spans_no_match_returns_single_span() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix login bug", "zzz", base);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "Fix login bug");
    }

    #[test]
    fn highlight_spans_match_at_start() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix login bug", "fix", base);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "Fix");
        assert_eq!(spans[0].style, styles::search_highlight_style());
        assert_eq!(spans[1].content, " login bug");
        assert_eq!(spans[1].style, base);
    }

    #[test]
    fn highlight_spans_match_at_end() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix login bug", "bug", base);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "Fix login ");
        assert_eq!(spans[0].style, base);
        assert_eq!(spans[1].content, "bug");
        assert_eq!(spans[1].style, styles::search_highlight_style());
    }

    #[test]
    fn highlight_spans_match_in_middle() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix login bug", "log", base);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "Fix ");
        assert_eq!(spans[1].content, "log");
        assert_eq!(spans[1].style, styles::search_highlight_style());
        assert_eq!(spans[2].content, "in bug");
    }

    #[test]
    fn highlight_spans_case_insensitive() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("FIX Login", "fix", base);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "FIX");
        assert_eq!(spans[0].style, styles::search_highlight_style());
    }

    #[test]
    fn highlight_spans_full_match() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix", "fix", base);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "Fix");
        assert_eq!(spans[0].style, styles::search_highlight_style());
    }

    #[test]
    fn highlight_spans_first_occurrence_only() {
        let base = Style::default().fg(Color::White);
        let spans = highlight_spans("Fix the fix", "fix", base);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "Fix");
        assert_eq!(spans[0].style, styles::search_highlight_style());
        assert_eq!(spans[1].content, " the fix");
        assert_eq!(spans[1].style, base);
    }
}
