use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use crate::app::{App, CardSize, Project};
use crate::types::Column;
use crate::ui::card::{self, CARD_HEIGHT, CARD_HEIGHT_MEDIUM};
use crate::ui::styles;

const MIN_SWIMLANE_HEIGHT: u16 = 3;
/// Fits the " Done " title between the corners.
const COLLAPSED_COLUMN_WIDTH: u16 = 8;

fn effective_card_height(card_size: CardSize) -> u16 {
    match card_size {
        CardSize::Full => CARD_HEIGHT,
        CardSize::Medium => CARD_HEIGHT_MEDIUM,
    }
}

pub fn render_board(
    frame: &mut Frame,
    project: &Project,
    app: &App,
    area: Rect,
    card_size: CardSize,
    is_focused_lane: bool,
) {
    let swimlane_count = app.visible_swimlane_count();

    if swimlane_count > 1 {
        if area.height < MIN_SWIMLANE_HEIGHT {
            return;
        }
        let header_area = Rect::new(area.x, area.y, area.width, 1);
        let board_area = Rect::new(area.x, area.y + 1, area.width, area.height - 1);

        let border_color = if is_focused_lane {
            styles::ACCENT
        } else {
            Color::DarkGray
        };
        let name_style = if is_focused_lane {
            styles::accent_bold()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let title = Span::styled(
            format!("\u{2500}\u{2500} {} ", project.display_name()),
            name_style,
        );
        // Display width, not bytes: names can hold non-ASCII characters.
        let separator = "\u{2500}".repeat(area.width.saturating_sub(title.width() as u16) as usize);
        let header_line = Line::from(vec![
            title,
            Span::styled(separator, Style::default().fg(border_color)),
        ]);
        frame.render_widget(Paragraph::new(header_line), header_area);

        render_columns(frame, project, board_area, card_size, is_focused_lane);
    } else {
        render_columns(frame, project, area, card_size, is_focused_lane);
    }
}

fn render_columns(
    frame: &mut Frame,
    project: &Project,
    area: Rect,
    card_size: CardSize,
    is_focused_lane: bool,
) {
    let done_collapsed = project.filter.done_collapsed();
    let constraints = Column::ALL.map(|column| {
        if done_collapsed && column == Column::Done {
            Constraint::Length(COLLAPSED_COLUMN_WIDTH)
        } else {
            Constraint::Fill(1)
        }
    });
    let columns = Layout::horizontal(constraints).split(area);

    for (col_idx, column) in Column::ALL.iter().enumerate() {
        if done_collapsed && *column == Column::Done {
            render_collapsed_column(frame, project, *column, columns[col_idx]);
            continue;
        }
        let is_selected_col = is_focused_lane && *column == project.cursor.column;
        render_column(
            frame,
            project,
            *column,
            columns[col_idx],
            is_selected_col,
            card_size,
        );
    }
}

fn render_collapsed_column(frame: &mut Frame, project: &Project, column: Column, area: Rect) {
    let count = project.issues_in_column(column).len();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(styles::card_border_style(false, false, false))
        .title(Span::styled(
            format!(" {} ", column),
            styles::column_header_style(false),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let count_line = Line::from(Span::styled(count.to_string(), styles::dim_style())).centered();
    frame.render_widget(Paragraph::new(count_line), inner);
}

fn render_column(
    frame: &mut Frame,
    project: &Project,
    column: Column,
    area: Rect,
    is_selected_col: bool,
    card_size: CardSize,
) {
    let issues = project.issues_in_column(column);
    let count = issues.len();
    let selected_row = project.cursor.rows[column.index()];
    let card_h = effective_card_height(card_size);

    let border_style = styles::card_border_style(is_selected_col, false, false);
    let title = Span::styled(
        format!(" {} ({}) ", column, count),
        styles::column_header_style(is_selected_col),
    );

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style);
    let inner = block.inner(area);

    let max_cards = (inner.height / card_h) as usize;
    let hidden_above = (selected_row + 1).saturating_sub(max_cards).min(count);
    let hidden_below = count.saturating_sub(hidden_above + max_cards);

    // The hidden-card counts sit on the border, so they never take a row
    // from the cards.
    let count_label = |arrow: char, hidden: usize, short: bool| {
        let text = if short {
            format!(" {arrow}{hidden} ")
        } else {
            format!(" {arrow} {hidden} more ")
        };
        Line::styled(text, styles::dim_style())
    };
    let border_width = inner.width as usize;
    let mut above =
        (max_cards > 0 && hidden_above > 0).then(|| count_label('\u{2191}', hidden_above, false));
    let mut below =
        (max_cards > 0 && hidden_below > 0).then(|| count_label('\u{2193}', hidden_below, false));
    let above_on_top = above
        .as_ref()
        .is_some_and(|label| title.width() + label.width() < border_width);
    if let (false, Some(long_above), Some(long_below)) = (above_on_top, &above, &below) {
        if long_above.width() + long_below.width() > border_width {
            above = Some(count_label('\u{2191}', hidden_above, true));
            below = Some(count_label('\u{2193}', hidden_below, true));
        }
    }
    if let Some(above) = above {
        block = if above_on_top {
            block.title_top(above.right_aligned())
        } else {
            block.title_bottom(above)
        };
    }
    if let Some(below) = below {
        block = block.title_bottom(below.right_aligned());
    }
    frame.render_widget(block.title(title), area);

    if inner.height == 0 || inner.width == 0 || count == 0 {
        if count == 0 {
            let empty_msg = Line::from(Span::styled(
                "no issues",
                styles::dim_style().add_modifier(Modifier::ITALIC),
            ));
            frame.render_widget(Paragraph::new(empty_msg), inner);
        }
        return;
    }

    for (visible_idx, (_global_idx, issue)) in
        issues.iter().skip(hidden_above).take(max_cards).enumerate()
    {
        let card_y = inner.y + visible_idx as u16 * card_h;
        let card_area = Rect::new(inner.x, card_y, inner.width, card_h);
        let is_selected = is_selected_col && (hidden_above + visible_idx) == selected_row;
        let marked = project.marked_issues.contains(&issue.id.to_lowercase());

        let pr = project.pr_for(issue);
        let ctx = card::CardContext {
            issue,
            selected: is_selected,
            marked,
            session_alive: project
                .is_session_alive(&issue.session_name(&project.config.project_name)),
            agent_status: project.resolved_agent_status(issue),
            activity: project.resolved_activity(issue),
            git_status: project.worktree_status_for(issue),
            pr,
            project,
            ports: project.listening_ports_for(issue),
        };

        card::render_card(frame, &ctx, card_area, card_size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppState;
    use crate::test_support::{test_app, test_config, test_issue, test_issue_titled};

    fn column_rows(issue_count: usize, selected_row: usize, height: u16) -> Vec<String> {
        column_rows_at(40, issue_count, selected_row, height)
    }

    fn column_rows_at(
        width: u16,
        issue_count: usize,
        selected_row: usize,
        height: u16,
    ) -> Vec<String> {
        let issues = (1..=issue_count)
            .map(|n| test_issue(&format!("bork-{n}"), Column::Todo))
            .collect();
        let state = AppState {
            issues,
            ..AppState::default()
        };
        let mut project = Project::new(test_config(), state);
        project.cursor.rows[Column::Todo.index()] = selected_row;

        crate::ui::test_screen(width, height, |frame| {
            render_column(
                frame,
                &project,
                Column::Todo,
                frame.area(),
                true,
                CardSize::Full,
            )
        })
    }

    #[test]
    fn a_search_draws_only_the_matching_cards_and_counts_them() {
        use crate::test_support::test_issue_titled;
        let state = AppState {
            issues: vec![
                test_issue_titled("bork-1", "Fix login", Column::Todo),
                test_issue_titled("bork-2", "Add feature", Column::Todo),
                test_issue_titled("bork-3", "Fix crash", Column::Todo),
            ],
            ..AppState::default()
        };
        let mut app = App::new(test_config(), state);
        app.set_search_query("fix");

        let rows = crate::ui::test_screen(160, 30, |frame| {
            render_board(
                frame,
                app.project(),
                &app,
                frame.area(),
                CardSize::Full,
                true,
            )
        });
        let screen = rows.join("\n");

        assert!(screen.contains("bork-1"), "{screen}");
        assert!(screen.contains("bork-3"), "{screen}");
        assert!(!screen.contains("bork-2"), "{screen}");
        let shown = app.project().issues_in_column(Column::Todo).len();
        assert_eq!(shown, 2);
        assert!(screen.contains("(2)"), "{screen}");
    }

    #[test]
    fn selected_card_stays_visible_when_cards_fill_the_column_exactly() {
        // Inner height 28 fits exactly four full cards.
        let rows = column_rows(6, 4, 30);
        let text = rows.join("\n");
        for visible in ["bork-2", "bork-3", "bork-4", "bork-5"] {
            assert!(text.contains(visible), "{visible} missing:\n{text}");
        }
        assert!(!text.contains("bork-1 ") && !text.contains("bork-6"));
    }

    #[test]
    fn hidden_card_counts_sit_on_the_column_border() {
        let rows = column_rows(6, 4, 30);
        assert!(rows[0].contains("\u{2191} 1 more"), "{}", rows[0]);
        assert!(rows[29].contains("\u{2193} 1 more"), "{}", rows[29]);
        // The last card keeps its own bottom border.
        assert!(rows[28].starts_with("\u{2502}\u{2514}"), "{}", rows[28]);
    }

    #[test]
    fn both_counts_stay_readable_on_a_narrow_column() {
        // A quarter of an 80-column board: the long labels would overlap.
        let rows = column_rows_at(20, 6, 4, 30);
        assert!(!rows[0].contains('\u{2191}'), "{}", rows[0]);
        assert!(rows[29].contains(" \u{2191}1 "), "{}", rows[29]);
        assert!(rows[29].contains(" \u{2193}1 "), "{}", rows[29]);
    }

    #[test]
    fn no_counts_when_every_card_fits() {
        let text = column_rows(2, 0, 30).join("\n");
        assert!(!text.contains("more"), "{text}");
    }

    fn board_text(app: &App) -> String {
        crate::ui::test_screen(120, 12, |frame| {
            render_board(
                frame,
                app.project(),
                app,
                frame.area(),
                CardSize::Medium,
                true,
            )
        })
        .join("\n")
    }

    fn app_with_done_issue() -> App {
        test_app(vec![test_issue_titled(
            "bork-1",
            "Shipped thing",
            Column::Done,
        )])
    }

    #[test]
    fn collapsed_done_hides_its_cards() {
        let mut app = app_with_done_issue();
        assert!(board_text(&app).contains("Shipped thing"));

        app.toggle_collapse_done();

        let text = board_text(&app);
        assert!(!text.contains("Shipped thing"));
        assert!(text.contains(" Done "));
    }

    #[test]
    fn search_shows_cards_in_collapsed_done() {
        let mut app = app_with_done_issue();
        app.toggle_collapse_done();

        app.set_search_query("shipped");

        assert!(board_text(&app).contains("Shipped thing"));
    }
}
