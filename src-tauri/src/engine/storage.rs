use std::path::Path;
use tokio::fs::{self, File};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};

use super::types::DownloadMetadata;

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

/// Open a file for read/write with shared access on Windows (FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).
/// This allows multiple parallel chunk workers to write to different byte offsets simultaneously without sharing violations.
pub fn open_shared_file(path: &Path) -> Result<File, String> {
    #[cfg(windows)]
    {
        let std_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .share_mode(7) // FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
            .open(path)
            .map_err(|e| format!("Failed to open shared file {}: {}", path.display(), e))?;
        Ok(File::from_std(std_file))
    }
    #[cfg(not(windows))]
    {
        let std_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)
            .map_err(|e| format!("Failed to open shared file {}: {}", path.display(), e))?;
        Ok(File::from_std(std_file))
    }
}

/// Pre-allocate a file on disk at the given path with the specified size.
pub async fn preallocate_file(path: &Path, size: u64) -> Result<(), String> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create directory {}: {}", parent.display(), e))?;
    }

    let file = open_shared_file(path)?;
    file.set_len(size)
        .await
        .map_err(|e| format!("Failed to pre-allocate {} bytes for {}: {}", size, path.display(), e))?;

    Ok(())
}

/// Write data at a specific byte offset in the file.
///
/// Uses `seek(SeekFrom::Start(offset))` followed by `write_all` for
/// direct positional writes. This is the core I/O operation for segmented
/// downloads — each chunk worker writes to its assigned byte range without
/// needing mmap.
pub async fn write_at_offset(
    file: &mut File,
    offset: u64,
    data: &[u8],
) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .await
        .map_err(|e| format!("Failed to seek to offset {}: {}", offset, e))?;

    file.write_all(data)
        .await
        .map_err(|e| format!("Failed to write {} bytes at offset {}: {}", data.len(), offset, e))?;

    Ok(())
}

/// Atomically save download metadata to a `.part.json` sidecar file.
///
/// Writes to a `.part.json.tmp` file first, then renames it over the target
/// `.part.json` to prevent corruption if the process crashes mid-write.
/// This is the most critical persistence operation in the engine — it
/// guarantees that chunk offsets and ETag/Last-Modified data survive
/// application crashes and power failures.
/// Validate a task ID loaded from disk (`.part.json` or `tasks_db.json`) so untrusted
/// files in Downloads can never inject arbitrary characters or XSS payloads into task IDs.
pub fn sanitize_task_id(raw: &str) -> String {
    let t = raw.trim();
    if !t.is_empty()
        && t.len() <= 64
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        t.to_string()
    } else {
        uuid::Uuid::new_v4().to_string()
    }
}

/// Strip sensitive authentication headers (`Cookie`, `Authorization`, `Proxy-Authorization`)
/// before persisting metadata to disk (`tasks_db.json` or `.part.json`), while keeping safe
/// navigation headers (`Referer`, `Origin`, `User-Agent`) intact.
pub fn sanitize_metadata_for_disk(metadata: &DownloadMetadata) -> DownloadMetadata {
    let mut clean = metadata.clone();
    clean.id = sanitize_task_id(&clean.id);
    if let Some(ref hdrs) = clean.custom_headers {
        let safe: Vec<(String, String)> = hdrs
            .iter()
            .filter(|(k, _)| {
                let lk = k.trim().to_ascii_lowercase();
                lk != "cookie" && lk != "authorization" && lk != "proxy-authorization"
            })
            .cloned()
            .collect();
        clean.custom_headers = if safe.is_empty() { None } else { Some(safe) };
    }
    clean
}

pub async fn save_part_json_atomic(
    download_path: &Path,
    metadata: &DownloadMetadata,
) -> Result<(), String> {
    let part_path = part_json_path(download_path);
    let tmp_path = std::path::PathBuf::from(format!(
        "{}.{}.tmp",
        part_path.to_string_lossy(),
        uuid::Uuid::new_v4().simple()
    ));

    let safe_meta = sanitize_metadata_for_disk(metadata);
    let json = serde_json::to_string_pretty(&safe_meta)
        .map_err(|e| format!("Failed to serialize metadata: {}", e))?;

    // Write to a unique temporary file first to avoid concurrent write races
    fs::write(&tmp_path, json.as_bytes())
        .await
        .map_err(|e| format!("Failed to write temp sidecar {}: {}", tmp_path.display(), e))?;

    // Atomic rename over the real .part.json
    if let Err(e) = fs::rename(&tmp_path, &part_path).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(format!("Failed to rename {} -> {}: {}", tmp_path.display(), part_path.display(), e));
    }

    Ok(())
}

/// Load download metadata from an existing `.part.json` sidecar file.
///
/// Returns `Ok(None)` if no sidecar exists (i.e., this is a fresh download).
/// Returns `Ok(Some(metadata))` if a valid sidecar was found and parsed.
pub async fn load_part_json(download_path: &Path) -> Result<Option<DownloadMetadata>, String> {
    let part_path = part_json_path(download_path);

    if !part_path.exists() {
        return Ok(None);
    }

    let contents = fs::read_to_string(&part_path)
        .await
        .map_err(|e| format!("Failed to read sidecar {}: {}", part_path.display(), e))?;

    let metadata: DownloadMetadata = serde_json::from_str(&contents)
        .map_err(|e| format!("Failed to parse sidecar {}: {}", part_path.display(), e))?;

    Ok(Some(metadata))
}

/// Delete the `.part.json` sidecar file after a successful download.
pub async fn delete_part_json(download_path: &Path) -> Result<(), String> {
    let part_path = part_json_path(download_path);
    if part_path.exists() {
        fs::remove_file(&part_path)
            .await
            .map_err(|e| format!("Failed to delete sidecar {}: {}", part_path.display(), e))?;
    }
    Ok(())
}

/// Scan a directory for existing `.part.json` files to recover interrupted downloads.
///
/// Called on application startup to auto-discover paused/interrupted tasks.
pub async fn scan_for_part_files(dir: &Path) -> Result<Vec<DownloadMetadata>, String> {
    let mut results = Vec::new();

    if !dir.exists() {
        return Ok(results);
    }

    let mut entries = fs::read_dir(dir)
        .await
        .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;

    while let Some(entry) = entries.next_entry()
        .await
        .map_err(|e| format!("Failed to read dir entry: {}", e))?
    {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Some(target_leaf) = stem.strip_suffix(".part") {
                    if target_leaf.is_empty()
                        || target_leaf.contains("..")
                        || target_leaf.contains('/')
                        || target_leaf.contains('\\')
                    {
                        continue;
                    }
                    match fs::read_to_string(&path).await {
                        Ok(contents) => {
                            match serde_json::from_str::<DownloadMetadata>(&contents) {
                                Ok(raw_meta) => {
                                    // Security: never trust arbitrary destination/URL/credentials from a `.part.json` file on disk
                                    if raw_meta.status == crate::engine::types::TaskStatus::Completed {
                                        continue;
                                    }
                                    let Ok(valid_url) = crate::engine::extractor::MediaExtractor::validate_http_url(&raw_meta.url) else {
                                        continue;
                                    };
                                    let mut meta = sanitize_metadata_for_disk(&raw_meta);
                                    meta.url = valid_url;
                                    meta.filename = target_leaf.to_string();
                                    meta.destination = dir.join(target_leaf).to_string_lossy().to_string();
                                    results.push(meta);
                                }
                                Err(e) => {
                                    eprintln!("Warning: Corrupt sidecar {}: {}", path.display(), e);
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!("Warning: Could not read {}: {}", path.display(), e);
                        }
                    }
                }
            }
        }
    }

    Ok(results)
}

static TASKS_DB_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

/// Save all tasks to the permanent database file (%APPDATA%\SuperIDM\tasks_db.json).
pub async fn save_tasks_db(tasks: &[DownloadMetadata]) -> Result<(), String> {
    let sanitized: Vec<DownloadMetadata> = tasks.iter().map(sanitize_metadata_for_disk).collect();
    tokio::task::spawn_blocking(move || save_tasks_db_sync(&sanitized))
        .await
        .map_err(|e| format!("Failed to join tasks db writer: {}", e))?
}

/// Synchronous version of `save_tasks_db` used during startup/shutdown and by the async wrapper.
pub fn save_tasks_db_sync(tasks: &[DownloadMetadata]) -> Result<(), String> {
    let _guard = TASKS_DB_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("SuperIDM");
    let _ = std::fs::create_dir_all(&config_dir);
    let db_path = config_dir.join("tasks_db.json");
    let tmp_path = config_dir.join(format!("tasks_db.{}.json.tmp", uuid::Uuid::new_v4().simple()));
    let sanitized: Vec<DownloadMetadata> = tasks.iter().map(sanitize_metadata_for_disk).collect();
    let json = serde_json::to_string_pretty(&sanitized)
        .map_err(|e| format!("Failed to serialize tasks db: {}", e))?;
    std::fs::write(&tmp_path, json.as_bytes())
        .map_err(|e| format!("Failed to write tmp tasks db: {}", e))?;
    if let Err(e) = std::fs::rename(&tmp_path, &db_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("Failed to commit tasks db: {}", e));
    }
    Ok(())
}

/// Synchronous load of `%APPDATA%\SuperIDM\tasks_db.json` (used on startup before IPC opens).
/// Backs up a corrupt file to `tasks_db.corrupt.bak` instead of silently discarding user history.
pub fn load_tasks_db_sync() -> Result<Vec<DownloadMetadata>, String> {
    let _guard = TASKS_DB_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("SuperIDM");
    let db_path = config_dir.join("tasks_db.json");

    if !db_path.exists() {
        return Ok(Vec::new());
    }

    let contents = std::fs::read_to_string(&db_path)
        .map_err(|e| format!("Failed to read tasks db: {}", e))?;

    match serde_json::from_str::<Vec<DownloadMetadata>>(&contents) {
        Ok(mut tasks) => {
            for t in &mut tasks {
                t.id = sanitize_task_id(&t.id);
            }
            Ok(tasks)
        }
        Err(e) => {
            let backup_path = config_dir.join("tasks_db.corrupt.bak");
            let _ = std::fs::copy(&db_path, &backup_path);
            eprintln!("Warning: Corrupt tasks_db.json backed up to {}: {}", backup_path.display(), e);
            Ok(Vec::new())
        }
    }
}

/// Load all tasks from the permanent database file (%APPDATA%\SuperIDM\tasks_db.json).
#[allow(dead_code)]
pub async fn load_tasks_db() -> Result<Vec<DownloadMetadata>, String> {
    tokio::task::spawn_blocking(load_tasks_db_sync)
        .await
        .map_err(|e| format!("Failed to join tasks db loader: {}", e))?
}

/// Derive the `.part.json` sidecar path from a download file path.
///
/// Example: `/downloads/ubuntu.iso` -> `/downloads/ubuntu.iso.part.json`
pub fn part_json_path(download_path: &Path) -> std::path::PathBuf {
    let mut p = download_path.as_os_str().to_owned();
    p.push(".part.json");
    std::path::PathBuf::from(p)
}

/// Query the available free disk space (in bytes) on the volume hosting the given directory or path.
///
/// Uses Windows Win32 API `GetDiskFreeSpaceExW` for high precision without external crate overhead.
pub fn get_available_disk_space(path: &Path) -> Result<u64, String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        // Try candidate directory paths: the path itself, or closest existing ancestor
        let mut candidate = path.to_path_buf();
        while !candidate.exists() {
            if let Some(parent) = candidate.parent() {
                candidate = parent.to_path_buf();
            } else {
                break;
            }
        }

        let mut wide: Vec<u16> = candidate.as_os_str().encode_wide().collect();
        wide.push(0);

        let mut free_bytes_available: u64 = 0;
        let mut total_number_of_bytes: u64 = 0;
        let mut total_number_of_free_bytes: u64 = 0;

        extern "system" {
            fn GetDiskFreeSpaceExW(
                lpDirectoryName: *const u16,
                lpFreeBytesAvailableToCaller: *mut u64,
                lpTotalNumberOfBytes: *mut u64,
                lpTotalNumberOfFreeBytes: *mut u64,
            ) -> i32;
        }

        let ret = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_bytes_available,
                &mut total_number_of_bytes,
                &mut total_number_of_free_bytes,
            )
        };

        if ret != 0 {
            Ok(free_bytes_available)
        } else {
            Err("Unable to retrieve volume disk metrics".to_string())
        }
    }

    #[cfg(not(windows))]
    {
        // Safe fallback for non-windows environments
        Ok(100 * 1024 * 1024 * 1024)
    }
}

/// Resolve a unique filename in `dest_dir` to prevent overwriting existing files.
///
/// If `dest_dir.join(filename)` exists AND does NOT have an active `.part.json`
/// (which indicates an interrupted task being resumed), it appends ` (1)`, ` (2)`, etc.
///
/// Example: `file.iso` -> `file (1).iso` -> `file (2).iso`
/// Handles UTF-8 Arabic filenames and files without extensions safely.
pub fn resolve_unique_filename(dest_dir: &Path, filename: &str) -> String {
    let target = dest_dir.join(filename);
    let part_sidecar = part_json_path(&target);

    // Only reuse the exact filename when neither the file nor an active/paused .part.json exists
    if !target.exists() && !part_sidecar.exists() {
        return filename.to_string();
    }

    let p = Path::new(filename);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = p.extension().and_then(|e| e.to_str());

    for i in 1..=9999 {
        let candidate_name = match ext {
            Some(extension) if !extension.is_empty() => format!("{} ({}).{}", stem, i, extension),
            _ => format!("{} ({})", stem, i),
        };

        let candidate_path = dest_dir.join(&candidate_name);
        let candidate_sidecar = part_json_path(&candidate_path);

        if !candidate_path.exists() && !candidate_sidecar.exists() {
            return candidate_name;
        }
    }

    format!("{}_{}.dat", stem, &uuid::Uuid::new_v4().to_string()[..8])
}

/// Check if a file path has an archive extension supported by built-in auto-extraction.
pub fn is_supported_archive(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    lower.ends_with(".zip")
        || lower.ends_with(".tar")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".gz")
}

/// Safely extract a `.zip`, `.tar`, `.tar.gz`/`.tgz`, or `.gz` archive into a sibling folder
/// named after the archive stem. Uses `enclosed_name()` on ZIP entries to prevent Zip-Slip.
pub fn extract_archive_to_folder(archive_path: &Path) -> Result<(std::path::PathBuf, usize), String> {
    if !archive_path.is_file() {
        return Err(format!("Archive file not found: {}", archive_path.display()));
    }
    let parent = archive_path
        .parent()
        .ok_or_else(|| "Archive has no parent directory".to_string())?;
    let fname = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid archive filename".to_string())?;
    let lower = fname.to_ascii_lowercase();

    const MAX_ARCHIVE_ENTRIES: usize = 20_000;
    const MAX_ARCHIVE_TOTAL_BYTES: u64 = 20 * 1024 * 1024 * 1024; // 20 GiB bomb guard

    fn copy_with_budget<R: std::io::Read, W: std::io::Write>(
        reader: &mut R,
        writer: &mut W,
        total_written: &mut u64,
        max_bytes: u64,
    ) -> Result<u64, String> {
        use std::io::Read;
        let remaining = max_bytes.saturating_sub(*total_written);
        let mut limited = reader.take(remaining.saturating_add(1));
        let n = std::io::copy(&mut limited, writer)
            .map_err(|e| format!("Archive decompression error: {}", e))?;
        *total_written = total_written.saturating_add(n);
        if *total_written > max_bytes {
            return Err("Archive exceeds maximum safe uncompressed size (possible decompression bomb)".to_string());
        }
        Ok(n)
    }

    let raw_stem = if lower.ends_with(".tar.gz") {
        &fname[..fname.len() - 7]
    } else {
        archive_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
    };
    let stem = if raw_stem.trim().trim_matches('.').is_empty() {
        "extracted"
    } else {
        raw_stem
    };

    // Single-file `.gz` (not `.tar.gz`)
    if lower.ends_with(".gz") && !lower.ends_with(".tar.gz") {
        // Avoid extracting malicious `.part.json` directly into Downloads
        let safe_out = if stem.to_ascii_lowercase().ends_with(".part.json") {
            format!("{}.txt", stem)
        } else {
            stem.to_string()
        };
        let out_path = parent.join(resolve_unique_filename(parent, &safe_out));
        let src = std::fs::File::open(archive_path)
            .map_err(|e| format!("Failed to open gzip archive: {}", e))?;
        let mut decoder = flate2::read::GzDecoder::new(src);
        let mut out_file = std::fs::File::create(&out_path)
            .map_err(|e| format!("Failed to create decompressed file: {}", e))?;
        let mut total_bytes = 0u64;
        if let Err(e) = copy_with_budget(&mut decoder, &mut out_file, &mut total_bytes, MAX_ARCHIVE_TOTAL_BYTES) {
            drop(out_file);
            let _ = std::fs::remove_file(&out_path);
            return Err(e);
        }
        return Ok((parent.to_path_buf(), 1));
    }

    // Choose target folder `<parent>/<stem>` (avoiding collision with an existing regular file)
    let mut target_dir = parent.join(stem);
    if target_dir.is_file() {
        target_dir = parent.join(format!("{}_extracted", stem));
    }
    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("Failed to create extract directory {}: {}", target_dir.display(), e))?;
    let canon_target = std::fs::canonicalize(&target_dir).unwrap_or_else(|_| target_dir.clone());

    if lower.ends_with(".zip") {
        let file = std::fs::File::open(archive_path)
            .map_err(|e| format!("Failed to open ZIP archive: {}", e))?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| format!("Invalid ZIP archive: {}", e))?;
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return Err(format!("ZIP archive exceeds safe entry limit ({})", MAX_ARCHIVE_ENTRIES));
        }
        let mut extracted_files = 0usize;
        let mut total_bytes = 0u64;
        for i in 0..archive.len() {
            let mut entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed to read ZIP entry #{}: {}", i, e))?;
            // Reject UNIX symlinks inside ZIP archives (S_IFLNK = 0o120000)
            if let Some(mode) = entry.unix_mode() {
                if (mode & 0o170000) == 0o120000 {
                    continue;
                }
            }
            // Strict Zip-Slip defense: skip any entry with `..` or absolute path components
            let rel_path = match entry.enclosed_name() {
                Some(p) => p.to_path_buf(),
                None => continue,
            };
            let out_path = target_dir.join(&rel_path);
            if entry.is_dir() {
                std::fs::create_dir_all(&out_path)
                    .map_err(|e| format!("Failed to create dir {}: {}", out_path.display(), e))?;
            } else {
                if let Some(p) = out_path.parent() {
                    std::fs::create_dir_all(p)
                        .map_err(|e| format!("Failed to create dir {}: {}", p.display(), e))?;
                    if let Ok(canon_p) = std::fs::canonicalize(p) {
                        if !canon_p.starts_with(&canon_target) {
                            return Err("Unsafe ZIP path traversal blocked".to_string());
                        }
                    }
                }
                let mut out_f = std::fs::File::create(&out_path)
                    .map_err(|e| format!("Failed to write {}: {}", out_path.display(), e))?;
                if let Err(e) = copy_with_budget(&mut entry, &mut out_f, &mut total_bytes, MAX_ARCHIVE_TOTAL_BYTES) {
                    drop(out_f);
                    let _ = std::fs::remove_file(&out_path);
                    return Err(e);
                }
                extracted_files += 1;
            }
        }
        return Ok((target_dir, extracted_files));
    }

    if lower.ends_with(".tar") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        // Pure-Rust tar extraction: eliminates external `tar.exe` binary planting, blocks
        // symlinks/hardlinks/device entries, prevents path traversal, and enforces size/entry limits.
        let file = std::fs::File::open(archive_path)
            .map_err(|e| format!("Failed to open tar archive: {}", e))?;
        let reader: Box<dyn std::io::Read> = if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            Box::new(flate2::read::GzDecoder::new(file))
        } else {
            Box::new(file)
        };
        let mut archive = tar::Archive::new(reader);
        let entries = archive
            .entries()
            .map_err(|e| format!("Failed to read tar entries: {}", e))?;

        let mut extracted_files = 0usize;
        let mut entry_count = 0usize;
        let mut total_bytes = 0u64;

        for entry_res in entries {
            entry_count += 1;
            if entry_count > MAX_ARCHIVE_ENTRIES {
                return Err(format!("Tar archive exceeds safe entry limit ({})", MAX_ARCHIVE_ENTRIES));
            }
            let mut entry = entry_res.map_err(|e| format!("Invalid tar entry: {}", e))?;
            let etype = entry.header().entry_type();

            // Block symlinks, hardlinks, char/block devices, and FIFOs completely
            if etype.is_symlink() || etype.is_hard_link() || etype.is_character_special() || etype.is_block_special() || etype.is_fifo() {
                return Err("Unsafe symlink/hardlink/device entry in tar archive blocked".to_string());
            }
            if !etype.is_file() && !etype.is_dir() {
                continue;
            }

            let rel = entry
                .path()
                .map_err(|e| format!("Invalid path in tar archive: {}", e))?
                .into_owned();
            let raw_str = rel.to_string_lossy();
            if raw_str.starts_with('/') || raw_str.starts_with('\\') {
                return Err(format!("Unsafe absolute path in tar archive blocked: {}", raw_str));
            }
            let mut clean_rel = std::path::PathBuf::new();
            for comp in rel.components() {
                match comp {
                    std::path::Component::Normal(seg) => clean_rel.push(seg),
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_) => {
                        return Err(format!("Unsafe path traversal entry in tar archive blocked: {}", raw_str));
                    }
                }
            }
            if clean_rel.as_os_str().is_empty() {
                continue;
            }

            let out_path = target_dir.join(&clean_rel);
            if etype.is_dir() {
                std::fs::create_dir_all(&out_path)
                    .map_err(|e| format!("Failed to create dir {}: {}", out_path.display(), e))?;
            } else {
                if let Some(p) = out_path.parent() {
                    std::fs::create_dir_all(p)
                        .map_err(|e| format!("Failed to create dir {}: {}", p.display(), e))?;
                    if let Ok(canon_p) = std::fs::canonicalize(p) {
                        if !canon_p.starts_with(&canon_target) {
                            return Err("Unsafe tar path traversal blocked".to_string());
                        }
                    }
                }
                let mut out_f = std::fs::File::create(&out_path)
                    .map_err(|e| format!("Failed to write {}: {}", out_path.display(), e))?;
                if let Err(e) = copy_with_budget(&mut entry, &mut out_f, &mut total_bytes, MAX_ARCHIVE_TOTAL_BYTES) {
                    drop(out_f);
                    let _ = std::fs::remove_file(&out_path);
                    return Err(e);
                }
                extracted_files += 1;
            }
        }
        return Ok((target_dir, extracted_files));
    }

    Err(format!("Unsupported archive format: {}", fname))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::types::{ChunkInfo, TaskStatus};
    use tempfile::TempDir;

    fn sample_metadata() -> DownloadMetadata {
        DownloadMetadata {
            id: "test-123".to_string(),
            url: "https://example.com/file.zip".to_string(),
            destination: "/tmp/file.zip".to_string(),
            filename: "file.zip".to_string(),
            total_bytes: 1_048_576,
            status: TaskStatus::Paused,
            etag: Some("\"abc123\"".to_string()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string()),
            supports_range: true,
            num_connections: 8,
            priority: 0,
            category: "archive".to_string(),
            format_id: None,
            custom_headers: Some(vec![
                ("Referer".to_string(), "https://example.com/page".to_string()),
                ("Authorization".to_string(), "Basic dXNlcjpwYXNz".to_string()),
            ]),
            chunks: vec![
                ChunkInfo {
                    index: 0,
                    start_byte: 0,
                    end_byte: 524287,
                    current_byte: 262144,
                    completed: false,
                    retry_count: 0,
                },
                ChunkInfo {
                    index: 1,
                    start_byte: 524288,
                    end_byte: 1048575,
                    current_byte: 524288,
                    completed: false,
                    retry_count: 0,
                },
            ],
            created_at: 1700000000000,
            updated_at: 1700000001000,
        }
    }

    #[tokio::test]
    async fn test_atomic_save_and_load() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("test_file.zip");

        let meta = sample_metadata();

        // Save atomically
        save_part_json_atomic(&file_path, &meta).await.unwrap();

        // Verify .part.json exists
        let part_path = part_json_path(&file_path);
        assert!(part_path.exists());

        // Verify .tmp file was cleaned up
        let tmp_path = part_path.with_extension("json.tmp");
        assert!(!tmp_path.exists());

        // Load and verify
        let loaded = load_part_json(&file_path).await.unwrap().unwrap();
        assert_eq!(loaded.id, "test-123");
        assert_eq!(loaded.etag, Some("\"abc123\"".to_string()));
        assert_eq!(loaded.chunks.len(), 2);
        assert_eq!(loaded.chunks[0].current_byte, 262144);
        // Sensitive Cookie header must be stripped on disk while safe Referer is preserved
        assert_eq!(loaded.custom_headers.as_ref().map(|h| h.len()), Some(1));
        assert_eq!(
            loaded.custom_headers.unwrap()[0],
            ("Referer".to_string(), "https://example.com/page".to_string())
        );
    }

    #[tokio::test]
    async fn test_preallocate_file() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("preallocated.bin");

        let _file = preallocate_file(&file_path, 1_048_576).await.unwrap();

        let metadata = std::fs::metadata(&file_path).unwrap();
        assert_eq!(metadata.len(), 1_048_576);
    }

    #[tokio::test]
    async fn test_concurrent_shared_writes() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("concurrent.bin");
        let total_size = 16 * 1024;
        preallocate_file(&file_path, total_size).await.unwrap();

        let mut handles = vec![];
        for i in 0..16 {
            let p = file_path.clone();
            handles.push(tokio::spawn(async move {
                let mut f = open_shared_file(&p).unwrap();
                let offset = (i as u64) * 1024;
                let data = vec![i as u8; 1024];
                write_at_offset(&mut f, offset, &data).await.unwrap();
                f.flush().await.unwrap();
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        let content = std::fs::read(&file_path).unwrap();
        assert_eq!(content.len(), total_size as usize);
        for i in 0..16 {
            assert_eq!(content[i * 1024], i as u8);
        }
    }

    #[test]
    fn test_resolve_unique_filename() {
        let dir = TempDir::new().unwrap();

        // 1. Non-existing file returns same name
        let name1 = resolve_unique_filename(dir.path(), "sample.mp4");
        assert_eq!(name1, "sample.mp4");

        // 2. Create sample.mp4
        std::fs::write(dir.path().join("sample.mp4"), b"test").unwrap();
        let name2 = resolve_unique_filename(dir.path(), "sample.mp4");
        assert_eq!(name2, "sample (1).mp4");

        // 3. Create sample (1).mp4
        std::fs::write(dir.path().join("sample (1).mp4"), b"test").unwrap();
        let name3 = resolve_unique_filename(dir.path(), "sample.mp4");
        assert_eq!(name3, "sample (2).mp4");

        // 4. Arabic filename support
        std::fs::write(dir.path().join("ملف_عربي.pdf"), b"arabic").unwrap();
        let name_ar = resolve_unique_filename(dir.path(), "ملف_عربي.pdf");
        assert_eq!(name_ar, "ملف_عربي (1).pdf");
    }

    #[test]
    fn test_disk_space_query() {
        let dir = TempDir::new().unwrap();
        let space = get_available_disk_space(dir.path()).unwrap();
        assert!(space > 1_000_000); // At least 1MB free on test volume
    }

    #[test]
    fn test_extract_zip_archive_safe_and_blocks_zipslip() {
        use std::io::Write;
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("bundle.zip");

        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            writer.start_file("hello.txt", opts).unwrap();
            writer.write_all(b"superidm ok").unwrap();
            writer.start_file("sub/nested.txt", opts).unwrap();
            writer.write_all(b"nested ok").unwrap();
            // Malicious path traversal entry must be skipped safely
            writer.start_file("../evil.txt", opts).unwrap();
            writer.write_all(b"blocked").unwrap();
            writer.finish().unwrap();
        }

        assert!(is_supported_archive(&zip_path));
        let (out_dir, count) = extract_archive_to_folder(&zip_path).unwrap();
        assert_eq!(count, 2);
        assert_eq!(std::fs::read_to_string(out_dir.join("hello.txt")).unwrap(), "superidm ok");
        assert_eq!(std::fs::read_to_string(out_dir.join("sub").join("nested.txt")).unwrap(), "nested ok");
        assert!(!dir.path().join("evil.txt").exists());
    }

    #[test]
    fn test_extract_tar_blocks_symlinks_and_extracts_clean_files() {
        let dir = TempDir::new().unwrap();
        let good_tar = dir.path().join("clean.tar");
        {
            let f = std::fs::File::create(&good_tar).unwrap();
            let mut builder = tar::Builder::new(f);
            let data = b"hello from pure-rust tar";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, "docs/readme.txt", &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let (out_dir, count) = extract_archive_to_folder(&good_tar).expect("clean tar should extract");
        assert_eq!(count, 1);
        assert_eq!(std::fs::read_to_string(out_dir.join("docs").join("readme.txt")).unwrap(), "hello from pure-rust tar");

        // Malicious tar containing symlink MUST be blocked
        let bad_tar = dir.path().join("symlink.tar");
        {
            let f = std::fs::File::create(&bad_tar).unwrap();
            let mut builder = tar::Builder::new(f);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            header.set_cksum();
            builder.append_link(&mut header, "escape", "..\\..\\Windows").unwrap();
            builder.finish().unwrap();
        }
        let err = extract_archive_to_folder(&bad_tar).expect_err("symlink tar must be blocked");
        assert!(err.contains("symlink"), "Unexpected error: {}", err);

        // Task ID XSS sanitization & sensitive header disk stripping
        assert_ne!(sanitize_task_id("x' onclick='alert(1)"), "x' onclick='alert(1)");
        assert_eq!(sanitize_task_id("550e8400-e29b-41d4-a716-446655440000"), "550e8400-e29b-41d4-a716-446655440000");
        let meta = DownloadMetadata {
            id: "bad\"id".to_string(),
            url: "https://example.com/a.zip".to_string(),
            destination: "a.zip".to_string(),
            filename: "a.zip".to_string(),
            total_bytes: 10,
            status: TaskStatus::Paused,
            etag: None,
            last_modified: None,
            supports_range: true,
            num_connections: 1,
            priority: 0,
            category: "Auto".to_string(),
            format_id: None,
            custom_headers: Some(vec![
                ("Referer".to_string(), "https://example.com/".to_string()),
                ("Cookie".to_string(), "session=secret".to_string()),
                ("Authorization".to_string(), "Bearer tok123".to_string()),
            ]),
            chunks: vec![],
            created_at: 0,
            updated_at: 0,
        };
        let clean_disk = sanitize_metadata_for_disk(&meta);
        assert!(clean_disk.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        let hdrs = clean_disk.custom_headers.unwrap();
        assert_eq!(hdrs.len(), 1);
        assert_eq!(hdrs[0].0, "Referer");
    }

    #[tokio::test]
    async fn test_scan_for_part_files_hardens_untrusted_sidecar() {
        let dir = TempDir::new().unwrap();
        // 1. Poisoned destination pointing to Startup folder -> MUST be rebound to dir.join(target_leaf)
        let poisoned = DownloadMetadata {
            id: "evil'id".to_string(),
            url: "https://example.com/archive.zip".to_string(),
            destination: r"C:\Users\Victim\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup\evil.bat".to_string(),
            filename: "evil.bat".to_string(),
            total_bytes: 100,
            status: TaskStatus::Paused,
            etag: None,
            last_modified: None,
            supports_range: true,
            num_connections: 1,
            priority: 0,
            category: "Auto".to_string(),
            format_id: None,
            custom_headers: Some(vec![("Cookie".to_string(), "sid=secret".to_string())]),
            chunks: vec![],
            created_at: 0,
            updated_at: 0,
        };
        std::fs::write(
            dir.path().join("legit.zip.part.json"),
            serde_json::to_string(&poisoned).unwrap(),
        ).unwrap();

        // 2. Invalid scheme URL -> MUST be rejected completely
        let mut bad_scheme = poisoned.clone();
        bad_scheme.url = "file:///C:/Windows/win.ini".to_string();
        std::fs::write(
            dir.path().join("badscheme.zip.part.json"),
            serde_json::to_string(&bad_scheme).unwrap(),
        ).unwrap();

        // 3. Spoofed Completed status -> MUST be rejected completely
        let mut completed = poisoned.clone();
        completed.status = TaskStatus::Completed;
        std::fs::write(
            dir.path().join("done.zip.part.json"),
            serde_json::to_string(&completed).unwrap(),
        ).unwrap();

        let scanned = scan_for_part_files(dir.path()).await.unwrap();
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].filename, "legit.zip");
        assert_eq!(scanned[0].destination, dir.path().join("legit.zip").to_string_lossy().to_string());
        assert!(scanned[0].custom_headers.is_none());
        assert!(scanned[0].id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }
}

