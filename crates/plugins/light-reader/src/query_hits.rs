//! Read the search criteria of the pane that owns the archive.
use skwir_core::app::App;
use skwir_plugin_search_pool::query_hits::{QueryTagFilter, parse_query_tags};

/// If the active pane in `app` is showing a native `query:` search with
/// concrete tag terms, return those tag filters.
pub(crate) fn active_query_tag_filter(app: &App) -> Option<QueryTagFilter> {
    active_query_tag_filter_in(app, None)
}

/// If the active pane (or `pane_id`) in `app` is showing a native `query:`
/// search with concrete tag terms, return those tag filters.
pub(crate) fn active_query_tag_filter_in(
    app: &App,
    pane_id: Option<skwir_core::workspace::PaneId>,
) -> Option<QueryTagFilter> {
    let ws = app.workspace.read();
    let loc = match pane_id {
        Some(id) => ws.pane(id)?.location()?,
        None => ws.active().location()?,
    };
    if &*loc.scheme != "query" {
        return None;
    }
    parse_query_tags(&loc.rest)
}
