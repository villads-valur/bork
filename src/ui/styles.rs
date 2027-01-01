use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear};
use ratatui::Frame;

use crate::attention::Attention;
use crate::types::{AgentStatus, ChecksStatus, MergeQueueState, PrState, ReviewDecision};

/// Shortens `s` to at most `max` terminal columns, ending in `...` when
/// there is room for it. Wide characters count as the columns they take.
pub fn truncate(s: &str, max: usize) -> String {
    if Span::raw(s).width() <= max {
        return s.to_string();
    }
    let (ellipsis, budget) = if max > 3 { ("...", max - 3) } else { ("", max) };
    let mut shortened = String::new();
    let mut used = 0;
    let mut utf8 = [0u8; 4];
    for ch in s.chars() {
        let width = Span::raw(&*ch.encode_utf8(&mut utf8)).width();
        if used + width > budget {
            break;
        }
        used += width;
        shortened.push(ch);
    }
    shortened.push_str(ellipsis);
    shortened
}

/// Keep the spans that fit in `max_width` columns, cutting the first one
/// that doesn't when enough of it would still read, and dropping the rest.
pub fn fit_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    let mut fitted = Vec::with_capacity(spans.len());
    let mut used = 0;
    for span in spans {
        let width = span.width();
        if used + width <= max_width {
            used += width;
            fitted.push(span);
            continue;
        }
        let room = max_width - used;
        if room >= 4 {
            let text = truncate(&span.content, room);
            fitted.push(Span::styled(text, span.style));
        }
        break;
    }
    fitted
}

/// A border label with a blank on each side, so it doesn't run into the
/// border's line.
pub fn padded(mut spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    spans.insert(0, Span::raw(" "));
    spans.push(Span::raw(" "));
    spans
}

// All colors use ANSI 16 palette so they adapt to the user's terminal theme.
// Never use Color::Rgb or Color::Indexed(16+) here.
pub const ACCENT: Color = Color::Cyan;
pub const TEXT: Color = Color::Reset;
pub const DIM: Color = Color::Gray;
/// An idle agent whose last reply you haven't seen.
pub const UNREAD: Color = Color::Cyan;
pub const UNREAD_SYMBOL: &str = "\u{25c9}";
pub const BORDER: Color = Color::Gray;

pub fn column_header_style(selected: bool) -> Style {
    if selected {
        Style::default()
            .fg(ACCENT)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default().fg(TEXT).add_modifier(Modifier::BOLD)
    }
}

/// Border of a card or board column. Orchestrator cards rest on magenta so
/// they stand out on the board. Selection and marks still win, keeping the
/// cursor visible.
pub fn card_border_style(selected: bool, marked: bool, orchestrator: bool) -> Style {
    let color = if selected {
        ACCENT
    } else if marked {
        Color::Green
    } else if orchestrator {
        Color::Magenta
    } else {
        BORDER
    };
    Style::default().fg(color)
}

pub fn orchestrator_badge_style() -> Style {
    Style::default().fg(Color::Magenta)
}

pub fn card_title_style(selected: bool) -> Style {
    if selected {
        accent_bold()
    } else {
        Style::default().fg(TEXT)
    }
}

pub fn search_highlight_style() -> Style {
    Style::default().fg(Color::Yellow)
}

/// Badge for a card that needs its owner: glyph and label, colour. `None`
/// for a waiting agent, whose status already says what it waits for.
pub fn attention_badge(attention: Attention) -> Option<(&'static str, Color)> {
    Some(match attention {
        Attention::ReadyToMerge => ("\u{2713} merge", Color::Green),
        Attention::ChecksFailing => ("\u{2717} CI", Color::Red),
        Attention::ChangesRequested => ("\u{21a9} review", Color::Red),
        Attention::ChecksAndChanges => ("\u{2717} CI \u{21a9} review", Color::Red),
        Attention::NeedsRebase => ("\u{21a5} rebase", Color::Yellow),
        Attention::NeedsUpdate => ("\u{21a7} update", Color::Yellow),
        Attention::Blocked => ("\u{2298} blocked", Color::Magenta),
        Attention::Queue(MergeQueueState::Queued) => ("\u{29d6} queued", DIM),
        Attention::Queue(MergeQueueState::Testing) => ("\u{29d6} testing", Color::Blue),
        Attention::Queue(MergeQueueState::Failed) => ("\u{2717} queue failed", Color::Red),
        Attention::Queue(MergeQueueState::Cancelled) => ("\u{29d6} dequeued", Color::Yellow),
        Attention::AgentQuestion | Attention::AgentApproval | Attention::AgentBlocked => {
            return None
        }
        Attention::AgentError => ("\u{2691} agent error", Color::Red),
    })
}

pub fn agent_status_color(status: &AgentStatus) -> Color {
    match status {
        AgentStatus::Stopped | AgentStatus::Exited | AgentStatus::Unknown => Color::Gray,
        AgentStatus::Idle => Color::Blue,
        AgentStatus::Busy => Color::Green,
        AgentStatus::WaitingInput
        | AgentStatus::WaitingPermission
        | AgentStatus::WaitingApproval => Color::Yellow,
        AgentStatus::Error => Color::Red,
    }
}

pub fn session_alive_style() -> Style {
    Style::default().fg(Color::Green)
}

/// Secondary text: descriptions, counts, dividers, anything inactive.
pub fn dim_style() -> Style {
    Style::default().fg(DIM)
}

/// The one emphasis style: shortcut keys, popup titles, the focused field's
/// label, the selected option or row pointer.
pub fn accent_bold() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// The block cursor at the end of a one-line text input (search, rename).
pub fn text_cursor() -> Span<'static> {
    Span::styled("\u{2588}", Style::default().fg(ACCENT))
}

/// Opens a centred overlay: clears what is behind it, draws the accent frame
/// with `title` and returns the area inside the border. `width` and `height`
/// are the outer size and are capped to the terminal. Every overlay (dialog,
/// pickers, help, inspectors) starts with this.
pub fn popup(frame: &mut Frame, title: &str, width: u16, height: u16) -> Rect {
    let area = frame
        .area()
        .centered(Constraint::Length(width), Constraint::Length(height));
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(Span::styled(format!(" {title} "), accent_bold()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

/// Shortcut hints as `Key:desc` pairs separated by two spaces, the format of
/// the board footer. Use it for every hint row, and push further spans (a
/// count, a status) onto the returned line when a row carries more than hints.
pub fn key_hints(hints: &[(&str, &str)]) -> Line<'static> {
    let mut line = Line::default();
    for (index, (key, desc)) in hints.iter().enumerate() {
        if index > 0 {
            line.push_span(Span::raw("  "));
        }
        line.push_span(Span::styled(key.to_string(), accent_bold()));
        line.push_span(Span::styled(format!(":{desc}"), dim_style()));
    }
    line
}

pub fn pr_state_style(state: &PrState) -> (&'static str, Color) {
    match state {
        PrState::Open => ("open", Color::Green),
        PrState::Merged => ("merged", Color::Magenta),
        PrState::Closed => ("closed", Color::Red),
    }
}

pub fn checks_icon(status: Option<ChecksStatus>) -> (&'static str, Color) {
    match status {
        Some(ChecksStatus::Success) => ("✓", Color::Green),
        Some(ChecksStatus::Failure) | Some(ChecksStatus::Error) => ("✗", Color::Red),
        Some(ChecksStatus::Pending) => ("◌", Color::Yellow),
        None => ("–", Color::Gray),
    }
}

pub fn review_icon(decision: Option<ReviewDecision>) -> (&'static str, Color) {
    match decision {
        Some(ReviewDecision::Approved) => ("●", Color::Green),
        Some(ReviewDecision::ChangesRequested) => ("●", Color::Red),
        Some(ReviewDecision::ReviewRequired) => ("○", Color::Yellow),
        None => ("–", Color::Gray),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_queue_state_has_its_own_badge() {
        let labels: std::collections::HashSet<_> = [
            MergeQueueState::Queued,
            MergeQueueState::Testing,
            MergeQueueState::Failed,
            MergeQueueState::Cancelled,
        ]
        .into_iter()
        .map(|state| attention_badge(Attention::Queue(state)).unwrap().0)
        .collect();
        assert_eq!(labels.len(), 4);
    }

    #[test]
    fn test_checks_icon_success() {
        let (icon, color) = checks_icon(Some(ChecksStatus::Success));
        assert_eq!(icon, "✓");
        assert_eq!(color, Color::Green);
    }

    #[test]
    fn test_checks_icon_failure() {
        let (icon, color) = checks_icon(Some(ChecksStatus::Failure));
        assert_eq!(icon, "✗");
        assert_eq!(color, Color::Red);
    }

    #[test]
    fn test_checks_icon_error() {
        let (icon, color) = checks_icon(Some(ChecksStatus::Error));
        assert_eq!(icon, "✗");
        assert_eq!(color, Color::Red);
    }

    #[test]
    fn test_checks_icon_pending() {
        let (icon, color) = checks_icon(Some(ChecksStatus::Pending));
        assert_eq!(icon, "◌");
        assert_eq!(color, Color::Yellow);
    }

    #[test]
    fn test_checks_icon_none() {
        let (icon, color) = checks_icon(None);
        assert_eq!(icon, "–");
        assert_eq!(color, Color::Gray);
    }

    #[test]
    fn test_review_icon_approved() {
        let (icon, color) = review_icon(Some(ReviewDecision::Approved));
        assert_eq!(icon, "●");
        assert_eq!(color, Color::Green);
    }

    #[test]
    fn test_review_icon_changes_requested() {
        let (icon, color) = review_icon(Some(ReviewDecision::ChangesRequested));
        assert_eq!(icon, "●");
        assert_eq!(color, Color::Red);
    }

    #[test]
    fn test_review_icon_review_required() {
        let (icon, color) = review_icon(Some(ReviewDecision::ReviewRequired));
        assert_eq!(icon, "○");
        assert_eq!(color, Color::Yellow);
    }

    #[test]
    fn test_review_icon_none() {
        let (icon, color) = review_icon(None);
        assert_eq!(icon, "–");
        assert_eq!(color, Color::Gray);
    }

    #[test]
    fn key_hints_join_key_and_description_pairs() {
        let line = key_hints(&[("Enter", "open"), ("Esc", "close")]);
        assert_eq!(line.to_string(), "Enter:open  Esc:close");
        assert_eq!(line.spans[0].style, accent_bold());
        assert_eq!(line.spans[1].style, dim_style());
    }

    #[test]
    fn key_hints_of_nothing_is_an_empty_line() {
        assert_eq!(key_hints(&[]).width(), 0);
    }

    fn popup_on(width: u16, height: u16) -> (Rect, Vec<String>) {
        let mut inner = Rect::default();
        let rows = crate::ui::test_screen(width, height, |frame| {
            let filler = ratatui::widgets::Paragraph::new("x".repeat(400))
                .wrap(ratatui::widgets::Wrap { trim: false });
            frame.render_widget(filler, frame.area());
            inner = popup(frame, "Title", 10, 4);
        });
        (inner, rows)
    }

    #[test]
    fn popup_is_centred_cleared_and_titled() {
        let (inner, rows) = popup_on(20, 10);
        assert_eq!(inner, Rect::new(6, 4, 8, 2));
        assert_eq!(rows[3], "xxxxx┌ Title ─┐xxxxx");
        assert_eq!(rows[4], "xxxxx│        │xxxxx");
    }

    #[test]
    fn popup_is_capped_to_a_small_terminal() {
        let (inner, _) = popup_on(6, 3);
        assert_eq!(inner, Rect::new(1, 1, 4, 1));
    }

    // --- truncate ---

    #[test]
    fn truncate_short_string_unchanged() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_exact_length_unchanged() {
        assert_eq!(truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_adds_ellipsis() {
        assert_eq!(truncate("hello world", 8), "hello...");
    }

    #[test]
    fn truncate_max_4_single_char_plus_ellipsis() {
        assert_eq!(truncate("abcdef", 4), "a...");
    }

    #[test]
    fn truncate_max_3_no_ellipsis() {
        assert_eq!(truncate("abcdef", 3), "abc");
    }

    #[test]
    fn truncate_max_2() {
        assert_eq!(truncate("abcdef", 2), "ab");
    }

    #[test]
    fn truncate_max_1() {
        assert_eq!(truncate("abcdef", 1), "a");
    }

    #[test]
    fn truncate_max_0() {
        assert_eq!(truncate("abcdef", 0), "");
    }

    #[test]
    fn truncate_counts_wide_characters_as_two_columns() {
        assert_eq!(truncate("日本語日本語", 7), "日本...");
        assert_eq!(truncate("日本語", 6), "日本語");
    }

    #[test]
    fn truncate_empty_string() {
        assert_eq!(truncate("", 5), "");
    }

    #[test]
    fn truncate_unicode() {
        assert_eq!(truncate("héllo wörld", 8), "héllo...");
    }
}
