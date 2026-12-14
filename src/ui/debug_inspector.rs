use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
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

    let content_height = inner.height.saturating_sub(1) as usize; // reserve last row for footer
    let lines: Vec<&str> = json.lines().collect();
    let total = lines.len();

    let max_scroll = total.saturating_sub(content_height);
    let scroll = app.debug_inspector_scroll.min(max_scroll);

    let visible = &lines[scroll..total.min(scroll + content_height)];

    for (i, line_text) in visible.iter().enumerate() {
        let line = Line::from(Span::styled(
            format!(" {}", line_text),
            Style::default().fg(styles::TEXT),
        ));
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(inner.x, inner.y + i as u16, inner.width, 1),
        );
    }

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
