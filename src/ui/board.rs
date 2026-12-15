use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::app::{App, CardSize, Project};
use crate::types::Column;
use crate::ui::card;
use crate::ui::card_facts::CardFacts;
use crate::ui::styles;
use crate::ui::theme::{HiddenCards, Theme};

const MIN_SWIMLANE_HEIGHT: u16 = 3;
/// Fits the " Done " title between the corners.
const COLLAPSED_COLUMN_WIDTH: u16 = 8;

/// How every column of a board is drawn.
struct BoardLook<'a> {
    theme: &'static dyn Theme,
    card_size: CardSize,
    search_query: &'a str,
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
    let look = BoardLook {
        theme: app.theme,
        card_size,
        search_query: project.filter.query(),
    };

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

        render_columns(frame, project, board_area, is_focused_lane, &look);
    } else {
        render_columns(frame, project, area, is_focused_lane, &look);
    }
}

fn render_columns(
    frame: &mut Frame,
    project: &Project,
    area: Rect,
    is_focused_lane: bool,
    look: &BoardLook,
) {
    let done_collapsed = project.filter.done_collapsed();
    let constraints = Column::ALL.map(|column| {
        if done_collapsed && column == Column::Done {
            Constraint::Length(COLLAPSED_COLUMN_WIDTH)
        } else {
            Constraint::Fill(1)
        }
    });
    let columns = Layout::horizontal(constraints)
        .spacing(look.theme.column_gap())
        .split(area);

    for (col_idx, column) in Column::ALL.iter().enumerate() {
        if done_collapsed && *column == Column::Done {
            let count = project.issues_in_column(*column).len();
            look.theme
                .render_collapsed_column(frame, &column.to_string(), count, columns[col_idx]);
            continue;
        }
        let is_selected_col = is_focused_lane && *column == project.cursor.column;
        render_column(
            frame,
            project,
            *column,
            columns[col_idx],
            is_selected_col,
            look,
        );
    }
}

fn render_column(
    frame: &mut Frame,
    project: &Project,
    column: Column,
    area: Rect,
    is_selected_col: bool,
    look: &BoardLook,
) {
    let theme = look.theme;
    let issues = project.issues_in_column(column);
    let count = issues.len();
    let selected_row = project.cursor.rows[column.index()];
    let contexts: Vec<card::CardContext> = issues
        .iter()
        .enumerate()
        .map(|(row, (_, issue))| card::CardContext {
            issue,
            selected: is_selected_col && row == selected_row,
            marked: project.marked_issues.contains(&issue.id.to_lowercase()),
            session_alive: project
                .is_session_alive(&issue.session_name(&project.config.project_name)),
            agent_status: project.resolved_agent_status(issue),
            activity: project.resolved_activity(issue),
            git_status: project.worktree_status_for(issue),
            ports: project.listening_ports_for(issue),
            search_query: look.search_query,
            facts: CardFacts::gather(project, issue, project.pr_for(issue)),
        })
        .collect();
    // Each card's height counts the gap below it.
    let heights: Vec<u16> = contexts
        .iter()
        .map(|ctx| theme.card_height(ctx, look.card_size) + theme.card_gap())
        .collect();

    let title = column.to_string();
    // The hidden-card counts never change the inner area, so the frame
    // without them says how much room the cards have.
    let inner = theme
        .column_block(
            &title,
            count,
            is_selected_col,
            HiddenCards::default(),
            area.width,
        )
        .inner(area);
    let shown = viewport(selected_row, &heights, inner.height);
    let hidden = shown.map_or(HiddenCards::default(), |(start, end)| HiddenCards {
        above: start,
        below: count - end,
    });
    frame.render_widget(
        theme.column_block(&title, count, is_selected_col, hidden, area.width),
        area,
    );

    if inner.height == 0 || inner.width == 0 || count == 0 {
        if count == 0 {
            theme.render_empty(frame, inner, is_selected_col);
        }
        return;
    }
    let Some((start, end)) = shown else {
        return;
    };

    let mut y = inner.y;
    for (ctx, height) in contexts[start..end].iter().zip(&heights[start..end]) {
        let card_h = height - theme.card_gap();
        theme.render_card(
            frame,
            ctx,
            Rect::new(inner.x, y, inner.width, card_h),
            look.card_size,
        );
        y += height;
    }
    let below_cards = y - theme.card_gap();
    theme.render_below_cards(
        frame,
        Rect::new(
            inner.x,
            below_cards,
            inner.width,
            inner.bottom() - below_cards,
        ),
        hidden.below,
    );
}

/// The rows of cards to draw, as `start..end`: back from the selected card
/// as far as cards fit in `room`, then forward from there to fill it. `None`
/// when not even the selected card fits.
fn viewport(selected: usize, heights: &[u16], room: u16) -> Option<(usize, usize)> {
    let selected = selected.min(heights.len().checked_sub(1)?);
    let mut start = selected + 1;
    let mut used = 0;
    while start > 0 && used + heights[start - 1] <= room {
        start -= 1;
        used += heights[start];
    }
    if start > selected {
        return None;
    }
    let mut end = start;
    let mut used = 0;
    while end < heights.len() && used + heights[end] <= room {
        used += heights[end];
        end += 1;
    }
    Some((start, end))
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
            let look = BoardLook {
                theme: &crate::ui::theme::Classic,
                card_size: CardSize::Full,
                search_query: "",
            };
            render_column(frame, &project, Column::Todo, frame.area(), true, &look)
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

    #[test]
    fn viewport_scrolls_just_far_enough_to_show_the_selected_card() {
        let heights = [7; 6];

        assert_eq!(viewport(0, &heights, 20), Some((0, 2)));
        assert_eq!(viewport(4, &heights, 20), Some((3, 5)));
        assert_eq!(viewport(5, &heights, 20), Some((4, 6)));
    }

    #[test]
    fn viewport_fits_cards_of_different_heights() {
        let heights = [3, 9, 3, 3, 9];

        assert_eq!(viewport(0, &heights, 12), Some((0, 2)));
        assert_eq!(viewport(3, &heights, 12), Some((2, 4)));
        assert_eq!(viewport(4, &heights, 12), Some((3, 5)));
    }

    #[test]
    fn viewport_is_empty_when_the_selected_card_does_not_fit() {
        assert_eq!(viewport(1, &[3, 9], 8), None);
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

    #[test]
    fn august_draws_collapsed_done_as_a_title_on_a_rule() {
        let mut app = app_with_done_issue();
        app.theme = &crate::ui::theme::August;
        app.toggle_collapse_done();

        let text = board_text(&app);
        let done: Vec<String> = text
            .lines()
            .map(|row| {
                let chars: Vec<char> = row.chars().collect();
                chars[chars.len() - 8..].iter().collect()
            })
            .collect();

        assert_eq!(done[0], " Done ──", "{text}");
        assert!(done.iter().all(|row| !row.contains('│')), "{text}");
        assert!(!text.contains("Shipped thing"), "{text}");
    }
}
