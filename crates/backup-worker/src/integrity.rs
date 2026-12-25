use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub backup_id: String,
    pub schema_version: String,
    pub backup_started_at: DateTime<Utc>,
    pub backup_completed_at: DateTime<Utc>,
    pub database_version: String,
    pub server_epochs: Value,
    pub context_versions: Value,
    pub files: Vec<FileEntry>,
    pub status: String,
}

pub fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((size, hex::encode(hasher.finalize())))
}

pub fn build_checksum_file(entries: &[FileEntry]) -> String {
    let mut lines = Vec::with_capacity(entries.len());
    for e in entries {
        lines.push(format!("{}  {}", e.sha256, e.path));
    }
    lines.sort();
    format!("{}\n", lines.join("\n"))
}

pub struct ManifestInput<'a> {
    pub backup_id: &'a str,
    pub started_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    pub database_version: &'a str,
    pub server_epochs: Value,
    pub context_versions: Value,
    pub relative_paths: &'a [String],
}

pub fn write_manifest_and_checksums(
    dir: &Path,
    input: ManifestInput<'_>,
) -> std::io::Result<(Manifest, String, u64)> {
    let mut files = Vec::with_capacity(input.relative_paths.len());
    let mut total_bytes = 0u64;
    for rel in input.relative_paths {
        let (size, sha256) = hash_file(&dir.join(rel))?;
        total_bytes += size;
        files.push(FileEntry {
            path: rel.clone(),
            size_bytes: size,
            sha256,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = Manifest {
        backup_id: input.backup_id.to_owned(),
        schema_version: "1.0".into(),
        backup_started_at: input.started_at,
        backup_completed_at: input.completed_at,
        database_version: input.database_version.to_owned(),
        server_epochs: input.server_epochs,
        context_versions: input.context_versions,
        files: files.clone(),
        status: "SUCCESS".into(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let manifest_sha = hex::encode(Sha256::digest(&manifest_bytes));
    std::fs::write(dir.join("manifest.json"), &manifest_bytes)?;
    total_bytes += manifest_bytes.len() as u64;

    let mut all_entries = files;
    all_entries.push(FileEntry {
        path: "manifest.json".into(),
        size_bytes: manifest_bytes.len() as u64,
        sha256: manifest_sha.clone(),
    });
    let checksum_text = build_checksum_file(&all_entries);
    std::fs::write(dir.join("checksum.sha256"), checksum_text.as_bytes())?;
    total_bytes += checksum_text.len() as u64;

    Ok((manifest, manifest_sha, total_bytes))
}
