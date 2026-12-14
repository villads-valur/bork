use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, InputMode};
use crate::ui::styles;

const INSPECTOR_WIDTH_PCT: u16 = 80;
const INSPECTOR_HEIGHT_PCT: u16 = 80;

pub fn render_debug_inspector(frame: &mut Frame, app: &App) {
    if app.input_mode != InputMode::DebugInspector {
        return;
    }

    let Some(ref json) = app.debug_inspector_json else {
        return;
    };

    let area = frame.area();
    let width = (area.width * INSPECTOR_WIDTH_PCT / 100).max(40);
    let height = (area.height * INSPECTOR_HEIGHT_PCT / 100).max(10);
    let inner = styles::popup(frame, "Debug: Issue", width, height);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    // The last row is the footer, and one column of padding on the left.
    let content = Rect::new(inner.x + 1, inner.y, inner.width - 1, inner.height - 1);
    let content_height = content.height as usize;
    let total = json.lines().count();

    // The handler keeps the scroll inside the text. Only the viewport height
    // is known here, so the last page is pinned at render time.
    let max_scroll = total.saturating_sub(content_height);
    let scroll = app.debug_inspector_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(json.as_str())
            .style(Style::default().fg(styles::TEXT))
            .scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        content,
    );

    let scroll_indicator = if total > content_height {
        format!(" [{}/{}]", scroll + 1, max_scroll + 1)
    } else {
        String::new()
    };

    let mut footer = styles::key_hints(&[("Esc", "close"), ("j/k", "scroll")]);
    footer.push_span(Span::styled(scroll_indicator, styles::dim_style()));
    frame.render_widget(
        Paragraph::new(footer),
        Rect::new(inner.x + 1, inner.y + inner.height - 1, inner.width - 1, 1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState};

    fn inspector_screen(line_count: usize, scroll: usize) -> String {
        let mut app = App::new(AppConfig::default(), AppState::default());
        let json: Vec<String> = (1..=line_count).map(|n| format!("line {n};")).collect();
        app.open_debug_inspector(json.join("\n"));
        app.debug_inspector_scroll = scroll;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
        terminal
            .draw(|frame| render_debug_inspector(frame, &app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..20)
            .map(|y| (0..60).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn scrolls_to_the_requested_line() {
        // 80% of 20 rows is 16, minus the border and footer leaves 13 lines.
        let screen = inspector_screen(40, 5);
        assert!(
            screen.contains("line 6;") && !screen.contains("line 5;"),
            "{screen}"
        );
        assert!(
            screen.contains("line 18;") && !screen.contains("line 19;"),
            "{screen}"
        );
        assert!(screen.contains("Esc:close  j/k:scroll [6/28]"), "{screen}");
    }

    #[test]
    fn a_scroll_past_the_last_page_shows_the_last_page() {
        let screen = inspector_screen(40, 39);
        assert!(
            screen.contains("line 28;") && screen.contains("line 40;"),
            "{screen}"
        );
        assert!(screen.contains("[28/28]"), "{screen}");
    }
}
