//! Which cards a board shows.
//!
//! Each `Project` owns one `BoardFilter`, and `Project::issues_in_column` is
//! the only place that applies it. The board, the cursor and every action
//! read the cards through it, so they all see the board that is drawn.

/// The filters on a project's board. A card is shown when it passes all of
/// them.
#[derive(Debug, Default)]
pub struct BoardFilter {
    /// The search as typed. Private, because every project has the same
    /// search: `App` sets it on all of them (`App::set_search_query`).
    query: String,
    /// When set, the board shows only the connected component of links that
    /// contains this issue id (the anchor itself plus everything reachable
    /// through `linked_issues`). Cleared with the same key or Esc.
    pub linked_to: Option<String>,
    /// Show only cards that need their owner (see `attention_for`).
    pub needs_you: bool,
    /// Fold the Done column away. The same on every project, so swimlanes
    /// stay aligned (`App::toggle_collapse_done`).
    pub collapse_done: bool,
}

impl BoardFilter {
    /// A search unfolds Done, so matches there still show.
    pub fn done_collapsed(&self) -> bool {
        self.collapse_done && self.query.is_empty()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub(super) fn set_query(&mut self, query: &str) {
        self.query = query.to_string();
    }
}
