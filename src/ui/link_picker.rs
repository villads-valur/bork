use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::Frame;

use crate::app::App;
use crate::ui::picker::{self, Picker};
use crate::ui::styles;

pub fn render_link_picker(frame: &mut Frame, app: &App) {
    let Some(state) = &app.link_picker else {
        return;
    };

    let width = picker::row_width(frame.area());
    let candidates = app.link_picker_candidates();
    let rows = candidates
        .iter()
        .map(|(id, title, linked)| {
            let mark = Span::styled(
                if *linked { "\u{2713} " } else { "  " },
                Style::default().fg(styles::ACCENT),
            );
            let id = Span::styled(format!("{id} "), styles::dim_style());
            let budget = picker::remaining_width(width, &[&mark, &id]);
            Line::from(vec![
                mark,
                id,
                Span::styled(
                    styles::truncate(title, budget),
                    Style::default().fg(styles::TEXT),
                ),
            ])
        })
        .collect();

    picker::render(
        frame,
        app,
        Picker {
            title: &format!("Link {} to", state.anchor_id),
            tabs: None,
            search: &state.search,
            rows,
            selected: state.selected,
            empty_message: if app.active_project().issues.len() <= 1 {
                "No other issues to link"
            } else {
                "No matching issues"
            },
            notice: "",
            hints: &[
                ("Enter", "toggle"),
                ("\u{2191}\u{2193}", "navigate"),
                ("Esc", "close"),
            ],
            optional_hint: None,
            loading: false,
        },
    );
}
