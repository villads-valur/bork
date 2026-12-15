use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph};
use ratatui::Frame;

use super::{hidden_label, no_issues, HiddenCards, Theme};
use crate::app::CardSize;
use crate::ui::card::CardContext;
use crate::ui::styles;

mod card;

/// Cards sized to their content in rounded, faint frames, with the PR summary
/// in the bottom border; columns are a title on a rule, with room between.
pub struct August;

impl Theme for August {
    fn card_height(&self, ctx: &CardContext, card_size: CardSize) -> u16 {
        card::card_height(ctx, card_size)
    }

    fn card_gap(&self) -> u16 {
        1
    }

    fn column_gap(&self) -> u16 {
        3
    }

    fn column_block(
        &self,
        title: &str,
        count: usize,
        selected: bool,
        hidden: HiddenCards,
        width: u16,
    ) -> Block<'static> {
        let title_style = if selected {
            Style::default()
                .fg(styles::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            styles::column_header_style(false)
        };
        let rule_style = if selected {
            Style::default().fg(styles::ACCENT)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let title = Line::from(vec![
            Span::styled(format!(" {title} "), title_style),
            Span::styled(format!("{count} "), styles::dim_style()),
        ]);
        // A title on a rule, not a frame: the cards carry frames of their
        // own, and boxes inside boxes make the board busy. The count of cards
        // above goes on the rule; the count below goes under the last card
        // (`render_below_cards`), since a column has no bottom border here.
        let mut block = Block::default()
            .borders(Borders::TOP)
            .border_style(rule_style)
            .padding(Padding::top(1));
        if hidden.above > 0 {
            let room = (width as usize).saturating_sub(title.width());
            let long = hidden_label('\u{2191}', hidden.above, false);
            let label = if long.width() < room {
                long
            } else {
                hidden_label('\u{2191}', hidden.above, true)
            };
            block = block.title_top(label.right_aligned());
        }
        block.title(title)
    }

    fn render_card(&self, frame: &mut Frame, ctx: &CardContext, area: Rect, card_size: CardSize) {
        card::render_card(frame, ctx, area, card_size);
    }

    /// A title on a rule like the other columns, with the count under it.
    fn render_collapsed_column(&self, frame: &mut Frame, title: &str, count: usize, area: Rect) {
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(Color::DarkGray))
            .padding(Padding::top(1))
            .title(Span::styled(
                format!(" {title} "),
                styles::column_header_style(false),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let count_line = Line::styled(count.to_string(), styles::dim_style()).centered();
        frame.render_widget(Paragraph::new(count_line), inner);
    }

    /// Right under the last card, in its gap: cards are short, so the
    /// column's foot can be far below them.
    fn render_below_cards(&self, frame: &mut Frame, area: Rect, hidden_below: usize) {
        if hidden_below == 0 || area.height == 0 {
            return;
        }
        let row = Rect { height: 1, ..area };
        frame.render_widget(
            Paragraph::new(hidden_label('\u{2193}', hidden_below, false)),
            row,
        );
    }

    fn render_empty(&self, frame: &mut Frame, area: Rect, selected: bool) {
        if !selected {
            frame.render_widget(no_issues(), area);
            return;
        }
        // The column rule alone is easy to miss, so the cursor gets a card
        // to sit on, framed like a selected card.
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(styles::card_border_style(true, false, false))
            .padding(Padding::horizontal(1));
        let card = Rect {
            height: area.height.min(3),
            ..area
        };
        frame.render_widget(no_issues().block(block), card);
    }
}
