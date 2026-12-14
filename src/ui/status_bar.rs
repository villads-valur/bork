use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, InputMode, MessageKind};
use crate::ui::styles;

/// Dot-matrix Pillar Sweep spinner. Filled dots use ACCENT, empty dots use DIM.
fn spinner_spans(app: &App) -> Vec<Span<'static>> {
    let frame = app.spinner_frame();
    let filled = Style::default().fg(styles::ACCENT);
    let empty = Style::default().fg(styles::DIM);
    let mut spans = Vec::with_capacity(frame.len());
    for on in frame {
        if on {
            spans.push(Span::styled("\u{25cf}", filled));
        } else {
            spans.push(Span::styled("\u{25cb}", empty));
        }
    }
    spans
}

pub fn render_header(frame: &mut Frame, app: &App, area: Rect) {
    let has_swimlanes = app.visible_swimlane_count() > 1;
    let mut title_spans = vec![Span::styled(" BORK ", styles::accent_bold())];
    if !has_swimlanes {
        title_spans.push(Span::styled(
            format!("- {} ", app.active_project().display_name()),
            Style::default().fg(styles::TEXT),
        ));
    }
    let needs_you = app.visible_attention_count();
    if needs_you > 0 {
        title_spans.push(Span::styled(
            format!(" \u{25cf} {needs_you} need you "),
            Style::default().fg(ratatui::style::Color::Yellow),
        ));
    }
    if app.active_project().config.debug {
        title_spans.push(Span::styled(
            " [DEBUG]",
            Style::default()
                .fg(ratatui::style::Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // The backup warning keeps its space and drops its key hint when the
    // title wouldn't fit next to it; the title is cut before it after that.
    let title_width: usize = title_spans.iter().map(|span| span.width()).sum();
    let mut title_area = area;
    let warning = backup_warning_span(app, false)
        .filter(|full| title_width + full.width() <= area.width as usize)
        .or_else(|| backup_warning_span(app, true));
    if let Some(warning) = warning {
        let width = (warning.width() as u16).min(area.width);
        title_area.width = area.width - width;
        let warning_area = Rect::new(title_area.right(), area.y, width, area.height);
        frame.render_widget(Paragraph::new(Line::from(warning)), warning_area);
    }

    let title = Line::from(title_spans);
    frame.render_widget(Paragraph::new(title), title_area);
}

/// Header warning when the last backup failed or is too old; nothing
/// otherwise. `compact` drops the key hint.
fn backup_warning_span(app: &App, compact: bool) -> Option<Span<'static>> {
    use crate::backup::schedule::BackupIndicator;

    let text = app.backup_warning.as_deref()?;
    let (color, hint) = match app.backup {
        BackupIndicator::Failed { .. } => (ratatui::style::Color::Red, "B to retry"),
        _ => (ratatui::style::Color::Yellow, "B to back up"),
    };
    let text = if compact {
        format!(" \u{26a0} {text} ")
    } else {
        format!(" \u{26a0} {text} ({hint}) ")
    };
    Some(Span::styled(text, Style::default().fg(color)))
}

const SPINNER_WIDTH: u16 = 8;

/// Reserves the spinner corner at the right of a footer row and returns the
/// rest for content, drawing the spinner while `loading`. Use it for every
/// footer that can show a spinner: the corner stays reserved when idle, so
/// right-aligned content doesn't jump as the spinner starts and stops.
pub fn footer_with_spinner(frame: &mut Frame, app: &App, area: Rect, loading: bool) -> Rect {
    let content = Rect {
        width: area.width.saturating_sub(SPINNER_WIDTH),
        ..area
    };
    if loading && area.width >= SPINNER_WIDTH && area.height > 0 {
        let corner = Rect::new(content.right(), area.bottom() - 1, SPINNER_WIDTH, 1);
        let mut spans = vec![Span::raw("  ")];
        spans.extend(spinner_spans(app));
        spans.push(Span::raw(" "));
        frame.render_widget(Paragraph::new(Line::from(spans)), corner);
    }
    content
}

pub fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let loading = app.is_busy_visible() || app.github_loading_visible();
    let content = footer_with_spinner(frame, app, area, loading);
    render_footer_content(frame, app, content);
}

/// A footer row of key hints behind the one-column left margin.
fn render_hints(
    frame: &mut Frame,
    area: Rect,
    lead: Option<Span<'static>>,
    hints: &[(&str, &str)],
) {
    let mut line = Line::from(" ");
    if let Some(lead) = lead {
        line.push_span(lead);
        line.push_span("  ");
    }
    line.extend(styles::key_hints(hints));
    frame.render_widget(Paragraph::new(line), area);
}

/// One-line text field with a block cursor, used by search and rename.
fn render_text_input(frame: &mut Frame, area: Rect, text: &str) {
    let line = Line::from(vec![
        Span::styled(
            text.to_string(),
            Style::default()
                .fg(styles::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("\u{2588}", Style::default().fg(styles::ACCENT)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_footer_content(frame: &mut Frame, app: &App, area: Rect) {
    // Confirm mode
    if app.input_mode == InputMode::Confirm {
        if let Some(ref msg) = app.confirm_message {
            let line = Line::from(Span::styled(
                format!(" {msg}"),
                Style::default()
                    .fg(ratatui::style::Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            frame.render_widget(Paragraph::new(line), area);
            return;
        }
    }

    // Search mode: show /query with cursor
    if app.input_mode == InputMode::Search {
        render_text_input(frame, area, &format!(" /{}", app.search_query));
        return;
    }

    if app.input_mode == InputMode::SidebarRename {
        let buffer = app
            .sidebar
            .as_ref()
            .and_then(|sidebar| sidebar.rename.as_ref())
            .map_or("", |rename| rename.buffer.as_str());
        render_text_input(frame, area, &format!(" Rename: {buffer}"));
        return;
    }

    // Sidebar mode
    if app.input_mode == InputMode::Sidebar {
        render_hints(
            frame,
            area,
            None,
            &[
                ("j/k", "nav"),
                ("Enter", "switch"),
                ("Space", "swimlane"),
                ("Shift+J/K", "move"),
                ("Shift+R", "rename"),
                ("Shift+D", "remove"),
                ("Esc", "close"),
            ],
        );
        return;
    }

    // Overlay modes: footer is handled by the overlay itself
    if matches!(
        app.input_mode,
        InputMode::Dialog
            | InputMode::StackDetails
            | InputMode::LinearPicker
            | InputMode::LinkPicker
            | InputMode::Help
            | InputMode::DebugInspector
    ) {
        return;
    }

    // Temporary message
    if let Some((ref msg, kind)) = app.message {
        let color = match kind {
            MessageKind::Info => styles::DIM,
            MessageKind::Warning => ratatui::style::Color::Yellow,
            MessageKind::Error => ratatui::style::Color::Red,
        };
        let left = Line::from(Span::styled(format!(" {msg}"), Style::default().fg(color)));
        frame.render_widget(Paragraph::new(left), area);
        render_right_indicators(frame, app, area);
        return;
    }

    // Active link filter indicator
    if let Some(anchor) = &app.active_project().link_filter {
        let filter = Span::styled(
            format!("\u{221e} linked: {}", anchor),
            Style::default().fg(styles::ACCENT),
        );
        render_hints(frame, area, Some(filter), &[("f/Esc", "clear")]);
        render_right_indicators(frame, app, area);
        return;
    }

    if app.attention_filter_active() {
        let filter = Span::styled(
            "\u{25cf} needs you",
            Style::default().fg(ratatui::style::Color::Yellow),
        );
        render_hints(frame, area, Some(filter), &[("!/Esc", "clear")]);
        render_right_indicators(frame, app, area);
        return;
    }

    // Active search filter indicator
    if app.has_active_search() {
        let filter = Span::styled(
            format!("/{}", app.search_query),
            Style::default().fg(styles::ACCENT),
        );
        render_hints(frame, area, Some(filter), &[("Esc", "clear")]);
        render_right_indicators(frame, app, area);
        return;
    }

    let swimlane_count = app.visible_swimlane_count();

    let mut bindings: Vec<(&str, &str)> = vec![
        ("h/l", "focus"),
        ("j/k", "nav"),
        ("Enter", "open"),
        ("t", "term"),
        ("a", "add"),
        ("n", "new"),
        ("?", "help"),
        ("q", "quit"),
    ];

    if app
        .active_project()
        .selected_issue(&app.search_query)
        .is_some_and(|issue| issue.github_stack.is_some())
        && !app.active_project().live.gh_missing
        && !app.active_project().live.stacks_unsupported
    {
        bindings.insert(0, ("s", "view stack"));
    }
    if swimlane_count > 1 {
        bindings.insert(0, ("Tab", "lane"));
    }

    let mut spans = vec![Span::raw(" ")];
    spans.extend(styles::key_hints(&bindings));

    // Right side: swimlane indicator and/or update banner
    let mut right_spans: Vec<Span> = Vec::new();

    if swimlane_count > 1 {
        let active_name = app.active_project().display_name();
        right_spans.push(Span::styled(
            format!(
                "{} ({}/{}) ",
                active_name,
                app.focused_swimlane + 1,
                swimlane_count
            ),
            Style::default().fg(styles::ACCENT),
        ));
    }

    if app.update_available {
        if !right_spans.is_empty() {
            right_spans.push(Span::raw(" "));
        }
        right_spans.push(update_span());
    }

    if !right_spans.is_empty() {
        let left_width: usize = spans.iter().map(|s| s.width()).sum();
        let right_width: usize = right_spans.iter().map(|s| s.width()).sum();
        let gap = (area.width as usize).saturating_sub(left_width + right_width);
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.extend(right_spans);
        }
    }

    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line), area);
}

fn update_span() -> Span<'static> {
    Span::styled(
        "↑ Update Available ",
        Style::default()
            .fg(ratatui::style::Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )
}

fn render_right_indicators(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if app.update_available {
        spans.push(update_span());
    }
    if spans.is_empty() {
        return;
    }
    let line = Line::from(spans);
    let right = Paragraph::new(line).alignment(Alignment::Right);
    frame.render_widget(right, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState};

    fn footer_row(app: &App, width: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 1)).unwrap();
        terminal
            .draw(|frame| render_footer(frame, app, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..width).map(|x| buffer[(x, 0)].symbol()).collect()
    }

    #[test]
    fn right_aligned_content_does_not_move_when_the_spinner_starts() {
        let mut app = App::new(AppConfig::default(), AppState::default());
        app.update_available = true;
        let idle = footer_row(&app, 120);
        let notice = idle.find("\u{2191} Update Available").unwrap();

        app.project_mut().live.pr_loading_more = true;
        let loading = footer_row(&app, 120);
        assert_ne!(idle, loading, "the spinner should be drawn");
        assert_eq!(loading.find("\u{2191} Update Available"), Some(notice));
        // The corner stays empty while idle.
        assert!(idle.ends_with(&" ".repeat(SPINNER_WIDTH as usize)));
    }

    #[test]
    fn footer_hints_use_the_shared_key_format() {
        let app = App::new(AppConfig::default(), AppState::default());
        let row = footer_row(&app, 120);
        assert!(row.starts_with(" h/l:focus  j/k:nav  Enter:open"), "{row}");
    }
}
