use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum half-star rating value (5.0 stars = 10 half-stars), matching `tagspaces_rating.patch`.
pub const RATING_HALF_MAX: i64 = 10;

/// Origin of a parsed tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TagSource {
    Sidecar,
    Filename,
}

impl TagSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sidecar => "sidecar",
            Self::Filename => "filename",
        }
    }
}

/// Normalized tag ready for indexing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTag {
    pub tag_raw: String,
    pub tag_norm: String,
    pub namespace: String,
    pub source: TagSource,
    pub color: Option<String>,
}

/// Parsed TagSpaces metadata for a file or folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMetadata {
    pub sidecar_id: Option<String>,
    pub description: Option<String>,
    pub rating_half: Option<i64>,
    pub tags: Vec<ParsedTag>,
    pub sidecar_corrupt: bool,
}

/// Optional location-level tag library (`.ts/tsl.json`) group summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagLibraryGroup {
    pub title: String,
    pub color: Option<String>,
    pub tags: Vec<String>,
}

/// Normalize a tag string and split optional `namespace:name` prefix.
pub fn normalize_tag(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm = trimmed.to_lowercase();
    let namespace = norm
        .split_once(':')
        .map(|(ns, _)| ns.to_owned())
        .unwrap_or_default();
    Some((trimmed.to_owned(), norm, namespace))
}

/// Convert a TagSpaces JSON `rating` value (`0.5..=5.0`) into half-star integer (`1..=10`).
pub fn parse_rating_half(value: Option<&Value>) -> Option<i64> {
    let v = value?.as_f64()?;
    if !v.is_finite() || v <= 0.0 || v > 5.0 {
        return None;
    }
    let half = (v * 2.0).round() as i64;
    (1..=RATING_HALF_MAX).contains(&half).then_some(half)
}

/// Format half-star integer (`1..=10`) back to JSON number (`4` or `3.5`).
pub fn rating_half_to_json(rating_half: i64) -> Option<Value> {
    if !(1..=RATING_HALF_MAX).contains(&rating_half) {
        return None;
    }
    if rating_half % 2 == 0 {
        Some(Value::from(rating_half / 2))
    } else {
        Some(Value::from(rating_half as f64 / 2.0))
    }
}

/// Parse TagSpaces filename-embedded tags: `title [tag1 tag2].ext` or `folder [tag1 tag2]`.
pub fn parse_filename_tags(file_name: &str, is_dir: bool) -> Vec<ParsedTag> {
    let stem = if is_dir {
        file_name
    } else {
        match file_name.rfind('.') {
            Some(idx) if idx > 0 => &file_name[..idx],
            _ => file_name,
        }
    };
    let Some(close) = stem.rfind(']') else {
        return Vec::new();
    };
    // TagSpaces requires the bracket block to sit at the end of the stem (modulo trailing spaces).
    if !stem[close + 1..].trim().is_empty() {
        return Vec::new();
    }
    let Some(open) = stem[..close].rfind('[') else {
        return Vec::new();
    };
    let inside = &stem[open + 1..close];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in inside.split_whitespace() {
        if let Some((tag_raw, tag_norm, namespace)) = normalize_tag(token)
            && seen.insert(tag_norm.clone())
        {
            out.push(ParsedTag {
                tag_raw,
                tag_norm,
                namespace,
                source: TagSource::Filename,
                color: None,
            });
        }
    }
    out
}

/// Parse a TagSpaces sidecar JSON value (`.ts/<file>.<ext>.json` or `.ts/tsm.json`).
pub fn parse_sidecar_value(json: &Value) -> ParsedMetadata {
    let Some(obj) = json.as_object() else {
        return ParsedMetadata {
            sidecar_corrupt: true,
            ..Default::default()
        };
    };
    let sidecar_id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let rating_half = parse_rating_half(obj.get("rating"));

    let mut seen = HashSet::new();
    let mut tags = Vec::new();
    if let Some(arr) = obj.get("tags").and_then(Value::as_array) {
        for item in arr {
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| item.as_str());
            let Some(raw) = title else { continue };
            let Some((tag_raw, tag_norm, namespace)) = normalize_tag(raw) else {
                continue;
            };
            if seen.insert(tag_norm.clone()) {
                let color = item
                    .get("color")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                tags.push(ParsedTag {
                    tag_raw,
                    tag_norm,
                    namespace,
                    source: TagSource::Sidecar,
                    color,
                });
            }
        }
    }

    ParsedMetadata {
        sidecar_id,
        description,
        rating_half,
        tags,
        sidecar_corrupt: false,
    }
}

/// Read and merge TagSpaces sidecar metadata with filename-embedded tags.
/// Never writes to disk.
pub fn load_entry_metadata(
    entry_path: &Path,
    file_name: &str,
    is_dir: bool,
) -> ParsedMetadata {
    let sidecar_path = if is_dir {
        entry_path.join(".ts").join("tsm.json")
    } else {
        match entry_path.parent() {
            Some(parent) => parent.join(".ts").join(format!("{file_name}.json")),
            None => return ParsedMetadata::default(),
        }
    };

    let mut meta = if sidecar_path.is_file() {
        match fs::read(&sidecar_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            Some(json) => parse_sidecar_value(&json),
            None => ParsedMetadata {
                sidecar_corrupt: true,
                ..Default::default()
            },
        }
    } else {
        ParsedMetadata::default()
    };

    // Merge filename tags after sidecar tags (sidecar takes precedence on color/casing).
    let mut seen: HashSet<String> = meta.tags.iter().map(|t| t.tag_norm.clone()).collect();
    for ftag in parse_filename_tags(file_name, is_dir) {
        if seen.insert(ftag.tag_norm.clone()) {
            meta.tags.push(ftag);
        }
    }
    meta
}

/// Optionally read `<root>/.ts/tsl.json` tag library groups.
pub fn load_tag_library(root: &Path) -> Vec<TagLibraryGroup> {
    let path = root.join(".ts").join("tsl.json");
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(groups) = json.get("tagGroups").and_then(Value::as_array) else {
        return Vec::new();
    };
    groups
        .iter()
        .filter_map(|g| {
            let title = g.get("title")?.as_str()?.trim().to_owned();
            if title.is_empty() {
                return None;
            }
            let color = g
                .get("color")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let tags = g
                .get("children")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.get("title").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some(TagLibraryGroup { title, color, tags })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_sidecar_and_filename_tags_with_dedup_and_rating() {
        let tmp = tempfile::tempdir().unwrap();
        let ts_dir = tmp.path().join(".ts");
        fs::create_dir_all(&ts_dir).unwrap();
        let name = "cover [Blue_Hair artist:foo].png";
        let file = tmp.path().join(name);
        fs::write(&file, b"img").unwrap();
        fs::write(
            ts_dir.join(format!("{name}.json")),
            json!({
                "id": "entry-1",
                "description": "Hero cover",
                "rating": 4.5,
                "tags": [
                    { "title": "blue_hair", "color": "#4488ff" },
                    { "title": "character:skadi" }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let meta = load_entry_metadata(&file, name, false);
        assert!(!meta.sidecar_corrupt);
        assert_eq!(meta.sidecar_id.as_deref(), Some("entry-1"));
        assert_eq!(meta.description.as_deref(), Some("Hero cover"));
        assert_eq!(meta.rating_half, Some(9));
        let norms: Vec<&str> = meta.tags.iter().map(|t| t.tag_norm.as_str()).collect();
        assert_eq!(norms, vec!["blue_hair", "character:skadi", "artist:foo"]);
        assert_eq!(meta.tags[0].source, TagSource::Sidecar);
        assert_eq!(meta.tags[0].color.as_deref(), Some("#4488ff"));
        assert_eq!(meta.tags[2].source, TagSource::Filename);
        assert_eq!(meta.tags[2].namespace, "artist");
    }

    #[test]
    fn parses_folder_tsm_and_handles_corrupt_sidecar_gracefully() {
        let tmp = tempfile::tempdir().unwrap();
        let album = tmp.path().join("album");
        fs::create_dir_all(album.join(".ts")).unwrap();
        fs::write(
            album.join(".ts/tsm.json"),
            r#"{"tags":[{"title":"copyright:original"}],"rating":5}"#,
        )
        .unwrap();
        let folder_meta = load_entry_metadata(&album, "album", true);
        assert_eq!(folder_meta.rating_half, Some(10));
        assert_eq!(folder_meta.tags.len(), 1);
        assert_eq!(folder_meta.tags[0].namespace, "copyright");

        let bad_file = album.join("broken.avif");
        fs::write(&bad_file, b"x").unwrap();
        fs::write(album.join(".ts/broken.avif.json"), b"{not valid json").unwrap();
        let bad_meta = load_entry_metadata(&bad_file, "broken.avif", false);
        assert!(bad_meta.sidecar_corrupt);
        assert!(bad_meta.tags.is_empty());

        assert_eq!(parse_rating_half(Some(&json!(0))), None);
        assert_eq!(parse_rating_half(Some(&json!(5.5))), None);
        assert_eq!(parse_rating_half(Some(&json!(-1))), None);
    }
}
