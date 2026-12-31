//! Virtual `archive:` LocationProvider for browsing archive contents
//! (`.zip`, `.cbz`, `.rar`, `.cbr`, `.7z`, `.cb7`, `.lzh`, `.lha`) directly
//! inside the embedded Skwir workspace using `skwir-archive-worker`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use crossbeam_channel::Receiver;
use skwir_core::CancelToken;
use skwir_core::entry::{Entry, EntryId, EntryKind, FileId, Provenance, Value, keys};
use skwir_core::location::{
    Crumb, Failure, ListingError, ListingEvent, Location, LocationProvider, OpenContext,
    OpenLocation, Trail,
};
use skwir_core::scheduler::Priority;
use skwir_core::words::Words;
use skwir_platform::archive;
use skwir_platform::inspection::limits::Bounds;

use crate::rossi_penetration::natural_cmp;

pub const ARCHIVE_SCHEME: &str = "archive";

/// Build a canonical `archive:` location for an archive path and optional
/// normalized inner path (empty for archive root, forward-slash separated).
pub fn location_for_archive(archive_path: &Path, inner: &str) -> Location {
    let clean = normalize_inner(inner);
    if clean.is_empty() {
        Location::new(ARCHIVE_SCHEME, archive_path.to_string_lossy().into_owned())
    } else {
        Location::new(
            ARCHIVE_SCHEME,
            format!("{}!/{}", archive_path.to_string_lossy(), clean),
        )
    }
}

/// Parse `archive:<archive_path>` or `archive:<archive_path>!/<inner_path>`.
pub fn parse_archive_location(location: &Location) -> Option<(PathBuf, String)> {
    if location.scheme.as_ref() != ARCHIVE_SCHEME {
        return None;
    }
    if let Some((arch, sub)) = location.rest.split_once("!/") {
        Some((PathBuf::from(arch), normalize_inner(sub)))
    } else {
        Some((PathBuf::from(location.rest.as_str()), String::new()))
    }
}

pub fn normalize_inner(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn entry_id_for(archive_path: &Path, child_rel: &str, is_dir: bool) -> EntryId {
    let mut key = archive_path.to_string_lossy().into_owned();
    key.push_str(if is_dir { "!/d/" } else { "!/f/" });
    key.push_str(child_rel);
    EntryId {
        file: FileId::new(EntryId::PLACE_DEV, fnv1a64(key.as_bytes())),
        at: 0,
    }
}

pub struct ArchiveLocationProvider;

impl LocationProvider for ArchiveLocationProvider {
    fn scheme(&self) -> &str {
        ARCHIVE_SCHEME
    }

    fn title(&self, location: &Location) -> Option<Words> {
        let (archive_path, inner) = parse_archive_location(location)?;
        let label = if inner.is_empty() {
            archive_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| archive_path.display().to_string())
        } else {
            inner.rsplit('/').next().unwrap_or(&inner).to_string()
        };
        Some(Words::as_written(label))
    }

    fn trail(&self, location: &Location) -> Option<Trail> {
        let (archive_path, inner) = parse_archive_location(location)?;
        let archive_name = archive_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| archive_path.display().to_string());

        let mut crumbs = Vec::new();
        crumbs.push(Crumb::new(
            Words::as_written(archive_name),
            location_for_archive(&archive_path, ""),
        ));

        if !inner.is_empty() {
            let mut prefix = String::new();
            for seg in inner.split('/').filter(|s| !s.is_empty()) {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(seg);
                crumbs.push(Crumb::new(
                    Words::as_written(seg.to_string()),
                    location_for_archive(&archive_path, &prefix),
                ));
            }
        }

        Some(Trail {
            base: archive_path.parent().map(Path::to_path_buf),
            crumbs,
            filters: Vec::new(),
            toggles: Vec::new(),
            holds_places: true,
            one_folder: true,
            matches: false,
        })
    }

    fn icon(&self, _location: &Location) -> Option<&'static str> {
        Some("archive")
    }

    fn open(&self, location: &Location, ctx: OpenContext) -> Result<Arc<dyn OpenLocation>> {
        let Some((archive_path, inner_dir)) = parse_archive_location(location) else {
            bail!("invalid archive location: {location}");
        };

        let (sink, rx) = ctx.channel();
        let entry_locations = Arc::new(Mutex::new(HashMap::<EntryId, Location>::new()));
        let cancel = ctx.cancel.clone();

        let thread_locations = Arc::clone(&entry_locations);
        let thread_archive = archive_path.clone();
        let thread_inner = inner_dir.clone();
        let thread_cancel = cancel.clone();

        std::thread::Builder::new()
            .name("skwir-rossi-archive-list".into())
            .spawn(move || {
                match archive::list_within(&thread_archive, Bounds::WHOLE, &thread_cancel) {
                    Ok(listing) => {
                        let prefix = if thread_inner.is_empty() {
                            String::new()
                        } else {
                            format!("{thread_inner}/")
                        };

                        // Track direct child directories and files under `thread_inner`.
                        let mut dirs: BTreeMap<String, String> = BTreeMap::new();
                        let mut files: Vec<(String, String, i64)> = Vec::new();

                        for member in &listing.members {
                            let rel = normalize_inner(&member.name);
                            if rel.is_empty() {
                                continue;
                            }
                            if rel
                                .split('/')
                                .any(|s| s == "__MACOSX" || s.starts_with('.'))
                            {
                                continue;
                            }
                            let rest = if prefix.is_empty() {
                                rel.as_str()
                            } else if let Some(stripped) = rel.strip_prefix(&prefix) {
                                stripped
                            } else {
                                continue;
                            };
                            if rest.is_empty() {
                                continue;
                            }
                            if let Some((dir_name, _tail)) = rest.split_once('/') {
                                let child_rel = if prefix.is_empty() {
                                    dir_name.to_string()
                                } else {
                                    format!("{prefix}{dir_name}")
                                };
                                dirs.entry(dir_name.to_string()).or_insert(child_rel);
                            } else if member.directory {
                                let child_rel = if prefix.is_empty() {
                                    rest.to_string()
                                } else {
                                    format!("{prefix}{rest}")
                                };
                                dirs.entry(rest.to_string()).or_insert(child_rel);
                            } else {
                                let child_rel = if prefix.is_empty() {
                                    rest.to_string()
                                } else {
                                    format!("{prefix}{rest}")
                                };
                                files.push((rest.to_string(), child_rel, member.size.max(0)));
                            }
                        }

                        let mut dir_list: Vec<(String, String)> = dirs.into_iter().collect();
                        dir_list.sort_by(|a, b| natural_cmp(&a.0, &b.0));
                        files.sort_by(|a, b| natural_cmp(&a.0, &b.0));

                        let mut entries = Vec::with_capacity(dir_list.len() + files.len());
                        let mut loc_map = HashMap::with_capacity(dir_list.len() + files.len());

                        for (name, child_rel) in dir_list {
                            let id = entry_id_for(&thread_archive, &child_rel, true);
                            let entry = Entry::new(id, name, EntryKind::Directory);
                            loc_map.insert(id, location_for_archive(&thread_archive, &child_rel));
                            entries.push(entry);
                        }

                        for (name, child_rel, size) in files {
                            let id = entry_id_for(&thread_archive, &child_rel, false);
                            let mut entry = Entry::new(id, name, EntryKind::File);
                            entry.metadata.set(
                                keys::SIZE,
                                Value::UInt(size as u64),
                                Provenance::Plugin {
                                    name: Arc::from("rossi-archive"),
                                },
                            );
                            loc_map.insert(id, location_for_archive(&thread_archive, &child_rel));
                            entries.push(entry);
                        }

                        if let Ok(mut guard) = thread_locations.lock() {
                            *guard = loc_map;
                        }
                        if !entries.is_empty() {
                            sink.send(ListingEvent::Added(entries));
                        }
                        sink.send(ListingEvent::Complete);
                    }
                    Err(err) => {
                        sink.send(ListingEvent::Error(ListingError {
                            kind: Failure::Other,
                            message: Words::as_written(format!("Archive error: {err}")),
                            way_out: None,
                        }));
                    }
                }
            })?;

        Ok(Arc::new(OpenArchiveLocation {
            location: location.clone(),
            rx,
            cancel,
            entry_locations,
        }))
    }
}

struct OpenArchiveLocation {
    location: Location,
    rx: Receiver<ListingEvent>,
    cancel: CancelToken,
    entry_locations: Arc<Mutex<HashMap<EntryId, Location>>>,
}

impl OpenLocation for OpenArchiveLocation {
    fn location(&self) -> &Location {
        &self.location
    }

    fn events(&self) -> &Receiver<ListingEvent> {
        &self.rx
    }

    fn hydrate(&self, _ids: &[EntryId], _priority: Priority) {}

    fn refresh(&self) {}

    fn path_of(&self, _id: EntryId) -> Option<PathBuf> {
        None
    }

    fn location_of(&self, id: EntryId) -> Option<Location> {
        self.entry_locations.lock().ok()?.get(&id).cloned()
    }

    fn close(&self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_location_roundtrip() {
        let p = Path::new("/Volumes/Example/book.cbz");
        let root = location_for_archive(p, "");
        assert_eq!(root.scheme.as_ref(), "archive");
        assert_eq!(
            parse_archive_location(&root),
            Some((p.to_path_buf(), String::new()))
        );

        let sub = location_for_archive(p, "/ch1/001.jpg");
        assert_eq!(
            parse_archive_location(&sub),
            Some((p.to_path_buf(), "ch1/001.jpg".to_string()))
        );
    }
}
