use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use tagspaces_indexer::{
    IndexStore, QueryOptions, ScanOptions, SortBy, canonical_root_string, parse_rating_half,
    scan_root, verify_root,
};

#[derive(Debug, Parser)]
#[command(
    name = "skwir-index",
    version,
    about = "TagSpaces-compatible incremental indexer & query CLI for Skwir"
)]
struct Cli {
    /// SQLite index database path (defaults to ~/.freya/skwir/library_index.sqlite).
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SortArg {
    Path,
    Mtime,
    Size,
    Rating,
}

impl From<SortArg> for SortBy {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Path => Self::Path,
            SortArg::Mtime => Self::Mtime,
            SortArg::Size => Self::Size,
            SortArg::Rating => Self::Rating,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Incrementally scan one or more external root directories.
    Scan {
        /// Root directories to index.
        #[arg(required = true)]
        roots: Vec<PathBuf>,
        /// Enable read-only virtual indexing of ZIP/CBZ archive members.
        #[arg(long)]
        archives: bool,
        /// Extract lightweight ComicInfo.xml metadata inside archives (requires --archives).
        #[arg(long)]
        archive_meta: bool,
        /// Extract full-text content from small plain-text files when emitting TSI.
        #[arg(long)]
        fulltext: bool,
        /// Emit standard TagSpaces .ts/tsi.json (physical entries only).
        #[arg(long)]
        emit_tsi: bool,
        /// Ignore watermarks and force a full rebuild.
        #[arg(long)]
        force: bool,
        /// Additional ignore patterns (repeatable).
        #[arg(long = "ignore")]
        ignore_patterns: Vec<String>,
    },
    /// Query indexed files, tags, ratings, and optional read-only archive members.
    Query {
        /// Indexed root directory.
        root: PathBuf,
        /// Mixed query string (+tag, -tag, |tag, bare keywords).
        #[arg(short = 'q', long = "query", default_value = "")]
        query: String,
        /// Comma-separated extension filter (e.g. avif,png,cbz).
        #[arg(long)]
        ext: Option<String>,
        /// Minimum star rating (0.5..=5.0).
        #[arg(long)]
        min_rating: Option<f64>,
        /// Include read-only archive virtual members in results.
        #[arg(long)]
        archives: bool,
        /// Maximum results to return.
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Pagination offset.
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Sort order.
        #[arg(long, value_enum, default_value_t = SortArg::Path)]
        sort: SortArg,
    },
    /// Display tag frequency statistics and root counts.
    Stats {
        /// Indexed root directory.
        root: PathBuf,
        /// Optional tag namespace prefix filter (e.g. artist:).
        #[arg(long)]
        prefix: Option<String>,
        /// Maximum number of top tags to show.
        #[arg(long, default_value_t = 50)]
        top: usize,
        /// Show archive and virtual member counts.
        #[arg(long)]
        include_archives: bool,
    },
    /// Read-only verification of .ts/ sidecars, tsi.json, and index consistency.
    Verify {
        /// Root directory to verify.
        root: PathBuf,
    },
}

fn default_db_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".freya/skwir/library_index.sqlite")
}

fn open_store(db: Option<&Path>) -> Result<IndexStore> {
    let path = db.map(Path::to_path_buf).unwrap_or_else(default_db_path);
    IndexStore::open(&path)
}

fn run(cli: Cli) -> Result<String> {
    let mut store = open_store(cli.db.as_deref())?;
    match cli.command {
        Commands::Scan {
            roots,
            archives,
            archive_meta,
            fulltext,
            emit_tsi,
            force,
            ignore_patterns,
        } => {
            let opts = ScanOptions {
                archives,
                archive_meta,
                fulltext,
                emit_tsi,
                force,
                ignore_patterns,
            };
            let mut reports = Vec::with_capacity(roots.len());
            for root in &roots {
                reports.push(scan_root(&mut store, root, &opts)?);
            }
            if cli.json {
                Ok(serde_json::to_string_pretty(&reports)?)
            } else {
                let mut lines = Vec::new();
                for r in reports {
                    lines.push(format!(
                        "{}: dirs={} skipped={} upserted={} removed={} archives={} members={} tsi={} ({}ms)",
                        r.root_path,
                        r.dirs_scanned,
                        r.dirs_skipped,
                        r.entries_upserted,
                        r.entries_removed,
                        r.archives_scanned,
                        r.members_indexed,
                        r.tsi_emitted,
                        r.elapsed_ms
                    ));
                }
                Ok(lines.join("\n"))
            }
        }
        Commands::Query {
            root,
            query,
            ext,
            min_rating,
            archives,
            limit,
            offset,
            sort,
        } => {
            let root_key = canonical_root_string(&root)?;
            let root_id = store
                .get_root_id(&root_key)?
                .with_context(|| format!("root has not been indexed yet: {root_key}"))?;
            let extensions = ext
                .map(|s| s.split(',').map(str::to_owned).collect())
                .unwrap_or_default();
            let min_rating_half = min_rating
                .and_then(|v| serde_json::Number::from_f64(v).map(serde_json::Value::Number))
                .and_then(|v| parse_rating_half(Some(&v)));
            let hits = store.query(
                root_id,
                &QueryOptions {
                    query,
                    extensions,
                    min_rating_half,
                    include_archives: archives,
                    limit,
                    offset,
                    sort: sort.into(),
                },
            )?;
            if cli.json {
                Ok(serde_json::to_string_pretty(&hits)?)
            } else {
                let lines: Vec<String> = hits
                    .iter()
                    .map(|h| {
                        let kind = if h.is_virtual {
                            "[arc]"
                        } else if h.is_dir {
                            "[dir]"
                        } else {
                            "[file]"
                        };
                        let tags = if h.tags.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", h.tags.join(", "))
                        };
                        format!("{kind} {}{tags}", h.path)
                    })
                    .collect();
                Ok(lines.join("\n"))
            }
        }
        Commands::Stats {
            root,
            prefix,
            top,
            include_archives,
        } => {
            let root_key = canonical_root_string(&root)?;
            let root_id = store
                .get_root_id(&root_key)?
                .with_context(|| format!("root has not been indexed yet: {root_key}"))?;
            let stats = store.stats(root_id, &root_key, prefix.as_deref(), top)?;
            if cli.json {
                Ok(serde_json::to_string_pretty(&stats)?)
            } else {
                let mut lines = vec![format!(
                    "root: {} | entries={} (files={}, dirs={})",
                    stats.root_path, stats.total_entries, stats.total_files, stats.total_dirs
                )];
                if include_archives {
                    lines.push(format!(
                        "archives={} | indexed_members={}",
                        stats.total_archives, stats.total_archive_members
                    ));
                }
                for t in &stats.top_tags {
                    lines.push(format!("  {:>6}  {}", t.count, t.tag));
                }
                Ok(lines.join("\n"))
            }
        }
        Commands::Verify { root } => {
            let report = verify_root(&store, &root)?;
            if cli.json {
                Ok(serde_json::to_string_pretty(&report)?)
            } else {
                Ok(format!(
                    "{}: orphans={} corrupt={} missing_indexed={} tsi_exists={} tsi_entries={:?}",
                    report.root_path,
                    report.orphan_sidecars.len(),
                    report.corrupt_sidecars.len(),
                    report.missing_indexed_paths.len(),
                    report.tsi_exists,
                    report.tsi_entry_count
                ))
            }
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let out = run(cli)?;
    if !out.is_empty() {
        println!("{out}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn cli_end_to_end_scan_query_stats_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        let db = tmp.path().join("idx.sqlite");
        fs::create_dir_all(root.join(".ts")).unwrap();
        fs::write(root.join("hero.avif"), b"img").unwrap();
        fs::write(
            root.join(".ts/hero.avif.json"),
            r#"{"tags":[{"title":"artist:skadi"},{"title":"general:solo"}],"rating":4.5}"#,
        )
        .unwrap();

        let cbz = root.join("vol01.cbz");
        {
            let f = fs::File::create(&cbz).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("001.avif", SimpleFileOptions::default()).unwrap();
            zw.write_all(b"page1").unwrap();
            zw.finish().unwrap();
        }
        fs::write(
            root.join(".ts/vol01.cbz.json"),
            r#"{"tags":[{"title":"artist:skadi"}]}"#,
        )
        .unwrap();

        // 1. Scan with archives + emit_tsi
        let scan_cli = Cli::try_parse_from([
            "skwir-index",
            "--db",
            db.to_str().unwrap(),
            "--json",
            "scan",
            root.to_str().unwrap(),
            "--archives",
            "--emit-tsi",
        ])
        .unwrap();
        let scan_out = run(scan_cli).unwrap();
        let scan_json: serde_json::Value = serde_json::from_str(&scan_out).unwrap();
        assert_eq!(scan_json[0]["archives_scanned"], 1);
        assert_eq!(scan_json[0]["members_indexed"], 1);
        assert_eq!(scan_json[0]["tsi_emitted"], true);

        // 2. Query with --archives
        let query_cli = Cli::try_parse_from([
            "skwir-index",
            "--db",
            db.to_str().unwrap(),
            "--json",
            "query",
            root.to_str().unwrap(),
            "-q",
            "+artist:skadi 001",
            "--archives",
        ])
        .unwrap();
        let query_out = run(query_cli).unwrap();
        let hits: serde_json::Value = serde_json::from_str(&query_out).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["path"], "vol01.cbz!/001.avif");
        assert_eq!(hits[0]["is_virtual"], true);

        // 3. Stats with --prefix artist:
        let stats_cli = Cli::try_parse_from([
            "skwir-index",
            "--db",
            db.to_str().unwrap(),
            "--json",
            "stats",
            root.to_str().unwrap(),
            "--prefix",
            "artist:",
        ])
        .unwrap();
        let stats_out = run(stats_cli).unwrap();
        let stats_json: serde_json::Value = serde_json::from_str(&stats_out).unwrap();
        assert_eq!(stats_json["top_tags"][0]["tag"], "artist:skadi");
        assert_eq!(stats_json["top_tags"][0]["count"], 2);

        // 4. Verify
        let verify_cli = Cli::try_parse_from([
            "skwir-index",
            "--db",
            db.to_str().unwrap(),
            "--json",
            "verify",
            root.to_str().unwrap(),
        ])
        .unwrap();
        let verify_out = run(verify_cli).unwrap();
        let verify_json: serde_json::Value = serde_json::from_str(&verify_out).unwrap();
        assert_eq!(verify_json["tsi_exists"], true);
        assert_eq!(verify_json["tsi_entry_count"], 2);
    }
}
