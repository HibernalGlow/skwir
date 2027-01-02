# Made from the code by `just words` (tools/words/extract.py): never edit by hand.

query_clear_folds = Clear all saved groups

query_edit_folds = Edit folded groups

query_fold_incompatible = The grouping differs. Clear the saved groups before changing the grouping.

query_remove_bucket = Remove parent group { $name }

query_remove_folder_fold = Remove folder fold { $name }

query_remove_label_fold = Remove group fold { $name }

search_pool_context_new = Save this folder as incremental search preset…

search_pool_default_name = Search preset

search_pool_delete_description = Remove a search preset and its cached items from the local SQLite pool

search_pool_delete_title = Delete incremental search preset

search_pool_edit_folds = Edit incremental preset groups

search_pool_edit_folds_description = Change saved folds without rebuilding the search index

search_pool_empty_body = Press F5 or right-click the sidebar preset to refresh.

search_pool_empty_name = Preset name cannot be empty

search_pool_empty_title = No matches in this search preset yet

search_pool_folds_failed = Could not save folded groups: { $error }

search_pool_folds_saved = Updated folded groups

search_pool_list_description = Return all incremental search presets with item counts and preview summaries

search_pool_list_title = List incremental search presets

search_pool_matched_hits_description = Return the ordered archive member paths matching the active search preset

search_pool_matched_hits_title = Get matched archive pages

search_pool_matched_only = Send only matching pages to Reader

search_pool_matched_only_tip = When opening an archive with page matches, send only those pages to the reader.

search_pool_menu_delete = Delete search preset

search_pool_menu_rebuild = Force full rebuild

search_pool_menu_refresh = Refresh incrementally

search_pool_menu_rename = Rename…

search_pool_new_accept = Save and collect

search_pool_new_placeholder = e.g. tag:fav ext:avif,png cover

search_pool_new_prompt = New incremental search preset (supports tag:, -tag:, ext:, keywords)

search_pool_no_root = Unable to determine search root folder

search_pool_open_folded = Open incremental preset with folded groups

search_pool_open_folded_description = Restore the saved groups when opening an incremental search preset

search_pool_pin_hits = Pin and highlight matched pages

search_pool_pin_hits_tip = Show matching pages first in archive previews and mark their original page numbers with a star.

search_pool_plugin_description = Persist saved searches into a local SQLite incremental pool with per-page archive tag matching, temporary matched covers, and lightweight directory-watermark refreshes

search_pool_plugin_title = Incremental Search Pool

search_pool_record_opened_description = Remember the last opened file and current sort order for the active search preset

search_pool_record_opened_title = Record last opened file in search preset

search_pool_refresh_description = Incrementally refresh one or all search presets using directory mtime watermarks

search_pool_refresh_title = Refresh incremental search pool

search_pool_rename_accept = Rename

search_pool_rename_description = Change the sidebar display name of an incremental search preset

search_pool_rename_placeholder = New preset name

search_pool_rename_prompt = Rename search preset { $name }

search_pool_rename_title = Rename incremental search preset

search_pool_resume_apply_description = Optionally restore the saved sort order and jump to the last opened file

search_pool_resume_apply_title = Apply resume jump

search_pool_resume_cancel = Cancel

search_pool_resume_dismiss = Dismiss

search_pool_resume_dismiss_description = Close the active search preset resume prompt without jumping

search_pool_resume_dismiss_title = Dismiss search preset resume prompt

search_pool_resume_jump = Jump to file

search_pool_resume_jump_description = Jump to the last opened file in the search preset, prompting again if the sort order differs

search_pool_resume_jump_title = Jump to last opened file in search preset

search_pool_resume_keep_sort = Keep current sort & jump

search_pool_resume_prompt_description = Show a quiet prompt to jump to the last opened file in the active search preset

search_pool_resume_prompt_title = Offer jumping to last opened file

search_pool_resume_question = Continue from { $file } in { $preset }?

search_pool_resume_restore_sort = Restore sort & jump

search_pool_resume_sort_changed = Sort order changed (was { $saved }, now { $current }). Restore previous sort before jumping to { $file }?

search_pool_save_description = Save or update a local SQLite incremental search preset (supports tag:, -tag:, ext:, and keywords) and trigger a refresh

search_pool_save_title = Save incremental search preset

search_pool_saved_notice = Saved incremental search preset { $name } and started updating

search_pool_setting_archive_cache = Cache archive members in SQLite

search_pool_setting_archive_cache_description = Persist scanned archive image lists and directory watermarks in search_pools.sqlite for faster query: tag searches.

search_pool_setting_inner_page_discovery = Discover untagged archives by inner pages

search_pool_setting_inner_page_discovery_description = Surface cached archives in query: tag searches even when the outer archive itself has no matching tag.

search_pool_setting_matched_covers = Use matched page as archive cover

search_pool_setting_matched_covers_description = Extract a temporary thumbnail of the first matched page when an archive hits a query: tag search.

search_pool_setting_resume_prompt = Offer to resume last opened file

search_pool_setting_resume_prompt_description = Show a quiet prompt to jump back to the last opened file when reopening a search preset or query.

search_pool_sidebar_new = New incremental search preset…

search_pool_toggle_description = Toggle one of the incremental search pool feature switches

search_pool_toggle_title = Toggle search-pool feature
