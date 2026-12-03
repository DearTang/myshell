//! Pure transfer planning and safe project-archive extraction for GUI and MCP.

use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::path_safety::{build_path, ensure_no_symlink_components_sync, validate_component};

/// Inputs gathered by the GUI or MCP without making this planner run commands.
#[derive(Debug, Clone, Default)]
pub struct TransferProbe {
    pub zmodem_available: Option<bool>,
    pub sftp_available: Option<bool>,
    pub rsync_available: Option<bool>,
    pub target_exists: bool,
    pub target_writable: Option<bool>,
    pub free_bytes: Option<u64>,
    pub required_bytes: u64,
    pub zmodem_reason: String,
    pub sftp_reason: String,
    pub rsync_reason: String,
}

impl TransferProbe {
    /// `None` availability stays `null`; it is never treated as a usable method.
    /// RSYNC is preferred only when its availability and free space are known.
    pub fn evaluate(&self) -> Value {
        let writable = self.target_writable != Some(false);
        let enough_space = self.free_bytes.map(|free| free >= self.required_bytes);
        let blocked_reason = if !writable {
            Some("target is not writable".to_string())
        } else if enough_space == Some(false) {
            Some(format!(
                "insufficient free space: {} bytes available, {} required",
                self.free_bytes.unwrap_or_default(),
                self.required_bytes
            ))
        } else {
            None
        };

        let recommended = if blocked_reason.is_some() {
            None
        } else if self.rsync_available == Some(true) && enough_space == Some(true) {
            Some("rsync")
        } else if self.sftp_available == Some(true) {
            Some("sftp")
        } else if self.zmodem_available == Some(true) {
            Some("zmodem")
        } else {
            None
        };

        let reason = if let Some(reason) = blocked_reason {
            reason
        } else if let Some(method) = recommended {
            let method_reason = match method {
                "rsync" => &self.rsync_reason,
                "sftp" => &self.sftp_reason,
                _ => &self.zmodem_reason,
            };
            if method_reason.is_empty() {
                format!("{method} is available")
            } else {
                method_reason.clone()
            }
        } else {
            "no transfer method is confirmed available".to_string()
        };

        json!({
            "zmodem": self.zmodem_available,
            "sftp": self.sftp_available,
            "rsync": self.rsync_available,
            "target_exists": self.target_exists,
            "target_writable": self.target_writable,
            "free_bytes": self.free_bytes,
            "required_bytes": self.required_bytes,
            "recommended_method": recommended,
            "reason": reason,
            "ready": recommended.is_some(),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct ExtractReport {
    pub files: u64,
    pub directories: u64,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    /// SHA-256 of regular-file contents concatenated in archive entry order.
    pub sha256: String,
    pub destination: PathBuf,
}

struct ExtractionDir(PathBuf, bool);

impl Drop for ExtractionDir {
    fn drop(&mut self) {
        if !self.1 {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_extraction_dir(destination: &Path) -> Result<ExtractionDir, String> {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let name = destination
        .file_name()
        .ok_or("destination has no filename")?;
    ensure_no_symlink_components_sync(parent)?;
    let metadata = fs::metadata(parent).map_err(|e| format!("inspect destination parent: {e}"))?;
    if !metadata.is_dir() {
        return Err("destination parent is not a directory".to_string());
    }

    for _ in 0..128 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = parent.join(format!(
            ".{}.extract-{nanos}-{sequence}",
            name.to_string_lossy()
        ));
        match fs::create_dir(&temp) {
            Ok(()) => {
                ensure_no_symlink_components_sync(&temp)?;
                return Ok(ExtractionDir(temp, false));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create extraction directory: {e}")),
        }
    }
    Err("could not allocate a unique extraction directory".to_string())
}

/// Validate archive paths as portable relative paths, never platform-specific
/// paths. In particular `C:x` is rejected even on POSIX.
fn archive_components(path: &[u8]) -> Result<Vec<&str>, String> {
    let path = std::str::from_utf8(path).map_err(|_| "archive path is not UTF-8")?;
    if path.is_empty() || path.contains('\0') {
        return Err("archive path is empty or contains NUL".to_string());
    }
    if path.contains('\\') {
        return Err(format!("archive path contains a backslash: {path:?}"));
    }
    if path.starts_with('/') {
        return Err(format!("archive path is absolute: {path:?}"));
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() {
        return Err("archive path has no filename".to_string());
    }
    let components: Vec<&str> = path.split('/').collect();
    for component in &components {
        validate_component(component)?;
        // Drive/UNC/ADS syntax must be rejected on every host, not just Windows.
        if component.contains(':') {
            return Err(format!(
                "archive path contains drive/stream syntax: {path:?}"
            ));
        }
    }
    Ok(components)
}

fn copy_entry(
    entry: &mut tar::Entry<'_, impl Read>,
    output: &mut File,
    size: u64,
    hash: &mut Sha256,
) -> Result<(), String> {
    let mut remaining = size;
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = entry
            .read(&mut buffer[..wanted])
            .map_err(|e| format!("read archive entry: {e}"))?;
        if read == 0 {
            return Err("archive entry ended before its declared size".to_string());
        }
        output
            .write_all(&buffer[..read])
            .map_err(|e| format!("write archive file: {e}"))?;
        hash.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(())
}

fn ensure_archive_directories(
    root: &Path,
    components: &[&str],
    directories_seen: &mut HashSet<String>,
    created_directories: &mut u64,
) -> Result<(), String> {
    for (index, _) in components.iter().enumerate() {
        let normalized = components[..=index].join("/");
        #[cfg(windows)]
        let normalized = normalized.to_ascii_lowercase();
        let target = build_path(root, &components[..=index]);
        ensure_no_symlink_components_sync(&target)?;
        match fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "archive directory conflicts with a file: {normalized}"
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&target).map_err(|e| format!("create archive directory: {e}"))?;
                *created_directories += 1;
            }
            Err(e) => return Err(format!("inspect archive directory: {e}")),
        }
        directories_seen.insert(normalized);
    }
    Ok(())
}

/// Extract a gzip-compressed tar project into a sibling temporary directory,
/// then rename it into place. Existing empty destination directories are
/// accepted; non-empty destinations and existing files are never overwritten.
pub fn extract_project_archive(
    archive: &Path,
    destination: &Path,
    max_entries: u64,
    max_total_bytes: u64,
    max_entry_bytes: u64,
) -> Result<ExtractReport, String> {
    ensure_no_symlink_components_sync(destination)?;
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err("destination exists and is not a real directory".to_string());
            }
            if fs::read_dir(destination)
                .map_err(|e| format!("inspect destination: {e}"))?
                .next()
                .is_some()
            {
                return Err("destination directory is not empty".to_string());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("inspect destination: {e}")),
    }
    if destination.file_name().is_none() {
        return Err("destination has no filename".to_string());
    }

    ensure_no_symlink_components_sync(archive)?;
    let file = File::open(archive).map_err(|e| format!("open archive: {e}"))?;
    let compressed_bytes = file
        .metadata()
        .map_err(|e| format!("inspect archive: {e}"))?
        .len();
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    let mut extraction = create_extraction_dir(destination)?;
    let mut paths = HashSet::new();
    let mut directory_entries = HashSet::new();
    let mut files = 0u64;
    let mut directories = 0u64;
    let mut entries = 0u64;
    let mut uncompressed_bytes = 0u64;
    let mut hash = Sha256::new();

    for entry in tar.entries().map_err(|e| format!("read archive: {e}"))? {
        entries = entries
            .checked_add(1)
            .ok_or("archive entry count overflow")?;
        if entries > max_entries {
            return Err(format!("archive exceeds max_entries ({max_entries})"));
        }
        let mut entry = entry.map_err(|e| format!("read archive entry: {e}"))?;
        let entry_type = entry.header().entry_type();
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err(format!(
                "archive entry is not a regular file or directory: {:?}",
                entry_type
            ));
        }
        let path_bytes = entry.path_bytes();
        let components = archive_components(&path_bytes)?;
        if !paths.insert(components.join("/")) {
            return Err(format!("duplicate archive entry: {}", components.join("/")));
        }
        let target = build_path(&extraction.0, &components);
        ensure_no_symlink_components_sync(&target)?;

        if entry_type.is_dir() {
            ensure_archive_directories(
                &extraction.0,
                &components,
                &mut directory_entries,
                &mut directories,
            )?;
            continue;
        }

        let size = entry.size();
        if size > max_entry_bytes {
            return Err(format!(
                "archive entry exceeds max_entry_bytes ({max_entry_bytes})"
            ));
        }
        uncompressed_bytes = uncompressed_bytes
            .checked_add(size)
            .ok_or("uncompressed size overflow")?;
        if uncompressed_bytes > max_total_bytes {
            return Err(format!(
                "archive exceeds max_total_bytes ({max_total_bytes})"
            ));
        }
        ensure_archive_directories(
            &extraction.0,
            &components[..components.len() - 1],
            &mut directory_entries,
            &mut directories,
        )?;
        ensure_no_symlink_components_sync(&target)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| format!("create archive file: {e}"))?;
        copy_entry(&mut entry, &mut output, size, &mut hash)?;
        output
            .flush()
            .map_err(|e| format!("flush archive file: {e}"))?;
        files += 1;
    }

    // The temporary tree is complete before the destination is touched. An
    // existing empty directory must be removed for rename to work on Windows.
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            fs::remove_dir(destination).map_err(|e| format!("remove empty destination: {e}"))?;
        }
        Ok(_) => return Err("destination changed during extraction".to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("inspect destination before rename: {e}")),
    }
    fs::rename(&extraction.0, destination)
        .map_err(|e| format!("publish extracted project: {e}"))?;
    extraction.1 = true;

    Ok(ExtractReport {
        files,
        directories,
        compressed_bytes,
        uncompressed_bytes,
        sha256: format!("{:x}", hash.finalize()),
        destination: destination.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tar::{Builder, EntryType, Header};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "myshell-mcp-transfer-{label}-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn archive(&self, entries: &[(&str, EntryType, &[u8])]) -> PathBuf {
            let path = self.0.join("project.tar.gz");
            let file = File::create(&path).unwrap();
            let mut encoder = GzEncoder::new(file, Compression::fast());
            let mut builder = Builder::new(&mut encoder);
            for (name, kind, data) in entries {
                let mut header = Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_mode(0o644);
                header.set_size(data.len() as u64);
                header.set_cksum();
                let mut header = header;
                for (i, byte) in name.as_bytes().iter().take(100).enumerate() {
                    header.as_gnu_mut().unwrap().name[i] = *byte;
                }
                header.set_cksum();
                builder.append(&header, *data).unwrap();
            }
            drop(builder);
            encoder.finish().unwrap();
            path
        }

        fn archive_with_links(
            &self,
            data: &[(&str, &[u8])],
            links: &[(&str, EntryType, &str)],
        ) -> PathBuf {
            let path = self.0.join("linked.tar.gz");
            let file = File::create(&path).unwrap();
            let mut encoder = GzEncoder::new(file, Compression::fast());
            let mut builder = Builder::new(&mut encoder);
            for (_name, contents) in data {
                let mut header = Header::new_gnu();
                header.set_size(contents.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, *contents).unwrap();
            }
            for (name, kind, target) in links {
                let mut header = Header::new_gnu();
                header.set_entry_type(*kind);
                header.set_mode(0o644);
                header.set_size(0);
                header.set_cksum();
                for (i, byte) in name.as_bytes().iter().take(100).enumerate() {
                    header.as_gnu_mut().unwrap().name[i] = *byte;
                }
                if !target.is_empty() {
                    header.set_link_name(target).unwrap();
                }
                header.set_cksum();
                builder.append(&header, std::io::empty()).unwrap();
            }
            drop(builder);
            encoder.finish().unwrap();
            path
        }

        fn assert_no_temp(&self) {
            for entry in fs::read_dir(&self.0).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(
                    !name.contains(".extract-"),
                    "leftover temporary directory: {name}"
                );
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn probe() -> TransferProbe {
        TransferProbe {
            target_exists: true,
            target_writable: Some(true),
            free_bytes: Some(100),
            required_bytes: 100,
            ..TransferProbe::default()
        }
    }

    #[test]
    fn probe_unknown_does_not_claim_availability() {
        let value = probe().evaluate();
        assert_eq!(value["zmodem"], Value::Null);
        assert_eq!(value["sftp"], Value::Null);
        assert_eq!(value["rsync"], Value::Null);
        assert_eq!(value["recommended_method"], Value::Null);
        assert_eq!(value["ready"], false);
    }

    #[test]
    fn probe_insufficient_space_blocks_every_method() {
        let value = TransferProbe {
            zmodem_available: Some(true),
            sftp_available: Some(true),
            rsync_available: Some(true),
            free_bytes: Some(99),
            ..probe()
        }
        .evaluate();
        assert_eq!(value["ready"], false);
        assert_eq!(value["recommended_method"], Value::Null);
        assert!(value["reason"].as_str().unwrap().contains("insufficient"));
    }

    #[test]
    fn probe_unwritable_target_blocks_every_method() {
        let value = TransferProbe {
            zmodem_available: Some(true),
            target_writable: Some(false),
            ..probe()
        }
        .evaluate();
        assert_eq!(value["ready"], false);
        assert_eq!(value["recommended_method"], Value::Null);
    }

    #[test]
    fn probe_recommendation_priority() {
        let all = TransferProbe {
            zmodem_available: Some(true),
            sftp_available: Some(true),
            rsync_available: Some(true),
            ..probe()
        };
        assert_eq!(all.evaluate()["recommended_method"], "rsync");
        let no_rsync = TransferProbe {
            rsync_available: Some(false),
            ..all.clone()
        };
        assert_eq!(no_rsync.evaluate()["recommended_method"], "sftp");
        let only_zmodem = TransferProbe {
            sftp_available: Some(false),
            ..no_rsync
        };
        assert_eq!(only_zmodem.evaluate()["recommended_method"], "zmodem");
    }

    #[test]
    fn probe_rsync_requires_confirmed_space() {
        let value = TransferProbe {
            zmodem_available: Some(true),
            sftp_available: Some(true),
            rsync_available: Some(true),
            free_bytes: None,
            ..probe()
        }
        .evaluate();
        assert_eq!(value["recommended_method"], "sftp");
        assert_eq!(value["ready"], true);
    }

    fn extract(archive: &Path, destination: &Path) -> Result<ExtractReport, String> {
        extract_project_archive(archive, destination, 100, 1024, 1024)
    }

    #[test]
    fn extract_accepts_chinese_files_and_empty_destination() {
        let dir = TestDir::new("chinese");
        let archive = dir.archive(&[
            ("项目/", EntryType::Directory, b""),
            ("项目/说明.txt", EntryType::Regular, "你好".as_bytes()),
            ("项目/数据.bin", EntryType::Regular, &[0, 1, 2, 255]),
        ]);
        let destination = dir.0.join("result");
        fs::create_dir(&destination).unwrap();
        let report = extract(&archive, &destination).unwrap();
        assert_eq!(report.files, 2);
        assert_eq!(report.directories, 1);
        assert_eq!(report.uncompressed_bytes, 10);
        assert_eq!(
            report.compressed_bytes,
            fs::metadata(&archive).unwrap().len()
        );
        assert_eq!(
            fs::read(destination.join("项目/说明.txt")).unwrap(),
            "你好".as_bytes()
        );
        let mut hash = Sha256::new();
        hash.update("你好".as_bytes());
        hash.update([0, 1, 2, 255]);
        assert_eq!(report.sha256, format!("{:x}", hash.finalize()));
        dir.assert_no_temp();
    }

    #[test]
    fn extract_rejects_traversal_absolute_and_windows_paths() {
        for (label, name) in [
            ("traversal", "../escape.txt"),
            ("nested-traversal", "safe/../../escape.txt"),
            ("absolute", "/escape.txt"),
            ("drive", "C:/escape.txt"),
            ("drive-relative", "C:escape.txt"),
            ("unc", "\\\\server\\share\\escape.txt"),
            ("backslash", "safe\\escape.txt"),
            ("dot", "./escape.txt"),
        ] {
            let dir = TestDir::new(label);
            let archive = dir.archive(&[(name, EntryType::Regular, b"x")]);
            let destination = dir.0.join("result");
            assert!(extract(&archive, &destination).is_err(), "accepted {name}");
            assert!(!destination.exists());
            dir.assert_no_temp();
        }
    }

    #[test]
    fn extract_rejects_links_and_special_files() {
        for (label, kind, target) in [
            ("symlink", EntryType::Symlink, "../../outside"),
            ("hardlink", EntryType::Link, "file.txt"),
            ("fifo", EntryType::Fifo, ""),
            ("character", EntryType::Char, ""),
            ("block", EntryType::Block, ""),
        ] {
            let dir = TestDir::new(label);
            let archive = dir.archive_with_links(&[("file.txt", b"x")], &[("bad", kind, target)]);
            assert!(extract(&archive, &dir.0.join("result")).is_err());
            dir.assert_no_temp();
        }
    }

    #[test]
    fn extract_creates_implicit_parent_directories() {
        let dir = TestDir::new("implicit-directory");
        let archive = dir.archive(&[
            (
                "项目/子目录/说明.txt",
                EntryType::Regular,
                "你好".as_bytes(),
            ),
            ("项目/数据.bin", EntryType::Regular, &[0, 1, 2, 255]),
        ]);
        let destination = dir.0.join("result");
        let report = extract(&archive, &destination).unwrap();
        assert_eq!(report.files, 2);
        assert_eq!(report.directories, 2);
        assert_eq!(
            fs::read(destination.join("项目/子目录/说明.txt")).unwrap(),
            "你好".as_bytes()
        );
        assert_eq!(
            fs::read(destination.join("项目/数据.bin")).unwrap(),
            &[0, 1, 2, 255]
        );
        dir.assert_no_temp();
    }

    #[test]
    fn extract_rejects_file_directory_conflicts_in_either_order() {
        let cases: [&[(&str, EntryType, &[u8])]; 3] = [
            &[
                ("node", EntryType::Regular, b"x"),
                ("node/child.txt", EntryType::Regular, b"y"),
            ],
            &[
                ("node/child.txt", EntryType::Regular, b"y"),
                ("node", EntryType::Regular, b"x"),
            ],
            &[
                ("node", EntryType::Directory, b""),
                ("node", EntryType::Regular, b"x"),
            ],
        ];
        for entries in cases {
            let dir = TestDir::new("directory-conflict");
            let archive = dir.archive(entries);
            assert!(extract(&archive, &dir.0.join("result")).is_err());
            assert!(!dir.0.join("result").exists());
            dir.assert_no_temp();
        }
    }

    #[test]
    fn extract_rejects_duplicate_entries_and_limits() {
        let dir = TestDir::new("duplicates");
        let archive = dir.archive(&[
            ("same.txt", EntryType::Regular, b"a"),
            ("same.txt", EntryType::Regular, b"b"),
        ]);
        assert!(extract(&archive, &dir.0.join("result"))
            .unwrap_err()
            .contains("duplicate"));
        dir.assert_no_temp();

        let archive = dir.archive(&[
            ("a", EntryType::Regular, b"a"),
            ("b", EntryType::Regular, b"b"),
        ]);
        assert!(extract_project_archive(&archive, &dir.0.join("count"), 1, 100, 100).is_err());
        assert!(extract_project_archive(&archive, &dir.0.join("entry"), 100, 100, 0).is_err());
        assert!(extract_project_archive(&archive, &dir.0.join("total"), 100, 1, 100).is_err());
        dir.assert_no_temp();
    }

    #[test]
    fn extract_failure_cleans_partial_tree_and_temporary_artifacts() {
        let dir = TestDir::new("failure-cleanup");
        let archive = dir.archive(&[
            ("first.txt", EntryType::Regular, b"ok"),
            ("../escape.txt", EntryType::Regular, b"bad"),
        ]);
        assert!(extract(&archive, &dir.0.join("result")).is_err());
        assert!(!dir.0.join("result").exists());
        dir.assert_no_temp();

        let corrupt = dir.0.join("corrupt.tar.gz");
        fs::write(&corrupt, b"not a gzip archive").unwrap();
        assert!(extract(&corrupt, &dir.0.join("corrupt-result")).is_err());
        dir.assert_no_temp();
    }

    #[test]
    fn extract_refuses_nonempty_destination_and_files() {
        let dir = TestDir::new("destination");
        let archive = dir.archive(&[("file.txt", EntryType::Regular, b"data")]);
        let destination = dir.0.join("result");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep.txt"), b"keep").unwrap();
        assert!(extract(&archive, &destination).is_err());
        assert_eq!(fs::read(destination.join("keep.txt")).unwrap(), b"keep");
        let file_destination = dir.0.join("existing-file");
        fs::write(&file_destination, b"keep").unwrap();
        assert!(extract(&archive, &file_destination).is_err());
        assert_eq!(fs::read(&file_destination).unwrap(), b"keep");
        dir.assert_no_temp();
    }
}
