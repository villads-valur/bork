//! How the board looks: card shape and size, column frames and spacing.
//!
//! The board asks the active theme (`App.theme`) for everything it would
//! otherwise hardcode, so a theme can change the look without touching
//! layout, scrolling or the data cards are built from.
//!
//! Each theme lives in its own file in this directory.

use ratatui::layout::Rect;
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::app::CardSize;
use crate::ui::card::CardContext;

mod classic;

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
}

/// Cards of a column scrolled out of view above and below the ones shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HiddenCards {
    pub above: usize,
    pub below: usize,
}
