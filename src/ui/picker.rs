//! Shared list rendering for overlays: `render_list` for any scrolling list
//! with a selected row, and `render` for a whole search-and-pick overlay.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{HighlightSpacing, List, ListState, Paragraph};
use ratatui::Frame;

use crate::app::App;
use crate::ui::{status_bar, styles};

const MIN_WIDTH: u16 = 50;
const MAX_WIDTH: u16 = 100;
const VISIBLE_ROWS: u16 = 10;
/// One blank column between the border and the content, on each side.
const SIDE_PADDING: u16 = 1;
const POINTER: &str = "\u{25b8} ";
/// Columns `render_list` takes at the left of every row for the pointer.
pub const POINTER_WIDTH: u16 = 2;

/// Renders `rows` as a list that scrolls to keep `selected` visible and marks
/// it with the pointer. Use it for every overlay list with a cursor. Rows are
/// built for a width of `area.width - POINTER_WIDTH`.
pub fn render_list(frame: &mut Frame, area: Rect, rows: Vec<Line>, selected: usize) {
    let list = List::new(rows)
        .highlight_symbol(Line::styled(POINTER, styles::accent_bold()))
        .highlight_spacing(HighlightSpacing::Always);
    // The offset is not kept between frames: starting from the top each
    // time puts the selected row at the bottom once it is past the viewport.
    let mut state = ListState::default().with_selected(Some(selected));
    frame.render_stateful_widget(list, area, &mut state);
}

/// Columns left for a row's flexible text (usually the title to truncate)
/// once its `fixed` spans are placed.
pub fn remaining_width(row_width: usize, fixed: &[&Span]) -> usize {
    row_width.saturating_sub(fixed.iter().map(|span| span.width()).sum())
}

/// A search-and-pick overlay: optional tab bar, search row, divider, list,
/// notice row and a footer with key hints, the position counter and the
/// spinner corner. Build the rows for `row_width` columns.
pub struct Picker<'a> {
    pub title: &'a str,
    /// Tab bar shown above the search row.
    pub tabs: Option<Line<'a>>,
    pub search: &'a str,
    pub rows: Vec<Line<'a>>,
    pub selected: usize,
    /// Shown in place of the list when `rows` is empty.
    pub empty_message: &'a str,
    /// Dim line above the footer for errors and warnings, empty for none.
    pub notice: &'a str,
    pub hints: &'a [(&'a str, &'a str)],
    /// Shown before the last hint when the footer has room for it.
    pub optional_hint: Option<(&'a str, &'a str)>,
    pub loading: bool,
}

fn popup_width(terminal: Rect) -> u16 {
    (terminal.width * 70 / 100)
        .clamp(MIN_WIDTH, MAX_WIDTH)
        .min(terminal.width)
}

/// Width a `Picker` row can use in a terminal of this size.
pub fn row_width(terminal: Rect) -> usize {
    popup_width(terminal).saturating_sub(2 + 2 * SIDE_PADDING + POINTER_WIDTH) as usize
}

pub fn render(frame: &mut Frame, app: &App, picker: Picker) {
    let tab_rows = if picker.tabs.is_some() { 2 } else { 0 };
    // Border, top padding, search, divider, list, gap, notice, footer.
    let height = VISIBLE_ROWS + tab_rows + 8;
    let inner = styles::popup(frame, picker.title, popup_width(frame.area()), height);
    if inner.height < 4 || inner.width < 10 {
        return;
    }
    let content = Rect {
        x: inner.x + SIDE_PADDING,
        width: inner.width - 2 * SIDE_PADDING,
        ..inner
    };
    let row = |y: u16| Rect::new(content.x, y, content.width, 1);
    let mut y = content.y + 1;

    if let Some(tabs) = picker.tabs {
        frame.render_widget(Paragraph::new(tabs), row(y));
        y += tab_rows;
    }

    frame.render_widget(
        Paragraph::new(search_line(picker.search, content.width as usize)),
        row(y),
    );
    let divider = "\u{2500}".repeat(content.width as usize);
    frame.render_widget(
        Paragraph::new(divider).style(styles::dim_style()),
        row(y + 1),
    );
    y += 2;

    let count = picker.rows.len();
    // Three rows stay free below the list: gap, notice, footer.
    let list_height = (content.bottom().saturating_sub(y + 3)).min(VISIBLE_ROWS);
    if count == 0 {
        frame.render_widget(
            Paragraph::new(picker.empty_message).style(styles::dim_style()),
            row(y),
        );
    } else {
        let list_area = Rect::new(content.x, y, content.width, list_height);
        render_list(frame, list_area, picker.rows, picker.selected);
    }

    frame.render_widget(
        Paragraph::new(picker.notice).style(styles::dim_style()),
        row(content.bottom() - 2),
    );
    let footer_area = row(content.bottom() - 1);
    let footer_area = status_bar::footer_with_spinner(frame, app, footer_area, picker.loading);
    let footer = footer_line(
        picker.hints,
        picker.optional_hint,
        &format!("{}/{count}", count.min(picker.selected + 1)),
        footer_area.width as usize,
    );
    frame.render_widget(Paragraph::new(footer), footer_area);
}

/// `Search: query█`, keeping the end of a query that is too long to fit.
fn search_line(search: &str, width: usize) -> Line<'static> {
    let label = Span::styled("Search: ", styles::accent_bold());
    let max_chars = width.saturating_sub(label.width() + 2);
    let char_count = search.chars().count();
    let shown = if char_count > max_chars && max_chars > 3 {
        let tail: String = search.chars().skip(char_count - (max_chars - 3)).collect();
        format!("...{tail}")
    } else {
        search.to_string()
    };
    Line::from(vec![
        label,
        Span::styled(shown, Style::default().fg(styles::TEXT)),
        Span::styled("\u{2588}", Style::default().fg(styles::ACCENT)),
    ])
}

/// Hints on the left, `counter` on the right edge. The optional hint goes
/// first when the row is too narrow for everything.
fn footer_line(
    hints: &[(&str, &str)],
    optional_hint: Option<(&str, &str)>,
    counter: &str,
    width: usize,
) -> Line<'static> {
    let mut line = styles::key_hints(hints);
    if let Some(optional) = optional_hint {
        let mut all = hints.to_vec();
        all.insert(hints.len().saturating_sub(1), optional);
        let with_optional = styles::key_hints(&all);
        if with_optional.width() + 2 + counter.len() <= width {
            line = with_optional;
        }
    }
    let gap = width.saturating_sub(line.width() + counter.len()).max(1);
    line.push_span(Span::raw(" ".repeat(gap)));
    line.push_span(Span::styled(counter.to_string(), styles::dim_style()));
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState};

    fn text(line: &Line) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn screen(width: u16, height: u16, draw: impl FnOnce(&mut Frame)) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    fn numbered_rows(count: usize) -> Vec<Line<'static>> {
        (1..=count)
            .map(|n| Line::from(format!("row {n}")))
            .collect()
    }

    #[test]
    fn list_points_at_the_selected_row_and_indents_the_rest() {
        let rows = screen(12, 3, |frame| {
            render_list(frame, frame.area(), numbered_rows(3), 1)
        });
        assert_eq!(
            rows,
            ["  row 1     ", "\u{25b8} row 2     ", "  row 3     "]
        );
    }

    #[test]
    fn remaining_width_measures_display_columns_not_bytes() {
        let wide = Span::raw("\u{25cf} \u{65e5}\u{672c}");
        assert_eq!(remaining_width(20, &[&wide, &Span::raw("ab")]), 12);
        assert_eq!(remaining_width(3, &[&wide]), 0);
    }

    #[test]
    fn list_scrolls_the_selected_row_to_the_bottom() {
        let rows = screen(12, 3, |frame| {
            render_list(frame, frame.area(), numbered_rows(20), 9)
        });
        assert!(rows[0].contains("row 8"), "{rows:?}");
        assert!(rows[2].starts_with("\u{25b8} row 10"), "{rows:?}");
    }

    #[test]
    fn list_clamps_a_selection_past_the_end() {
        let rows = screen(12, 3, |frame| {
            render_list(frame, frame.area(), numbered_rows(2), 7)
        });
        assert!(rows[1].starts_with("\u{25b8} row 2"), "{rows:?}");
    }

    #[test]
    fn footer_keeps_hints_and_counter_and_drops_the_optional_hint_first() {
        let hints = [("Enter", "toggle"), ("Esc", "close")];
        let wide = footer_line(&hints, Some(("Ctrl+r", "refresh")), "1/554", 60);
        assert_eq!(
            text(&wide).trim_end_matches("1/554").trim_end(),
            "Enter:toggle  Ctrl+r:refresh  Esc:close"
        );
        assert_eq!(wide.width(), 60);

        let narrow = footer_line(&hints, Some(("Ctrl+r", "refresh")), "1/554", 34);
        assert!(!text(&narrow).contains("Ctrl+r"));
        assert!(text(&narrow).starts_with("Enter:toggle  Esc:close"));
        assert!(text(&narrow).ends_with("1/554"));
        assert_eq!(narrow.width(), 34);
    }

    #[test]
    fn search_keeps_the_end_of_a_long_query() {
        assert_eq!(text(&search_line("abc", 30)), "Search: abc\u{2588}");
        let long = search_line("abcdefghijklmnopqrstuvwxyz", 20);
        assert_eq!(text(&long), "Search: ...tuvwxyz\u{2588}");
        assert!(long.width() <= 20);
    }

    fn picker_screen(picker: Picker) -> Vec<String> {
        let app = App::new(AppConfig::default(), AppState::default());
        screen(80, 30, |frame| render(frame, &app, picker))
    }

    fn test_picker<'a>(rows: Vec<Line<'a>>, selected: usize) -> Picker<'a> {
        Picker {
            title: "Pick one",
            tabs: None,
            search: "que",
            rows,
            selected,
            empty_message: "Nothing here",
            notice: "",
            hints: &[("Enter", "pick"), ("Esc", "close")],
            optional_hint: None,
            loading: false,
        }
    }

    #[test]
    fn picker_lays_out_search_list_and_footer() {
        let rows = picker_screen(test_picker(numbered_rows(25), 14));
        let screen = rows.join("\n");
        assert!(screen.contains(" Pick one "), "{screen}");
        assert!(screen.contains("Search: que\u{2588}"), "{screen}");
        // Ten rows are visible and the selected one is the last of them.
        assert!(screen.contains("\u{25b8} row 15"), "{screen}");
        assert!(screen.contains("row 6") && !screen.contains("row 5 "));
        assert!(!screen.contains("row 16"), "{screen}");
        let footer = rows
            .iter()
            .find(|row| row.contains("Enter:pick  Esc:close"))
            .expect("footer row");
        assert!(footer.contains("15/25"), "{footer}");
    }

    #[test]
    fn picker_shows_the_empty_message_and_a_zero_counter() {
        let screen = picker_screen(test_picker(Vec::new(), 0)).join("\n");
        assert!(screen.contains("Nothing here"), "{screen}");
        assert!(screen.contains("0/0"), "{screen}");
    }

    #[test]
    fn picker_rows_fit_the_width_it_reports() {
        let width = row_width(Rect::new(0, 0, 80, 30));
        let marker = format!("{}|", "x".repeat(width - 1));
        let screen = picker_screen(test_picker(vec![Line::from(marker.clone())], 0)).join("\n");
        assert!(
            screen.contains(&format!("\u{25b8} {marker} \u{2502}")),
            "{screen}"
        );
    }

    #[test]
    fn picker_counter_stays_put_when_loading_starts() {
        let idle = picker_screen(test_picker(numbered_rows(3), 0));
        let mut loading_picker = test_picker(numbered_rows(3), 0);
        loading_picker.loading = true;
        let loading = picker_screen(loading_picker);
        let column = |rows: &[String]| {
            rows.iter()
                .find_map(|row| row.find("1/3").map(|byte| row[..byte].chars().count()))
        };
        assert!(column(&idle).is_some());
        assert_eq!(column(&idle), column(&loading));
        assert_ne!(idle, loading, "the spinner should be drawn");
    }
}
