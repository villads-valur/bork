//! The August theme's card: as tall as what it has to say, with the PR summary
//! and counts in its bottom border and a coloured bar on its left edge when it
//! needs you.

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use ratatui::Frame;

use crate::app::CardSize;
use crate::attention::Attention;
use crate::types::{AgentStatus, Issue, IssueKind, MergeQueueState, PrState};
use crate::ui::card::{
    comments_badge, highlight_spans, kind_badge, link_badge, roll_up_spans, CardContext,
};
use crate::ui::card_facts::{CardFacts, CardPr, CardPrs, Need, PrProblem, PrProgress, PrTally};
use crate::ui::styles;

/// Rows a card spends on its frame.
const FRAME_ROWS: u16 = 2;

/// Least room a Linear chip is shown in, cut as needed.
const MIN_CHIP_WIDTH: usize = 3;

/// A card is as tall as what it has to say: its title, plus a status row,
/// PR problem rows and a chip row only when there is something to put there.
pub fn card_height(ctx: &CardContext, card_size: CardSize) -> u16 {
    let facts = &ctx.facts;
    let has_status = status_spans(ctx, facts.review_request, facts.attention).is_some();
    let problem_rows = pr_view(&facts.prs, facts.missing_pr_status, usize::MAX, card_size)
        .problems
        .len() as u16;
    FRAME_ROWS + 1 + u16::from(has_status) + problem_rows + u16::from(has_footer_chips(ctx))
}

pub fn render_card(frame: &mut Frame, ctx: &CardContext, area: Rect, card_size: CardSize) {
    if area.width < 10 || area.height < 3 {
        return;
    }
    let CardFacts {
        review_request,
        attention,
        need,
        prs,
        missing_pr_status,
        comments,
        pruned,
        roll_up,
        // Drawn by `status_spans`, which `card_height` shares.
        agent_prompt: _,
        unread_reply: _,
        busy_stale: _,
    } = &ctx.facts;

    let orchestrator = ctx.issue.kind == IssueKind::Orchestrator;
    let border_style = if ctx.selected || ctx.marked || orchestrator {
        styles::card_border_style(ctx.selected, ctx.marked, orchestrator)
    } else {
        // Faint, so titles and status outweigh the frames around them.
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::DIM)
    };
    let title_style = styles::card_title_style(ctx.selected);

    let (heading, board_id) = card_heading(ctx.issue);
    let marked = if ctx.marked { "[x] " } else { "" };
    let heading = format!(" {marked}{heading} ");
    // A running session is marked before the id, so a card whose agent sits
    // idle still reads as open without spending a row on it.
    let session_mark = ctx
        .session_alive
        .then(|| Span::styled(" \u{25b6}", styles::session_alive_style()));
    let mark_width = session_mark.as_ref().map_or(0, Span::width);
    let (type_label, type_style) = kind_badge(ctx.issue).unwrap_or(("", title_style));
    let heading_room =
        (area.width as usize).saturating_sub(Span::raw(type_label).width() + mark_width + 3);
    // The board id follows a ticket only while both fit; the ticket is cut
    // last.
    let board_id = board_id
        .map(|id| format!("{id} "))
        .filter(|id| Span::raw(&heading).width() + Span::raw(id).width() <= heading_room);
    let heading = styles::truncate(&heading, heading_room);
    // The cursor's heading is drawn in reverse video so the selected card is
    // found at a glance, without a background colour the ANSI 16 palette
    // can't pick safely for both light and dark terminals.
    let heading_style = if ctx.selected {
        title_style.add_modifier(Modifier::REVERSED)
    } else {
        title_style
    };
    let mut title: Vec<Span<'static>> = session_mark.into_iter().collect();
    title.extend(highlight_spans(&heading, ctx.search_query, heading_style));
    if let Some(board_id) = board_id {
        title.extend(highlight_spans(
            &board_id,
            ctx.search_query,
            styles::dim_style(),
        ));
    }
    if !type_label.is_empty() {
        title.push(Span::styled(type_label, type_style));
    }
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .padding(Padding::horizontal(1))
        .title(Line::from(title));
    // Corners and a blank on each side of every border label.
    let border_room = (area.width as usize).saturating_sub(4);
    let right = bottom_indicators(ctx, *comments, pruned.as_deref(), *roll_up, border_room);
    let right_width: usize = right.iter().map(Span::width).sum();
    let left_room = border_room.saturating_sub(right_width + usize::from(right_width > 0));
    let summary = pr_view(prs, *missing_pr_status, left_room, card_size).summary;
    if !summary.is_empty() {
        block = block.title_bottom(Line::from(styles::padded(summary)));
    }
    if !right.is_empty() {
        block = block.title_bottom(Line::from(styles::padded(right)).right_aligned());
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if let Some(color) = need.map(need_color) {
        paint_needs_you_bar(frame, area, color);
    }

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let max_width = inner.width as usize;
    let title_text = styles::truncate(&ctx.issue.title, max_width);
    let mut lines = vec![Line::from(highlight_spans(
        &title_text,
        ctx.search_query,
        title_style.add_modifier(Modifier::BOLD),
    ))];
    if let Some(status) = status_spans(ctx, *review_request, *attention) {
        lines.push(Line::from(styles::fit_spans(status, max_width)));
    }
    lines.extend(pr_view(prs, *missing_pr_status, max_width, card_size).problems);
    if has_footer_chips(ctx) {
        lines.push(Line::from(footer_chips(ctx, max_width)));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The card's border label: its Linear ticket when it has one, since that is
/// the id used everywhere else, then the board id to show dimmed after it;
/// just the board id otherwise.
fn card_heading(issue: &Issue) -> (String, Option<&str>) {
    match issue.linear_identifiers().split_first() {
        Some((first, [])) => (first.to_string(), Some(&issue.id)),
        Some((first, rest)) => (format!("{first} +{}", rest.len()), Some(&issue.id)),
        None => (issue.id.clone(), None),
    }
}

/// The card's left edge becomes a solid bar in the colour of what it needs
/// from you, so those cards stand out from across the board.
fn paint_needs_you_bar(frame: &mut Frame, area: Rect, color: Color) {
    let buffer = frame.buffer_mut();
    for y in area.top()..area.bottom() {
        buffer[(area.x, y)]
            .set_symbol("\u{258c}")
            .set_style(Style::default().fg(color));
    }
}

fn need_color(need: Need) -> Color {
    match need {
        Need::Broken => Color::Red,
        Need::Ready => Color::Green,
        Need::Waiting => Color::Yellow,
    }
}

/// What the agent is doing and what the card asks of you, or `None` when
/// there is no news: a stopped or idle agent and a quiet PR say nothing.
fn status_spans(
    ctx: &CardContext,
    review_request: bool,
    attention: Option<Attention>,
) -> Option<Vec<Span<'static>>> {
    let mut spans = Vec::new();
    if ctx.issue.kind != IssueKind::NonAgentic && ctx.agent_status == AgentStatus::Busy {
        let label = ctx
            .activity
            .filter(|activity| !activity.is_empty())
            .unwrap_or("working");
        spans.push(Span::styled(
            ctx.agent_status.symbol(),
            Style::default().fg(styles::agent_status_color(&ctx.agent_status)),
        ));
        spans.push(Span::styled(format!(" {label}"), styles::dim_style()));
    } else if ctx.facts.busy_stale {
        spans.push(Span::styled(
            ctx.agent_status.symbol(),
            Style::default().fg(styles::agent_status_color(&ctx.agent_status)),
        ));
        spans.push(Span::styled(" busy?", styles::dim_style()));
    } else if let Some(reply) = ctx.facts.unread_reply {
        spans.push(Span::styled(
            styles::UNREAD_SYMBOL,
            Style::default().fg(styles::UNREAD),
        ));
        spans.push(Span::styled(
            format!(" {reply}"),
            Style::default().fg(styles::TEXT),
        ));
    }
    if review_request {
        push_separated(
            &mut spans,
            Span::styled("review", Style::default().fg(Color::Yellow)),
        );
    }
    if let Some(attention) = attention.filter(|attention| !shown_with_the_prs(*attention)) {
        let (badge, color) = styles::attention_badge(attention);
        push_separated(
            &mut spans,
            Span::styled(
                badge,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
        );
    }
    // What a waiting agent asks goes last, so a narrow card cuts the
    // question and never the badge.
    if let Some(prompt) = ctx.facts.agent_prompt {
        push_separated(
            &mut spans,
            Span::styled(prompt.to_string(), Style::default().fg(styles::TEXT)),
        );
    }
    (!spans.is_empty()).then_some(spans)
}

fn push_separated(spans: &mut Vec<Span<'static>>, span: Span<'static>) {
    if !spans.is_empty() {
        spans.push(Span::styled(" · ", styles::dim_style()));
    }
    spans.push(span);
}

/// PR states the bottom border and the PR problem rows already spell out.
fn shown_with_the_prs(attention: Attention) -> bool {
    matches!(
        attention,
        Attention::ChecksFailing
            | Attention::ChangesRequested
            | Attention::ChecksAndChanges
            | Attention::NeedsRebase
            | Attention::Queue(MergeQueueState::Failed)
    )
}

fn has_footer_chips(ctx: &CardContext) -> bool {
    ctx.issue.linear_identifiers().len() > 1 || !ctx.issue.linear_projects.is_empty()
}

/// The chip row: Linear tickets past the one in the heading, and Linear
/// projects, cut to `room`.
fn footer_chips(ctx: &CardContext, room: usize) -> Vec<Span<'static>> {
    let issue = ctx.issue;
    let mut chips = Vec::new();
    let tickets = issue.linear_identifiers();
    let extra_tickets = tickets.get(1..).unwrap_or_default();
    if !extra_tickets.is_empty() {
        push_chip(&mut chips, format!("◈ {}", extra_tickets.join(", ")), room);
    }
    if !issue.linear_projects.is_empty() {
        let names: Vec<&str> = issue
            .linear_projects
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        push_chip(&mut chips, format!("▤ {}", names.join(", ")), room);
    }
    chips
}

/// Append a chip cut to the columns left of `room`, or nothing when too few
/// are left. Chip text can be free text (project names), so it is cut by
/// terminal width.
fn push_chip(chips: &mut Vec<Span<'static>>, text: String, room: usize) {
    let used = chips.iter().map(Span::width).sum::<usize>();
    let Some(available) = room
        .checked_sub(used)
        .filter(|available| *available >= MIN_CHIP_WIDTH)
    else {
        return;
    };
    chips.push(Span::styled(
        styles::truncate(&text, available),
        Style::default().fg(Color::Blue),
    ));
    chips.push(Span::raw(" "));
}

/// The bottom border's right end: the link, roll-up and comment counts, then
/// uncommitted changes, open ports and a pruned worktree. The counts always
/// stay; the rest drop, in that order, when the card is narrow, so a pruned
/// worktree is the last to go.
fn bottom_indicators(
    ctx: &CardContext,
    comments: u32,
    pruned: Option<&str>,
    roll_up: Option<(usize, usize)>,
    room: usize,
) -> Vec<Span<'static>> {
    let issue = ctx.issue;
    let mut indicators = Vec::new();
    if let Some(changes) = ctx
        .git_status
        .map(|status| status.staged + status.unstaged)
        .filter(|changes| *changes > 0)
    {
        indicators.push(format!("{changes} uncommitted"));
    }
    if ctx.ports.is_some_and(|ports| !ports.is_empty()) {
        indicators.push("🔌".to_string());
    }
    if let Some(text) = pruned {
        indicators.push(text.to_string());
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    if let Some(badge) = link_badge(issue) {
        spans.extend([badge, Span::raw(" ")]);
    }
    if let Some((hidden, need_you)) = roll_up {
        spans.extend(roll_up_spans(hidden, need_you, room / 2));
        spans.push(Span::raw(" "));
    }
    if let Some(badge) = comments_badge(comments) {
        spans.extend([badge, Span::raw(" ")]);
    }
    let badges_width: usize = spans.iter().map(Span::width).sum();
    // Leave the PR summary at least half the border.
    while !indicators.is_empty()
        && badges_width + Span::raw(indicators.join(" ")).width() + 2 > room / 2
    {
        indicators.remove(0);
    }
    if indicators.is_empty() {
        spans.pop();
    } else {
        spans.push(Span::styled(indicators.join(" "), styles::dim_style()));
    }
    spans
}

/// A card's PRs: a one-line summary for the bottom border, and a row for each
/// PR with a problem when the card holds more than one.
#[derive(Default)]
struct PrView {
    summary: Vec<Span<'static>>,
    problems: Vec<Line<'static>>,
}

/// Most PR problem rows a card shows; the rest are counted in the summary.
fn max_problem_rows(card_size: CardSize) -> usize {
    match card_size {
        CardSize::Full => 2,
        CardSize::Medium => 1,
    }
}

fn pr_view(
    prs: &CardPrs,
    missing_pr_status: Option<&str>,
    width: usize,
    card_size: CardSize,
) -> PrView {
    let missing = |prefix: &str| {
        missing_pr_status
            .map(|missing| Span::styled(format!("{prefix}{missing}"), styles::dim_style()))
    };
    match prs {
        CardPrs::None => PrView::default(),
        CardPrs::StackPending { number } => {
            let mut summary = vec![Span::styled(
                format!("Stack #{number}"),
                styles::dim_style(),
            )];
            summary.extend(missing(" · "));
            PrView {
                summary: styles::fit_spans(summary, width),
                problems: Vec::new(),
            }
        }
        CardPrs::Stack {
            stack,
            members,
            members_known,
            checks: _,
        } => {
            let label = format!("{} PRs", stack.pull_requests.len());
            let mut view = members_view(members, label, width, card_size);
            if !members_known {
                view.summary.extend(missing(" · "));
                view.summary = styles::fit_spans(view.summary, width);
            }
            view
        }
        CardPrs::Linked(linked) => match linked.as_slice() {
            [single] => single_pr_view(single, missing_pr_status, width),
            linked => {
                let label = format!("{} PRs", linked.len());
                members_view(linked, label, width, card_size)
            }
        },
    }
}

/// One PR, all in the border: its number, what's off with it (or its
/// progress when nothing is) and its diff size.
fn single_pr_view(linked: &CardPr, missing_pr_status: Option<&str>, width: usize) -> PrView {
    let mut summary = vec![Span::styled(
        format!("#{}", linked.number),
        styles::dim_style(),
    )];
    match linked.status {
        None => summary.extend(
            missing_pr_status
                .map(|missing| Span::styled(format!(" · {missing}"), styles::dim_style())),
        ),
        Some(pr) if pr.state != PrState::Open => {
            let (label, color) = styles::pr_state_style(&pr.state);
            summary.push(Span::styled(
                format!(" {label}"),
                Style::default().fg(color),
            ));
        }
        Some(pr) => {
            let problem = PrProblem::of(pr);
            match problem {
                Some(problem) => summary.push(problem_span(problem)),
                None => summary.extend(PrProgress::of(pr).map(progress_span)),
            }
            if pr.is_draft && problem.is_some() {
                summary.push(Span::styled(" draft", styles::dim_style()));
            }
            // A draft's size is still moving, so it isn't shown yet.
            if !pr.is_draft {
                summary.extend(diffstat(pr.additions, pr.deletions));
            }
        }
    }
    PrView {
        summary: styles::fit_spans(summary, width),
        problems: Vec::new(),
    }
}

/// Several PRs: a row for each open one with a problem, up to the card's
/// limit, and a border summary with the count, the merged ones, those with CI
/// still running and how many problems didn't get a row.
fn members_view(members: &[CardPr], label: String, width: usize, card_size: CardSize) -> PrView {
    let PrTally {
        merged,
        checks_running,
        problems,
    } = PrTally::of(members);
    let shown = problems.len().min(max_problem_rows(card_size));
    let unshown = problems.len() - shown;
    let rows = problems[..shown]
        .iter()
        .map(|&(number, problem)| {
            let row = vec![
                Span::styled(format!("#{number}"), styles::dim_style()),
                problem_span(problem),
            ];
            Line::from(styles::fit_spans(row, width))
        })
        .collect();

    let mut summary = vec![Span::styled(label, Style::default().fg(Color::Cyan))];
    if merged > 0 {
        summary.push(Span::styled(
            format!(" · {merged} merged"),
            styles::dim_style(),
        ));
    }
    if checks_running > 0 {
        summary.push(Span::styled(
            format!(" · {checks_running} CI running"),
            styles::dim_style(),
        ));
    }
    if unshown > 0 {
        summary.push(Span::styled(
            format!(" · +{unshown} more"),
            Style::default().fg(Color::Red),
        ));
    }
    PrView {
        summary: styles::fit_spans(summary, width),
        problems: rows,
    }
}

fn problem_span(problem: PrProblem) -> Span<'static> {
    let (reason, color) = match problem {
        PrProblem::ChecksFailedAndChangesRequested => ("CI failed, changes requested", Color::Red),
        PrProblem::ChecksFailed => ("CI failed", Color::Red),
        PrProblem::ChangesRequested => ("changes requested", Color::Red),
        PrProblem::Conflict => ("conflict", Color::Yellow),
        PrProblem::QueueFailed => ("queue failed", Color::Red),
    };
    Span::styled(
        format!(" {reason}"),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )
}

fn progress_span(progress: PrProgress) -> Span<'static> {
    match progress {
        PrProgress::Draft => Span::styled(" draft", styles::dim_style()),
        PrProgress::ReviewPending => {
            Span::styled(" review pending", Style::default().fg(Color::Yellow))
        }
        PrProgress::ChecksRunning => Span::styled(" CI running", styles::dim_style()),
        PrProgress::Approved => Span::styled(" approved", Style::default().fg(Color::Green)),
    }
}

fn diffstat(additions: u32, deletions: u32) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!(" +{additions}"), Style::default().fg(Color::Green)),
        Span::styled(format!("/-{deletions}"), Style::default().fg(Color::Red)),
    ]
}
