//! Framework-independent multi-site tag dictionary Core for Ptilo.
//!
//! Enforces:
//! - Three-layer physical isolation (public read-only releases, cross-links, user/online DB)
//! - Five-concept separation (`raw_tag`, `canonical_tag`, `aliases`, `translations`, `description`)
//! - Strict namespace & CreatorArchive service isolation
//! - Zero-trust SQLite/JSONL/PO import with atomic release switching and rollback
//! - Remote tag guard preventing accidental upload of Chinese translations

pub mod cross_site;
pub mod fuzzy;
pub mod importer;
pub mod manifest;
pub mod models;
mod parsers;
mod query;
pub mod resolver;
pub mod schema;
pub mod store;
mod sync_state;

#[cfg(test)]
mod tests;

pub use cross_site::{CrossSiteBuildReport, CrossSiteLinkCard, CrossSiteResolution};
pub use importer::ImportOptions;
pub use manifest::{DictionaryManifest, SiteManifestEntry, SiteVersionEntry};
pub use models::{
    CrossLinkRecord, DictionaryStatusReport, ImportFormat, ImportReport, ObservedArchiveTagRecord,
    RemoteTagItemResult, RemoteTagItemStatus, RemoteTagResolutionMode, RemoteTagResolutionReport,
    ResolvedTagCard, TagTranslationEntry, TranslationSource, UserAliasRecord, UserOverrideRecord,
    canonical_category_token, normalize_category_tokens,
};
pub use store::{DictionaryError, DictionaryStore, normalize_site_scope};
