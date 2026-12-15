//! How the board looks: card shape and size, column frames and spacing.
//!
//! The board asks the active theme (`App.theme`) for everything it would
//! otherwise hardcode, so a theme can change the look without touching
//! layout, scrolling or the data cards are built from.
//!
//! Each theme lives in its own module in this directory. To add one, implement
//! `Theme` in a new module and give it a name in `THEMES`.

use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;

use crate::app::CardSize;
use crate::ui::card::CardContext;
use crate::ui::styles;

mod august;
mod classic;

pub use august::August;
pub use classic::Classic;

pub trait Theme {
    /// Rows `ctx`'s card takes, not counting the gap below it.
    fn card_height(&self, ctx: &CardContext, card_size: CardSize) -> u16;
    /// Blank rows between stacked cards.
    fn card_gap(&self) -> u16;
    /// Blank columns between neighbouring board columns.
    fn column_gap(&self) -> u16;
    /// The frame around a column, `width` columns wide, holding its title
    /// and the counts of cards scrolled out of view; cards go in its inner
    /// area, which the counts must not change.
    fn column_block(
        &self,
        title: &str,
        count: usize,
        selected: bool,
        hidden: HiddenCards,
        width: u16,
    ) -> Block<'static>;
    fn render_card(&self, frame: &mut Frame, ctx: &CardContext, area: Rect, card_size: CardSize);
    /// Draws a collapsed column in `area`: its title and card count only.
    fn render_collapsed_column(&self, frame: &mut Frame, title: &str, count: usize, area: Rect);
    /// Fills the rows under the last card shown, its gap first, when
    /// `hidden_below` cards follow it out of view.
    fn render_below_cards(&self, frame: &mut Frame, area: Rect, hidden_below: usize);
    /// Fills an empty column's inner area; `selected` when the cursor is in it.
    fn render_empty(&self, frame: &mut Frame, area: Rect, selected: bool);
}

/// Every theme, by the name the `theme` setting uses for it.
pub const THEMES: [(&str, &dyn Theme); 2] = [("classic", &Classic), ("august", &August)];

/// The theme the `theme` setting names, or `None` for an unknown name.
pub fn by_name(name: &str) -> Option<&'static dyn Theme> {
    THEMES
        .iter()
        .find(|(theme_name, _)| *theme_name == name)
        .map(|(_, theme)| *theme)
}

fn no_issues() -> Paragraph<'static> {
    Paragraph::new(Line::from(Span::styled(
        "no issues",
        styles::dim_style().add_modifier(Modifier::ITALIC),
    )))
}

/// A count of cards scrolled out of view, `↑ 3 more`, or `↑3` when `short`.
fn hidden_label(arrow: char, hidden: usize, short: bool) -> Line<'static> {
    let text = if short {
        format!(" {arrow}{hidden} ")
    } else {
        format!(" {arrow} {hidden} more ")
    };
    Line::styled(text, styles::dim_style())
}

/// Cards of a column scrolled out of view above and below the ones shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HiddenCards {
    pub above: usize,
    pub below: usize,
}
