//! Which cards a board shows.
//!
//! Each `Project` owns one `BoardFilter`, and `Project::issues_in_column` is
//! the only place that applies it. The board, the cursor and every action
//! read the cards through it, so they all see the board that is drawn.

/// The filters on a project's board. A card is shown when it passes all of
/// them.
#[derive(Debug, Default)]
pub struct BoardFilter {
    /// The search as typed. Set only through `App::set_search_query`, which
    /// gives every project the same search.
    query: String,
    /// `query` lowercased, which is what cards are matched against.
    needle: String,
    /// When set, the board shows only the connected component of links that
    /// contains this issue id (the anchor itself plus everything reachable
    /// through `linked_issues`). Cleared with the same key or Esc.
    pub linked_to: Option<String>,
    /// Show only cards that need their owner (see `attention_for`).
    pub needs_you: bool,
}

impl BoardFilter {
    /// The search as typed, for the search field and for highlighting.
    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn has_query(&self) -> bool {
        !self.query.is_empty()
    }

    pub(super) fn needle(&self) -> &str {
        &self.needle
    }

    pub(super) fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_string();
            self.needle = query.to_lowercase();
        }
    }
}
