//! Pure-Rust TagSpaces-compatible incremental indexer with read-only archive member extension.
//!
//! Architecture boundaries:
//! - Source of Truth (SoT): `.ts/<file>.<ext>.json`, `.ts/tsm.json`, filename `[tag]`, optional `.ts/tsl.json`.
//! - TagSpaces Interop Layer: optional `.ts/tsi.json` (strictly physical entries, never virtual archive paths)
//!   and optional `.ts/tsft.jsonl`.
//! - Skwir Runtime Query & Extension Layer: SQLite inverted index + opt-in read-only `archive_members`.

pub mod archive;
pub mod export;
pub mod parser;
pub mod scanner;
pub mod store;

pub use archive::{ArchiveMember, format_virtual_path, is_supported_archive_ext, scan_zip_members};
pub use export::{VerifyReport, emit_tsft_jsonl, emit_tsi_json, verify_root};
pub use parser::{
    ParsedMetadata, ParsedTag, RATING_HALF_MAX, TagLibraryGroup, TagSource, load_entry_metadata,
    load_tag_library, normalize_tag, parse_filename_tags, parse_rating_half, rating_half_to_json,
};
pub use scanner::{
    ScanOptions, ScanReport, canonical_root_string, scan_root, scan_root_with_cancel,
};
pub use store::{
    IndexStore, ParsedQuery, QueryHit, QueryOptions, RootStats, RootStatus, SortBy, StoredEntry,
    TagStat, parse_query_expr,
};
