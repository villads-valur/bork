use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

use super::{hidden_label, no_issues, HiddenCards, Theme};
use crate::app::CardSize;
use crate::ui::card::{self, CardContext, CARD_HEIGHT, CARD_HEIGHT_MEDIUM};
use crate::ui::styles;

/// Fixed-height boxed cards in boxed columns.
pub struct Classic;

impl Theme for Classic {
    fn card_height(&self, _ctx: &CardContext, card_size: CardSize) -> u16 {
        match card_size {
            CardSize::Full => CARD_HEIGHT,
            CardSize::Medium => CARD_HEIGHT_MEDIUM,
        }
    }

    fn card_gap(&self) -> u16 {
        0
    }

    fn column_gap(&self) -> u16 {
        0
    }

    fn column_block(
        &self,
        title: &str,
        count: usize,
        selected: bool,
        hidden: HiddenCards,
        width: u16,
    ) -> Block<'static> {
        let title = Span::styled(
            format!(" {} ({}) ", title, count),
            styles::column_header_style(selected),
        );
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(styles::card_border_style(selected, false, false));

        // The hidden-card counts sit on the border, so they never take a row
        // from the cards.
        let border_width = width.saturating_sub(2) as usize;
        let mut above = (hidden.above > 0).then(|| hidden_label('\u{2191}', hidden.above, false));
        let mut below = (hidden.below > 0).then(|| hidden_label('\u{2193}', hidden.below, false));
        let above_on_top = above
            .as_ref()
            .is_some_and(|label| title.width() + label.width() < border_width);
        if let (false, Some(long_above), Some(long_below)) = (above_on_top, &above, &below) {
            if long_above.width() + long_below.width() > border_width {
                above = Some(hidden_label('\u{2191}', hidden.above, true));
                below = Some(hidden_label('\u{2193}', hidden.below, true));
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
        block.title(title)
    }

    fn render_card(&self, frame: &mut Frame, ctx: &CardContext, area: Rect, card_size: CardSize) {
        card::render_card(frame, ctx, area, card_size);
    }

    fn render_collapsed_column(&self, frame: &mut Frame, title: &str, count: usize, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(styles::card_border_style(false, false, false))
            .title(Span::styled(
                format!(" {title} "),
                styles::column_header_style(false),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let count_line =
            Line::from(Span::styled(count.to_string(), styles::dim_style())).centered();
        frame.render_widget(Paragraph::new(count_line), inner);
    }

    /// The count of cards below is on the column's bottom border already.
    fn render_below_cards(&self, _frame: &mut Frame, _area: Rect, _hidden_below: usize) {}

    fn render_empty(&self, frame: &mut Frame, area: Rect, _selected: bool) {
        frame.render_widget(no_issues(), area);
    }
}
