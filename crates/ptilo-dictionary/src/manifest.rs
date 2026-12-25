use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::DictionaryError;

pub const DICT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteVersionEntry {
    pub revision: String,
    pub file_rel_path: String,
    pub sha256: String,
    pub row_count: usize,
    pub alias_count: usize,
    pub translation_count: usize,
    pub source_id: String,
    pub format: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteManifestEntry {
    pub site_namespace: String,
    pub active_rev: String,
    pub prev_rev: Option<String>,
    pub file_rel_path: String,
    pub sha256: String,
    pub row_count: usize,
    pub updated_at: i64,
    #[serde(default)]
    pub versions: Vec<SiteVersionEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryManifest {
    pub schema_version: u32,
    pub sites: BTreeMap<String, SiteManifestEntry>,
}

impl Default for DictionaryManifest {
    fn default() -> Self {
        Self {
            schema_version: DICT_SCHEMA_VERSION,
            sites: BTreeMap::new(),
        }
    }
}

pub fn manifest_path(dict_dir: &Path) -> std::path::PathBuf {
    dict_dir.join("manifest.json")
}

pub fn load_manifest(dict_dir: &Path) -> Result<DictionaryManifest, DictionaryError> {
    let path = manifest_path(dict_dir);
    if !path.exists() {
        return Ok(DictionaryManifest::default());
    }
    let bytes = fs::read(&path)?;
    if bytes.is_empty() {
        return Ok(DictionaryManifest::default());
    }
    let parsed: DictionaryManifest = serde_json::from_slice(&bytes)
        .map_err(|e| DictionaryError::InvalidData(format!("invalid dictionary manifest: {e}")))?;
    Ok(parsed)
}

pub fn save_manifest_atomic(
    dict_dir: &Path,
    manifest: &DictionaryManifest,
) -> Result<(), DictionaryError> {
    fs::create_dir_all(dict_dir)?;
    let target = manifest_path(dict_dir);
    let mut tmp = tempfile::NamedTempFile::new_in(dict_dir)?;
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|e| {
        DictionaryError::InvalidData(format!("serialize dictionary manifest failed: {e}"))
    })?;
    use std::io::Write;
    tmp.write_all(&bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&target)
        .map_err(|e| DictionaryError::Io(e.error))?;
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String, DictionaryError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}
