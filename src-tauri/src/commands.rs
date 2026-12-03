use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::engine::chunker;
use crate::engine::downloader::{self, DownloadManager, TaskHandle, WorkerEvent};
use crate::engine::speed::SpeedMeter;
use crate::engine::storage;
use crate::engine::throttler::BandwidthThrottler;
use crate::engine::types::*;

/// Shared application state managed by Tauri.
pub struct AppState {
    pub manager: Arc<RwLock<DownloadManager>>,
}

/// Validate and ensure a user-selected default save directory exists.
fn validate_and_ensure_save_dir(raw_path: &str) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("Save directory path cannot be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("Invalid null byte in save directory path".to_string());
    }
    let pb = PathBuf::from(trimmed);
    if crate::engine::is_unc_path(&pb) {
        return Err("Network UNC paths are not permitted as a save directory".to_string());
    }
    if pb.exists() && !pb.is_dir() {
        return Err(format!("Path exists but is not a directory: {}", pb.display()));
    }
    std::fs::create_dir_all(&pb)
        .map_err(|e| format!("Failed to access/create save directory '{}': {}", pb.display(), e))?;
    Ok(pb)
}

/// Get the system's default download directory.
#[tauri::command]
pub fn get_default_save_path(state: State<'_, AppState>) -> String {
    state
        .manager
        .read()
        .default_download_dir
        .to_string_lossy()
        .to_string()
}

/// Update the default download directory used for new downloads and fallbacks.
#[tauri::command]
pub fn set_default_save_path(
    state: State<'_, AppState>,
    path: String,
) -> Result<String, String> {
    let pb = validate_and_ensure_save_dir(&path)?;
    let normalized = pb.to_string_lossy().to_string();
    state.manager.write().default_download_dir = pb;
    Ok(normalized)
}

/// Start a new download task.
#[tauri::command]
pub async fn start_download(
    state: State<'_, AppState>,
    app: AppHandle,
    request: serde_json::Value,
) -> Result<String, String> {
    // Support nested `{ "request": { ... } }` or flat `{ "url": ... }`
    let req_obj = if let Some(inner) = request.get("request") {
        inner
    } else {
        &request
    };

    // Fast path using typed NewDownloadRequest, with flexible fallback for string priority / map headers
    let typed_req = serde_json::from_value::<NewDownloadRequest>(req_obj.clone()).ok();

    let raw_url = typed_req
        .as_ref()
        .map(|r| r.url.as_str())
        .or_else(|| req_obj.get("url").and_then(|v| v.as_str()))
        .ok_or_else(|| "Missing 'url' parameter in download request".to_string())?;
    let url = crate::engine::extractor::MediaExtractor::clean_target_url(raw_url);

    let destination = typed_req
        .as_ref()
        .map(|r| r.destination.clone())
        .unwrap_or_else(|| {
            req_obj
                .get("destination")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        });

    let filename = typed_req
        .as_ref()
        .and_then(|r| r.filename.clone())
        .or_else(|| {
            req_obj
                .get("filename")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    let format_id = typed_req
        .as_ref()
        .and_then(|r| r.format.clone())
        .or_else(|| {
            req_obj
                .get("format")
                .or_else(|| req_obj.get("format_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    let num_connections = typed_req
        .as_ref()
        .and_then(|r| r.num_connections)
        .or_else(|| {
            req_obj
                .get("numConnections")
                .or_else(|| req_obj.get("num_connections"))
                .and_then(|v| {
                    v.as_u64()
                        .map(|n| n as usize)
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                })
        })
        .unwrap_or(DEFAULT_CONNECTIONS);

    let priority = typed_req
        .as_ref()
        .and_then(|r| r.priority)
        .or_else(|| {
            req_obj.get("priority").and_then(|v| {
                v.as_u64()
                    .map(|n| n as u8)
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
        })
        .unwrap_or(0);

    let category = typed_req
        .as_ref()
        .and_then(|r| r.category.clone())
        .unwrap_or_else(|| {
            req_obj
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("General")
                .to_string()
        });

    let headers: Option<Vec<(String, String)>> = typed_req
        .and_then(|r| r.headers)
        .or_else(|| {
            req_obj.get("headers").and_then(|h| {
                if let Some(arr) = h.as_array() {
                    let mut list = Vec::new();
                    for item in arr {
                        if let Some(pair) = item.as_array() {
                            if pair.len() >= 2 {
                                if let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_str()) {
                                    list.push((k.to_string(), v.to_string()));
                                }
                            }
                        }
                    }
                    Some(list)
                } else if let Some(map) = h.as_object() {
                    let mut list = Vec::new();
                    for (k, v) in map {
                        if let Some(val_str) = v.as_str() {
                            list.push((k.clone(), val_str.to_string()));
                        }
                    }
                    Some(list)
                } else {
                    None
                }
            })
        });

    let task_id = Uuid::new_v4().to_string();

    let default_dir = state.manager.read().default_download_dir.clone();
    let trimmed_dest = destination.trim();
    let dest_dir = if trimmed_dest.is_empty()
        || trimmed_dest.eq_ignore_ascii_case(r"C:\Users\User\Downloads")
        || crate::engine::is_unc_path(std::path::Path::new(trimmed_dest))
    {
        default_dir
    } else {
        PathBuf::from(trimmed_dest)
    };
    let _ = tokio::fs::create_dir_all(&dest_dir).await;

    // Unified media-vs-direct routing shared by start_download, pause_download, and resume_download
    let use_media_engine = should_use_media_engine(&url, filename.as_deref(), format_id.as_deref());
    if use_media_engine {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (prog_tx, mut prog_rx) = mpsc::channel::<(f64, f64, u64, u64, f64, bool, Option<String>)>(128);

        let requested_filename = filename.clone();
        let initial_name = filename
            .as_deref()
            .map(|f| downloader::clean_filename(f))
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "Video_Stream.mp4".to_string());
        let file_path = dest_dir.join(&initial_name);
        let now = chrono::Utc::now().timestamp_millis();

        let is_audio_cat = crate::engine::extractor::MediaExtractor::is_audio_only_format(format_id.as_deref());
        let effective_category = {
            let c_low = category.trim().to_ascii_lowercase();
            if c_low.is_empty() || c_low == "auto" || c_low == "auto-detect" || c_low == "general" || c_low == "other" {
                if is_audio_cat { "Music".to_string() } else { "Videos".to_string() }
            } else {
                category.clone()
            }
        };

        let metadata = DownloadMetadata {
            id: task_id.clone(),
            url: url.clone(),
            destination: file_path.to_string_lossy().to_string(),
            filename: initial_name,
            total_bytes: 0,
            status: TaskStatus::Downloading,
            etag: None,
            last_modified: None,
            supports_range: true,
            num_connections: num_connections.clamp(1, 32),
            priority,
            category: effective_category,
            format_id: format_id.clone(),
            custom_headers: headers.clone(),
            chunks: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        {
            let mut mgr = state.manager.write();
            mgr.tasks.insert(
                task_id.clone(),
                TaskHandle {
                    metadata,
                    speed_meter: SpeedMeter::new(),
                    cancel_token: cancel_tx,
                },
            );
        }
        {
            let all_tasks: Vec<_> = state.manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
            let _ = storage::save_tasks_db(&all_tasks).await;
        }

        let client_c = state.manager.read().http_client.clone();
        let url_c = url.clone();
        let dest_dir_ext = dest_dir.clone();
        let dest_dir_watch = dest_dir.clone();
        let cancel_c = cancel_rx.clone();
        let format_id_c = format_id.clone();
        let custom_fn_c = requested_filename;
        let media_headers_c: Vec<(String, String)> = headers.clone().unwrap_or_default();
        let app_err = app.clone();
        let task_id_err = task_id.clone();

        // First-run component setup can take a while on slow connections; tell the user instead
        // of showing a silent "0% · 0 B/s" row.
        {
            use crate::engine::extractor::MediaExtractor as MX;
            let mut missing: Vec<&str> = Vec::new();
            if MX::find_ytdlp_binary().is_none() { missing.push("yt-dlp"); }
            if MX::find_ffmpeg_binary().is_none() { missing.push("FFmpeg"); }
            if MX::is_youtube_url(&url) && MX::js_runtime_arg().is_none() { missing.push("JS Runtime"); }
            if !missing.is_empty() {
                let _ = app.emit("engine_notice", serde_json::json!({
                    "id": task_id,
                    "stage": "preparing_components",
                    "code": "preparing_components",
                    "components": missing,
                }));
            }
        }

        // Spawn platform stream extractor
        let (throttler_ext, max_retries_ext) = {
            let mgr = state.manager.read();
            (mgr.throttler.clone(), mgr.max_retries)
        };
        let mgr_err_arc = state.manager.clone();
        let conns_ext = num_connections.clamp(1, 16);
        tokio::spawn(async move {
            let rate_limit_bps = throttler_ext.get_limit().await;
            let res = crate::engine::extractor::MediaExtractor::download_media_stream(
                &client_c,
                &url_c,
                &dest_dir_ext,
                custom_fn_c.as_deref(),
                format_id_c.as_deref(),
                &media_headers_c,
                rate_limit_bps,
                max_retries_ext,
                conns_ext,
                prog_tx,
                cancel_c,
            ).await;
            if let Err(e) = res {
                let was_user_paused = {
                    let mgr = mgr_err_arc.read();
                    mgr.tasks
                        .get(&task_id_err)
                        .map(|h| h.metadata.status == TaskStatus::Paused)
                        .unwrap_or(true)
                };
                if !was_user_paused && !e.to_lowercase().contains("cancelled") {
                    eprintln!("[MediaExtractor Error] {}", e);
                    let _ = app_err.emit("download_error", serde_json::json!({
                        "id": task_id_err,
                        "message": e,
                    }));
                }
            }
        });

        // Watch progress
        let app_handle = app.clone();
        let task_id_c = task_id.clone();
        let mgr_arc = state.manager.clone();

        tokio::spawn(async move {
            let mut completed = false;
            let mut prev_downloaded = 0u64;
            while let Some((progress, speed, downloaded, total, eta_secs, is_comp, final_name_opt)) = prog_rx.recv().await {
                let raw_total = if total > 0 { total } else if downloaded > 0 { downloaded } else { 0 };
                let eff_downloaded = downloaded;
                let eff_total = raw_total.max(eff_downloaded);
                {
                    let mut mgr = mgr_arc.write();
                    if let Some(h) = mgr.tasks.get_mut(&task_id_c) {
                        if eff_downloaded > prev_downloaded {
                            h.speed_meter.record(eff_downloaded - prev_downloaded);
                            prev_downloaded = eff_downloaded;
                        }
                        h.metadata.total_bytes = eff_total;
                        if let Some(ref fname) = final_name_opt {
                            h.metadata.filename = fname.clone();
                            let new_dest = dest_dir_watch.join(fname);
                            h.metadata.destination = new_dest.to_string_lossy().to_string();
                        }
                        let prog_bp = (progress.clamp(0.0, 1.0) * 10000.0) as usize;
                        if h.metadata.chunks.is_empty() {
                            h.metadata.chunks.push(ChunkInfo {
                                index: 0,
                                start_byte: 0,
                                end_byte: eff_total,
                                current_byte: eff_downloaded,
                                completed: is_comp,
                                retry_count: prog_bp,
                            });
                        } else {
                            h.metadata.chunks[0].start_byte = 0;
                            h.metadata.chunks[0].current_byte = eff_downloaded;
                            h.metadata.chunks[0].end_byte = eff_total;
                            h.metadata.chunks[0].completed = is_comp;
                            h.metadata.chunks[0].retry_count = prog_bp;
                        }
                        if is_comp {
                            h.metadata.status = TaskStatus::Completed;
                            h.metadata.updated_at = chrono::Utc::now().timestamp_millis();
                            h.speed_meter.reset();
                            completed = true;
                        }
                    }
                }

                let (ev_fname, ev_dest) = {
                    let mgr = mgr_arc.read();
                    mgr.tasks
                        .get(&task_id_c)
                        .map(|h| (Some(h.metadata.filename.clone()), Some(h.metadata.destination.clone())))
                        .unwrap_or((None, None))
                };

                let payload = ProgressPayload {
                    id: task_id_c.clone(),
                    status: if is_comp { TaskStatus::Completed } else { TaskStatus::Downloading },
                    downloaded_bytes: eff_downloaded,
                    total_bytes: eff_total,
                    progress,
                    speed: if is_comp { 0.0 } else { speed },
                    chunks: vec![],
                    eta_secs: if is_comp { 0.0 } else { eta_secs },
                    filename: ev_fname,
                    destination: ev_dest,
                };

                let _ = app_handle.emit("download_progress", &payload);

                if is_comp {
                    let all_tasks: Vec<_> = mgr_arc.read().tasks.values().map(|h| h.metadata.clone()).collect();
                    let _ = storage::save_tasks_db(&all_tasks).await;
                    break;
                }
            }

            if !completed {
                let maybe_fail = {
                    let mut mgr = mgr_arc.write();
                    if let Some(h) = mgr.tasks.get_mut(&task_id_c) {
                        if h.metadata.status != TaskStatus::Completed && h.metadata.status != TaskStatus::Paused {
                            h.metadata.status = TaskStatus::Failed;
                            h.metadata.updated_at = chrono::Utc::now().timestamp_millis();
                            let payload = ProgressPayload {
                                id: task_id_c.clone(),
                                status: TaskStatus::Failed,
                                downloaded_bytes: 0,
                                total_bytes: 0,
                                progress: 0.0,
                                speed: 0.0,
                                chunks: vec![],
                                eta_secs: 0.0,
                                filename: Some(h.metadata.filename.clone()),
                                destination: Some(h.metadata.destination.clone()),
                            };
                            Some(payload)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(payload) = maybe_fail {
                    let _ = app_handle.emit("download_progress", &payload);
                    let all_tasks: Vec<_> = mgr_arc.read().tasks.values().map(|h| h.metadata.clone()).collect();
                    let _ = storage::save_tasks_db(&all_tasks).await;
                }
            }
        });

        return Ok(task_id);
    }

    // Direct HTTP/HTTPS Probe & multi-chunk download
    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };

    let probe = downloader::probe_url_with_headers(&client, &url, headers.as_deref()).await?;
    let effective_url = if !url.to_ascii_lowercase().starts_with("http://")
        && !url.to_ascii_lowercase().starts_with("https://")
    {
        probe.final_url.clone().unwrap_or_else(|| format!("https://{}", url.trim()))
    } else {
        url.clone()
    };

    // Determine filename:
    // 1. If caller provided an explicit descriptive filename (e.g. from browser extension or user), prioritize it!
    let explicit_name = filename.as_ref().filter(|f| {
        let f_trim = f.trim();
        let f_clean = crate::engine::downloader::clean_filename(f_trim);
        let f_lower = f_clean.to_lowercase();
        !f_clean.is_empty() 
            && f_clean != "download" 
            && f_clean != "download.dat"
            && f_clean != "video" 
            && f_clean != "video.mp4"
            && f_lower != "instagram.mp4"
            && f_lower != "youtube.mp4"
            && f_lower != "facebook.mp4"
            && f_lower != "tiktok.mp4"
            && !f_lower.starts_with("download_")
            && !f_lower.starts_with("instagram_video_")
    });

    let candidate_raw = if let Some(exp) = explicit_name {
        let safe_name = crate::engine::downloader::clean_filename(exp);
        if !safe_name.contains('.') {
            if let Some(ref ct) = probe.content_type {
                let ct_l = ct.to_ascii_lowercase();
                let ext = if ct_l.contains("video") || ct_l.contains("mp4") { "mp4" }
                    else if ct_l.contains("audio") || ct_l.contains("mpeg") { "mp3" }
                    else if ct_l.contains("png") { "png" }
                    else if ct_l.contains("jpeg") || ct_l.contains("jpg") { "jpg" }
                    else if ct_l.contains("webp") { "webp" }
                    else if ct_l.contains("gif") { "gif" }
                    else if ct_l.contains("svg") { "svg" }
                    else if ct_l.contains("zip") { "zip" }
                    else if ct_l.contains("pdf") { "pdf" }
                    else { "dat" };
                format!("{}.{}", safe_name, ext)
            } else {
                format!("{}.dat", safe_name)
            }
        } else {
            safe_name
        }
    } else if let Some(suggested) = probe.suggested_filename {
        let s_clean = crate::engine::downloader::clean_filename(&suggested);
        if !s_clean.is_empty() && s_clean != "download" && !s_clean.starts_with("download_") {
            s_clean
        } else {
            filename
                .as_deref()
                .map(|f| crate::engine::downloader::clean_filename(f))
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| format!("download_{}.dat", &task_id[..8]))
        }
    } else {
        filename
            .as_deref()
            .map(|f| crate::engine::downloader::clean_filename(f))
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| format!("download_{}.dat", &task_id[..8]))
    };

    // Path Traversal Defense: ALWAYS sanitize final leaf filename regardless of branch taken
    let raw_filename = std::path::Path::new(&crate::engine::downloader::clean_filename(&candidate_raw))
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.replace("..", "_"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("download_{}.dat", &task_id[..8]));

    // Auto-resolve duplicate filenames (e.g. video (1).mp4) to prevent data overwrite
    let filename = storage::resolve_unique_filename(&dest_dir, &raw_filename);
    let file_path = dest_dir.join(&filename);
    let url = effective_url;

    let total_bytes = probe.content_length;

    // Pre-flight Disk Space Check (fail fast before pre-allocation or network usage)
    if probe.content_length > 0 {
        if let Ok(available_space) = storage::get_available_disk_space(&dest_dir) {
            let safety_margin = 10 * 1024 * 1024; // 10MB safety buffer
            if available_space < total_bytes.saturating_add(safety_margin) {
                let req_mb = total_bytes / (1024 * 1024);
                let avail_mb = available_space / (1024 * 1024);
                return Err(format!(
                    "Not enough disk space: {} MB required, but only {} MB available in {}",
                    req_mb,
                    avail_mb,
                    dest_dir.display()
                ));
            }
        }
    }

    let effective_conns = if probe.supports_range && probe.content_length > 0 {
        if url.contains("fbcdn.net") || url.contains("cdninstagram.com") {
            1 // Facebook CDN throttles or breaks on parallel range requests
        } else {
            num_connections.clamp(1, 32)
        }
    } else {
        1
    };

    let chunks = if total_bytes > 0 {
        chunker::calculate_chunks(total_bytes, effective_conns)
    } else {
        vec![ChunkInfo {
            index: 0,
            start_byte: 0,
            end_byte: 0,
            current_byte: 0,
            completed: false,
            retry_count: 0,
        }]
    };

    // Pre-allocate file only when server reported an exact Content-Length
    if total_bytes > 0 {
        let _ = storage::preallocate_file(&file_path, total_bytes).await;
    }

    let now = chrono::Utc::now().timestamp_millis();

    let metadata = DownloadMetadata {
        id: task_id.clone(),
        url: url.clone(),
        destination: file_path.to_string_lossy().to_string(),
        filename: filename.clone(),
        total_bytes,
        status: TaskStatus::Downloading,
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        supports_range: probe.supports_range,
        num_connections: effective_conns,
        priority,
        category,
        format_id: None,
        custom_headers: headers.clone(),
        chunks: chunks.clone(),
        created_at: now,
        updated_at: now,
    };

    // Save initial .part.json
    let _ = storage::save_part_json_atomic(&file_path, &metadata).await;

    // Create cancel token
    let (cancel_tx, cancel_rx) = watch::channel(false);

    // Register task in state and persist tasks_db immediately so crash/exit never loses the task
    {
        let mut mgr = state.manager.write();
        mgr.tasks.insert(
            task_id.clone(),
            TaskHandle {
                metadata: metadata.clone(),
                speed_meter: SpeedMeter::new(),
                cancel_token: cancel_tx,
            },
        );
    }
    {
        let all_tasks: Vec<_> = state.manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
        let _ = storage::save_tasks_db(&all_tasks).await;
    }

    // Spawn chunk workers with shared event channel and dynamic limit tracking
    let (throttler, max_retries) = {
        let mgr = state.manager.read();
        (mgr.throttler.clone(), mgr.max_retries)
    };
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>(4096);
    // Pre-populate atomic limits for ALL chunks before spawning workers so fast work-stealing can never miss a donor
    let chunk_limits: downloader::ChunkLimitMap = {
        let mut map = std::collections::HashMap::with_capacity(chunks.len());
        for c in &chunks {
            map.insert(c.index, Arc::new(std::sync::atomic::AtomicU64::new(c.end_byte)));
        }
        Arc::new(parking_lot::RwLock::new(map))
    };

    for chunk in &chunks {
        if chunk.completed {
            continue;
        }
        let client_c = client.clone();
        let url_c = url.clone();
        let chunk_c = chunk.clone();
        let file_path_c = file_path.clone();
        let throttler_c = throttler.clone();
        let cancel_rx_c = cancel_rx.clone();
        let headers_c = headers.clone();
        let tx = event_tx.clone();
        let limits_c = Some(chunk_limits.clone());

        tokio::spawn(async move {
            downloader::download_chunk_with_retry(
                client_c,
                url_c,
                chunk_c,
                file_path_c,
                throttler_c,
                tx,
                cancel_rx_c,
                headers_c,
                limits_c,
                max_retries,
            )
            .await;
        });
    }

    // CRITICAL: hold WeakSender (not strong Sender) in CoordinatorContext so `event_rx.recv()`
    // returns `None` immediately when all chunk workers exit (on failure, pause, or cancel)!
    let coordinator_ctx = CoordinatorContext {
        client: client.clone(),
        throttler: throttler.clone(),
        event_tx: event_tx.downgrade(),
        cancel_rx: cancel_rx.clone(),
        custom_headers: headers.clone(),
        chunk_limits: chunk_limits.clone(),
        max_retries,
    };
    drop(event_tx);

    // Spawn Coordinator task
    let manager_arc = state.manager.clone();
    let app_handle = app.clone();
    let task_id_c = task_id.clone();
    let file_path_c = file_path.clone();

    tokio::spawn(async move {
        run_coordinator(
            manager_arc,
            app_handle,
            task_id_c,
            file_path_c,
            event_rx,
            Some(coordinator_ctx),
        )
        .await;
    });

    // Emit initial progress event
    let payload = ProgressPayload {
        id: task_id.clone(),
        status: TaskStatus::Downloading,
        downloaded_bytes: 0,
        total_bytes,
        progress: 0.0,
        speed: 0.0,
        chunks: chunks
            .iter()
            .map(|c| ChunkProgressSnapshot {
                index: c.index,
                downloaded: c.downloaded(),
                total: c.total_size(),
                speed: 0.0,
                completed: c.completed,
            })
            .collect(),
        eta_secs: 0.0,
        filename: Some(filename.clone()),
        destination: Some(file_path.to_string_lossy().to_string()),
    };

    let _ = app.emit("download_progress", &payload);

    Ok(task_id)
}

/// Unified check determining whether a task should run on the yt-dlp media extractor vs direct HTTP engine.
fn should_use_media_engine(url: &str, filename: Option<&str>, format_id: Option<&str>) -> bool {
    let fn_is_direct = filename
        .map(crate::engine::extractor::MediaExtractor::is_likely_direct_file)
        .unwrap_or(false);
    let url_is_direct = crate::engine::extractor::MediaExtractor::is_likely_direct_file(url);
    let is_direct_file = fn_is_direct || url_is_direct;
    !is_direct_file
        && (crate::engine::extractor::MediaExtractor::is_platform_url(url) || format_id.is_some())
}

/// Context needed by the coordinator to dynamically spawn work-stealing workers.
#[derive(Clone)]
pub struct CoordinatorContext {
    pub client: reqwest::Client,
    pub throttler: BandwidthThrottler,
    pub event_tx: mpsc::WeakSender<WorkerEvent>,
    pub cancel_rx: watch::Receiver<bool>,
    pub custom_headers: Option<Vec<(String, String)>>,
    pub chunk_limits: downloader::ChunkLimitMap,
    pub max_retries: usize,
}

/// Download Coordinator Loop that processes worker events, updates metadata,
/// smooths speed, handles dynamic work stealing, and notifies the frontend.
async fn run_coordinator(
    manager: Arc<RwLock<DownloadManager>>,
    app: AppHandle,
    task_id: String,
    file_path: PathBuf,
    mut event_rx: mpsc::Receiver<WorkerEvent>,
    coordinator_ctx: Option<CoordinatorContext>,
) {
    let mut last_emit = tokio::time::Instant::now();
    let mut last_part_save = tokio::time::Instant::now();
    let mut buffered_offsets: std::collections::HashMap<usize, u64> = std::collections::HashMap::new();
    let mut buffered_bytes: u64 = 0;

    let mut last_chunk_error: Option<String> = None;

    while let Some(event) = event_rx.recv().await {
        let is_chunk_terminal = matches!(event, WorkerEvent::ChunkDone { .. } | WorkerEvent::ChunkError { .. });

        if let WorkerEvent::Progress { chunk_index, bytes_written, new_offset } = &event {
            buffered_offsets.insert(*chunk_index, *new_offset);
            buffered_bytes += bytes_written;
        } else if let WorkerEvent::ChunkError { error, will_retry, .. } = &event {
            if !will_retry || last_chunk_error.is_none() {
                last_chunk_error = Some(error.clone());
            }
        }

        // Throttle write-lock acquisition to once every 100ms, or immediately on chunk terminal events
        if !is_chunk_terminal && last_emit.elapsed() < Duration::from_millis(100) {
            continue;
        }

        let pending_offsets = std::mem::take(&mut buffered_offsets);
        let pending_bytes = std::mem::replace(&mut buffered_bytes, 0);

        let (is_completed, payload, periodic_meta) = {
            let mut mgr = manager.write();
            if let Some(handle) = mgr.tasks.get_mut(&task_id) {
                // Apply buffered progress
                for (idx, offset) in pending_offsets {
                    if idx < handle.metadata.chunks.len() {
                        handle.metadata.chunks[idx].current_byte = offset;
                    }
                }
                if pending_bytes > 0 {
                    handle.speed_meter.record(pending_bytes);
                }

                // Apply terminal events
                match event {
                    WorkerEvent::ChunkDone { chunk_index } => {
                        if chunk_index < handle.metadata.chunks.len() {
                            let c = &mut handle.metadata.chunks[chunk_index];
                            c.completed = true;
                            // CRITICAL: For unknown-length downloads (end_byte == 0, total_bytes == 0),
                            // NEVER overwrite current_byte to 0+1=1! Keep actual downloaded bytes.
                            if c.end_byte > 0 {
                                c.current_byte = c.end_byte + 1;
                            } else if c.current_byte > 0 {
                                c.end_byte = c.current_byte - 1;
                            }
                        }

                        // Dynamic Work Stealing: An idle worker steals remaining work from longest active chunk
                        let all_chunks_done = handle.metadata.chunks.iter().all(|c| c.completed);
                        if !all_chunks_done && handle.metadata.supports_range && handle.metadata.chunks.len() < 32 {
                            if let Some(ref ctx) = coordinator_ctx {
                                if let Some(c_tx) = ctx.event_tx.upgrade() {
                                    if let Some((donor_idx, new_chunk)) = crate::engine::chunker::steal_work(&mut handle.metadata.chunks) {
                                        // Update donor chunk's atomic limit
                                        {
                                            let limits = ctx.chunk_limits.read();
                                            if let Some(donor_atomic) = limits.get(&donor_idx) {
                                                donor_atomic.store(handle.metadata.chunks[donor_idx].end_byte, std::sync::atomic::Ordering::SeqCst);
                                            }
                                        }
                                        // Register new chunk's atomic limit
                                        {
                                            let mut limits = ctx.chunk_limits.write();
                                            limits.insert(new_chunk.index, Arc::new(std::sync::atomic::AtomicU64::new(new_chunk.end_byte)));
                                        }

                                        let c_client = ctx.client.clone();
                                        let c_url = handle.metadata.url.clone();
                                        let c_chunk = new_chunk.clone();
                                        let c_path = file_path.clone();
                                        let c_throttler = ctx.throttler.clone();
                                        let c_cancel = ctx.cancel_rx.clone();
                                        let c_headers = ctx.custom_headers.clone();
                                        let c_limits = Some(ctx.chunk_limits.clone());
                                        let c_retries = ctx.max_retries;

                                        handle.metadata.chunks.push(new_chunk);

                                        tokio::spawn(async move {
                                            downloader::download_chunk_with_retry(
                                                c_client,
                                                c_url,
                                                c_chunk,
                                                c_path,
                                                c_throttler,
                                                c_tx,
                                                c_cancel,
                                                c_headers,
                                                c_limits,
                                                c_retries,
                                            ).await;
                                        });
                                    }
                                }
                            }
                        }
                    }
                    WorkerEvent::ChunkError { chunk_index, error, will_retry } => {
                        eprintln!("[SuperIDM] Chunk {} error: {} (retry: {})", chunk_index, error, will_retry);
                    }
                    WorkerEvent::Progress { .. } => {}
                }

                let all_done = handle.metadata.chunks.iter().all(|c| c.completed);
                if all_done {
                    handle.metadata.status = TaskStatus::Completed;
                    let dld = handle.metadata.downloaded_bytes();
                    if handle.metadata.total_bytes == 0 {
                        handle.metadata.total_bytes = dld;
                    }
                }

                let is_comp = handle.metadata.status == TaskStatus::Completed;
                let spd = if is_comp { 0.0 } else { handle.speed_meter.speed_bps() };
                let dld = if is_comp && handle.metadata.total_bytes > 0 { handle.metadata.total_bytes } else { handle.metadata.downloaded_bytes() };
                let tot = handle.metadata.total_bytes;
                let prog = if is_comp { 1.0 } else { handle.metadata.progress() };
                let eta = if !is_comp && spd > 0.0 && tot > dld {
                    (tot - dld) as f64 / spd
                } else {
                    0.0
                };

                let pl = ProgressPayload {
                    id: task_id.clone(),
                    status: handle.metadata.status.clone(),
                    downloaded_bytes: dld,
                    total_bytes: tot,
                    progress: prog,
                    speed: spd,
                    chunks: handle
                        .metadata
                        .chunks
                        .iter()
                        .map(|c| ChunkProgressSnapshot {
                            index: c.index,
                            downloaded: c.downloaded(),
                            total: c.total_size(),
                            speed: 0.0,
                            completed: c.completed,
                        })
                        .collect(),
                    eta_secs: eta,
                    filename: Some(handle.metadata.filename.clone()),
                    destination: Some(handle.metadata.destination.clone()),
                };

                let checkpoint = if !is_comp && last_part_save.elapsed() >= Duration::from_secs(3) {
                    Some(handle.metadata.clone())
                } else {
                    None
                };

                (all_done, Some(pl), checkpoint)
            } else {
                (false, None, None)
            }
        };

        if let Some(meta_snap) = periodic_meta {
            let _ = storage::save_part_json_atomic(&file_path, &meta_snap).await;
            last_part_save = tokio::time::Instant::now();
        }

        if let Some(mut pl) = payload {
            if is_completed {
                // Truncate/flush physical file safely: only truncate when exact total_bytes was known;
                // for unknown-size downloads, sync reported size to actual disk length so we never truncate data!
                if let Ok(file) = storage::open_shared_file(&file_path) {
                    let disk_len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
                    if pl.total_bytes > 0 && disk_len >= pl.total_bytes {
                        let _ = file.set_len(pl.total_bytes).await;
                    } else if disk_len > pl.downloaded_bytes {
                        pl.downloaded_bytes = disk_len;
                        pl.total_bytes = disk_len;
                        let mut mgr = manager.write();
                        if let Some(h) = mgr.tasks.get_mut(&task_id) {
                            h.metadata.total_bytes = disk_len;
                        }
                    }
                    let _ = file.sync_all().await;
                }
                let _ = app.emit("download_progress", &pl);
                let _ = storage::delete_part_json(&file_path).await;
                let (task_fname, all_tasks, should_auto_extract): (String, Vec<DownloadMetadata>, bool) = {
                    let mgr = manager.read();
                    let fname = mgr.tasks.get(&task_id).map(|h| h.metadata.filename.clone()).unwrap_or_else(|| "الملف".to_string());
                    let tasks: Vec<DownloadMetadata> = mgr.tasks.values().map(|h| h.metadata.clone()).collect();
                    (fname, tasks, mgr.auto_extract)
                };
                let _ = storage::save_tasks_db(&all_tasks).await;

                // Auto-extract supported archives (.zip, .tar, .tar.gz, .tgz, .gz) when enabled
                if should_auto_extract && storage::is_supported_archive(&file_path) {
                    let fp_extract = file_path.clone();
                    let app_ext = app.clone();
                    let tid_ext = task_id.clone();
                    let fname_ext = task_fname.clone();
                    tokio::spawn(async move {
                        match tokio::task::spawn_blocking(move || storage::extract_archive_to_folder(&fp_extract)).await {
                            Ok(Ok((extracted_dir, files_count))) => {
                                crate::engine::extractor::record_engine_log(format!(
                                    "[auto-extract] Extracted {} ({} file(s)) -> {}",
                                    fname_ext,
                                    files_count,
                                    extracted_dir.display()
                                ));
                                let _ = app_ext.emit("archive_extracted", serde_json::json!({
                                    "id": tid_ext,
                                    "filename": fname_ext,
                                    "extracted_dir": extracted_dir.to_string_lossy().to_string(),
                                    "files_count": files_count,
                                }));
                            }
                            Ok(Err(e)) => {
                                crate::engine::extractor::record_engine_log(format!(
                                    "[auto-extract] Failed for {}: {}",
                                    fname_ext, e
                                ));
                            }
                            Err(e) => {
                                crate::engine::extractor::record_engine_log(format!(
                                    "[auto-extract] Task join error for {}: {}",
                                    fname_ext, e
                                ));
                            }
                        }
                    });
                }

                // Completion toast notification is dispatched cleanly via the frontend's
                // localized `notify_download_complete` call (respecting `show_notifications`),
                // preventing duplicate Windows Toasts on direct downloads.

                break;
            } else {
                let _ = app.emit("download_progress", &pl);
                last_emit = tokio::time::Instant::now();
            }
        }
    }

    // Flush any remaining buffered chunk offsets (e.g. final bytes written right as Pause fired)
    let (failure_payload, paused_meta_to_save) = {
        let mut mgr = manager.write();
        if let Some(handle) = mgr.tasks.get_mut(&task_id) {
            for (idx, offset) in buffered_offsets {
                if idx < handle.metadata.chunks.len() {
                    handle.metadata.chunks[idx].current_byte = offset;
                }
            }
            if handle.metadata.status == TaskStatus::Paused {
                (None, Some(handle.metadata.clone()))
            } else if handle.metadata.status == TaskStatus::Downloading {
                handle.metadata.status = TaskStatus::Failed;
                handle.speed_meter = SpeedMeter::new();
                (
                    Some(ProgressPayload {
                        id: task_id.clone(),
                        status: TaskStatus::Failed,
                        downloaded_bytes: handle.metadata.downloaded_bytes(),
                        total_bytes: handle.metadata.total_bytes,
                        progress: handle.metadata.progress(),
                        speed: 0.0,
                        chunks: handle
                            .metadata
                            .chunks
                            .iter()
                            .map(|c| ChunkProgressSnapshot {
                                index: c.index,
                                downloaded: c.downloaded(),
                                total: c.total_size(),
                                speed: 0.0,
                                completed: c.completed,
                            })
                            .collect(),
                        eta_secs: 0.0,
                        filename: Some(handle.metadata.filename.clone()),
                        destination: Some(handle.metadata.destination.clone()),
                    }),
                    None,
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    };

    if let Some(paused_meta) = paused_meta_to_save {
        let _ = storage::save_part_json_atomic(&file_path, &paused_meta).await;
        let all_tasks: Vec<_> = manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
        let _ = storage::save_tasks_db(&all_tasks).await;
    }

    if let Some(pl) = failure_payload {
        let _ = app.emit("download_progress", &pl);
        let err_msg = last_chunk_error.unwrap_or_else(|| "Download failed after retries".to_string());
        let _ = app.emit(
            "download_error",
            serde_json::json!({ "id": task_id, "error": err_msg }),
        );
        let all_tasks: Vec<_> = manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
        let _ = storage::save_tasks_db(&all_tasks).await;
    }
}

/// Pause a download task.
#[tauri::command]
pub async fn pause_download(
    state: State<'_, AppState>,
    app: AppHandle,
    task_id: Option<String>,
    #[allow(non_snake_case)]
    taskId: Option<String>,
) -> Result<(), String> {
    let id = task_id.or(taskId).ok_or_else(|| "Missing task_id".to_string())?;
    let (file_path_opt, metadata_opt, payload_opt) = {
        let mut mgr = state.manager.write();
        if let Some(handle) = mgr.tasks.get_mut(&id) {
            let _ = handle.cancel_token.send(true);
            handle.metadata.status = TaskStatus::Paused;
            handle.speed_meter = SpeedMeter::new();
            let file_path = PathBuf::from(&handle.metadata.destination);
            let meta = handle.metadata.clone();

            let pl = ProgressPayload {
                id: id.clone(),
                status: TaskStatus::Paused,
                downloaded_bytes: handle.metadata.downloaded_bytes(),
                total_bytes: handle.metadata.total_bytes,
                progress: handle.metadata.progress(),
                speed: 0.0,
                chunks: handle.metadata.chunks.iter().map(|c| ChunkProgressSnapshot {
                    index: c.index,
                    downloaded: c.downloaded(),
                    total: c.total_size(),
                    speed: 0.0,
                    completed: c.completed,
                }).collect(),
                eta_secs: 0.0,
                filename: Some(handle.metadata.filename.clone()),
                destination: Some(handle.metadata.destination.clone()),
            };
            (Some(file_path), Some(meta), Some(pl))
        } else {
            (None, None, None)
        }
    };

    if let (Some(fp), Some(meta), Some(pl)) = (file_path_opt, metadata_opt, payload_opt) {
        let is_media = should_use_media_engine(&meta.url, Some(&meta.filename), meta.format_id.as_deref())
            || (meta.chunks.len() <= 1 && meta.chunks.first().map(|c| c.end_byte == 0 && meta.total_bytes == 0).unwrap_or(true));
        if !is_media {
            let _ = storage::save_part_json_atomic(&fp, &meta).await;
        }
        let _ = app.emit("download_progress", &pl);
        let all_tasks: Vec<_> = state.manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
        let _ = storage::save_tasks_db(&all_tasks).await;
    }

    Ok(())
}

/// Resume a download task.
#[tauri::command]
pub async fn resume_download(
    state: State<'_, AppState>,
    app: AppHandle,
    task_id: Option<String>,
    #[allow(non_snake_case)]
    taskId: Option<String>,
) -> Result<(), String> {
    let id = task_id.or(taskId).ok_or_else(|| "Missing task_id".to_string())?;
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (metadata, client, throttler) = {
        let mut mgr = state.manager.write();
        if let Some(handle) = mgr.tasks.get_mut(&id) {
            // Prevent spawning duplicate concurrent workers if already Downloading or Completed
            if handle.metadata.status == TaskStatus::Downloading || handle.metadata.status == TaskStatus::Completed {
                return Ok(());
            }
            // Signal any prior token cleanly before installing the fresh one
            let _ = handle.cancel_token.send(true);
            handle.metadata.status = TaskStatus::Downloading;
            handle.cancel_token = cancel_tx;
            (
                handle.metadata.clone(),
                mgr.http_client.clone(),
                mgr.throttler.clone(),
            )
        } else {
            return Err("Task not found".into());
        }
    };

    // Unified media-vs-direct routing (covers all ~55 platforms identically to start_download!)
    if should_use_media_engine(&metadata.url, Some(&metadata.filename), metadata.format_id.as_deref())
        || metadata.chunks.is_empty()
    {
        let dest_path = PathBuf::from(&metadata.destination);
        let dest_dir = if dest_path.is_dir() {
            dest_path
        } else {
            dest_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| state.manager.read().default_download_dir.clone())
        };
        let (prog_tx, mut prog_rx) = mpsc::channel(128);
        let url_c = metadata.url.clone();
        let format_id_c = metadata.format_id.clone();
        let custom_fn_c = Some(metadata.filename.clone());
        let media_headers_c: Vec<(String, String)> = metadata.custom_headers.clone().unwrap_or_default();
        let conns_c = metadata.num_connections.clamp(1, 16);
        let dest_dir_ext = dest_dir.clone();
        let dest_dir_watch = dest_dir.clone();
        let cancel_c = cancel_rx.clone();

        let (client_c, throttler_c, max_retries_c) = {
            let mgr = state.manager.read();
            (mgr.http_client.clone(), mgr.throttler.clone(), mgr.max_retries)
        };
        let mgr_err_arc = state.manager.clone();
        let app_err = app.clone();
        let task_id_err = id.clone();
        tokio::spawn(async move {
            let rate_limit_bps = throttler_c.get_limit().await;
            if let Err(e) = crate::engine::extractor::MediaExtractor::download_media_stream(
                &client_c,
                &url_c,
                &dest_dir_ext,
                custom_fn_c.as_deref(),
                format_id_c.as_deref(),
                &media_headers_c,
                rate_limit_bps,
                max_retries_c,
                conns_c,
                prog_tx,
                cancel_c,
            ).await {
                let was_user_paused = {
                    let mgr = mgr_err_arc.read();
                    mgr.tasks
                        .get(&task_id_err)
                        .map(|h| h.metadata.status == TaskStatus::Paused)
                        .unwrap_or(true)
                };
                if !was_user_paused && !e.to_lowercase().contains("cancelled") {
                    eprintln!("[MediaExtractor Resume Error] {}", e);
                    let _ = app_err.emit("download_error", serde_json::json!({
                        "id": task_id_err,
                        "message": e,
                    }));
                }
            }
        });

        let app_handle = app.clone();
        let task_id_c = id.clone();
        let mgr_arc = state.manager.clone();

        tokio::spawn(async move {
            let mut completed = false;
            let mut prev_downloaded = 0u64;
            while let Some((progress, speed, downloaded, total, eta_secs, is_comp, final_name_opt)) = prog_rx.recv().await {
                let raw_total = if total > 0 { total } else if downloaded > 0 { downloaded } else { 0 };
                let eff_downloaded = downloaded;
                let eff_total = raw_total.max(eff_downloaded);
                {
                    let mut mgr = mgr_arc.write();
                    if let Some(h) = mgr.tasks.get_mut(&task_id_c) {
                        if eff_downloaded > prev_downloaded {
                            h.speed_meter.record(eff_downloaded - prev_downloaded);
                            prev_downloaded = eff_downloaded;
                        }
                        h.metadata.total_bytes = eff_total;
                        if let Some(ref fname) = final_name_opt {
                            h.metadata.filename = fname.clone();
                            let new_dest = dest_dir_watch.join(fname);
                            h.metadata.destination = new_dest.to_string_lossy().to_string();
                        }
                        let prog_bp = (progress.clamp(0.0, 1.0) * 10000.0) as usize;
                        if h.metadata.chunks.is_empty() {
                            h.metadata.chunks.push(ChunkInfo {
                                index: 0,
                                start_byte: 0,
                                end_byte: eff_total,
                                current_byte: eff_downloaded,
                                completed: is_comp,
                                retry_count: prog_bp,
                            });
                        } else {
                            h.metadata.chunks[0].current_byte = eff_downloaded;
                            h.metadata.chunks[0].end_byte = eff_total;
                            h.metadata.chunks[0].completed = is_comp;
                            h.metadata.chunks[0].retry_count = prog_bp;
                        }
                        if is_comp {
                            h.metadata.status = TaskStatus::Completed;
                            h.metadata.updated_at = chrono::Utc::now().timestamp_millis();
                            h.speed_meter.reset();
                            completed = true;
                        }
                    }
                }

                let (ev_fname, ev_dest) = {
                    let mgr = mgr_arc.read();
                    mgr.tasks
                        .get(&task_id_c)
                        .map(|h| (Some(h.metadata.filename.clone()), Some(h.metadata.destination.clone())))
                        .unwrap_or((None, None))
                };

                let payload = ProgressPayload {
                    id: task_id_c.clone(),
                    status: if is_comp { TaskStatus::Completed } else { TaskStatus::Downloading },
                    downloaded_bytes: eff_downloaded,
                    total_bytes: eff_total,
                    progress,
                    speed: if is_comp { 0.0 } else { speed },
                    chunks: vec![],
                    eta_secs: if is_comp { 0.0 } else { eta_secs },
                    filename: ev_fname,
                    destination: ev_dest,
                };

                let _ = app_handle.emit("download_progress", &payload);

                if is_comp {
                    let all_tasks: Vec<_> = mgr_arc.read().tasks.values().map(|h| h.metadata.clone()).collect();
                    let _ = storage::save_tasks_db(&all_tasks).await;
                    break;
                }
            }

            if !completed {
                let maybe_fail = {
                    let mut mgr = mgr_arc.write();
                    if let Some(h) = mgr.tasks.get_mut(&task_id_c) {
                        if h.metadata.status != TaskStatus::Completed && h.metadata.status != TaskStatus::Paused {
                            h.metadata.status = TaskStatus::Failed;
                            h.metadata.updated_at = chrono::Utc::now().timestamp_millis();
                            Some(ProgressPayload {
                                id: task_id_c.clone(),
                                status: TaskStatus::Failed,
                                downloaded_bytes: 0,
                                total_bytes: 0,
                                progress: 0.0,
                                speed: 0.0,
                                chunks: vec![],
                                eta_secs: 0.0,
                                filename: Some(h.metadata.filename.clone()),
                                destination: Some(h.metadata.destination.clone()),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(payload) = maybe_fail {
                    let _ = app_handle.emit("download_progress", &payload);
                    let all_tasks: Vec<_> = mgr_arc.read().tasks.values().map(|h| h.metadata.clone()).collect();
                    let _ = storage::save_tasks_db(&all_tasks).await;
                }
            }
        });

        return Ok(());
    }

    // Direct multi-chunk resume with sidecar recovery, ETag consistency check, and work stealing
    let file_path = PathBuf::from(&metadata.destination);
    let mut resume_meta = metadata.clone();

    // 1. Recover fresher chunk offsets from `.part.json` sidecar if present
    if let Ok(Some(sidecar)) = storage::load_part_json(&file_path).await {
        if sidecar.url == resume_meta.url
            && !sidecar.chunks.is_empty()
            && sidecar.downloaded_bytes() > resume_meta.downloaded_bytes()
        {
            resume_meta.chunks = sidecar.chunks;
            resume_meta.total_bytes = sidecar.total_bytes.max(resume_meta.total_bytes);
            if resume_meta.etag.is_none() {
                resume_meta.etag = sidecar.etag;
            }
            if resume_meta.last_modified.is_none() {
                resume_meta.last_modified = sidecar.last_modified;
            }
            if resume_meta.custom_headers.is_none() {
                resume_meta.custom_headers = sidecar.custom_headers;
            }
            let mut mgr = state.manager.write();
            if let Some(handle) = mgr.tasks.get_mut(&id) {
                handle.metadata.chunks = resume_meta.chunks.clone();
                handle.metadata.total_bytes = resume_meta.total_bytes;
            }
        }
    }

    // 2. If partial file was deleted from disk, reset chunks AND persist reset back to manager
    //    (otherwise run_coordinator sees stale completed=true chunks and declares premature completion!)
    if !file_path.exists() {
        for c in &mut resume_meta.chunks {
            c.current_byte = c.start_byte;
            c.completed = false;
            c.retry_count = 0;
        }
        {
            let mut mgr = state.manager.write();
            if let Some(handle) = mgr.tasks.get_mut(&id) {
                handle.metadata.chunks = resume_meta.chunks.clone();
            }
        }
        if let Some(parent) = file_path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if resume_meta.total_bytes > 0 {
            let _ = storage::preallocate_file(&file_path, resume_meta.total_bytes).await;
        }
    }

    // 3. Verify remote file hasn't changed on the server (using saved custom_headers for Auth/Cookies!)
    if let Ok(probe) = downloader::probe_url_with_headers(&client, &resume_meta.url, resume_meta.custom_headers.as_deref()).await {
        if !downloader::validate_consistency(&resume_meta, &probe) {
            crate::engine::extractor::record_engine_log(format!(
                "[resume] Remote file changed on server for {}; resetting chunks for clean download",
                resume_meta.filename
            ));
            let new_total = probe.content_length;
            let new_chunks = if new_total > 0 {
                let effective_conns = if probe.supports_range { resume_meta.num_connections } else { 1 };
                chunker::calculate_chunks(new_total, effective_conns)
            } else {
                vec![ChunkInfo {
                    index: 0,
                    start_byte: 0,
                    end_byte: 0,
                    current_byte: 0,
                    completed: false,
                    retry_count: 0,
                }]
            };
            if new_total > 0 {
                let _ = storage::preallocate_file(&file_path, new_total).await;
            }
            resume_meta.total_bytes = new_total;
            resume_meta.etag = probe.etag;
            resume_meta.last_modified = probe.last_modified;
            resume_meta.supports_range = probe.supports_range;
            resume_meta.chunks = new_chunks;
            let mut mgr = state.manager.write();
            if let Some(handle) = mgr.tasks.get_mut(&id) {
                handle.metadata.total_bytes = resume_meta.total_bytes;
                handle.metadata.etag = resume_meta.etag.clone();
                handle.metadata.last_modified = resume_meta.last_modified.clone();
                handle.metadata.supports_range = resume_meta.supports_range;
                handle.metadata.chunks = resume_meta.chunks.clone();
            }
        }
    }

    // Handle case where all chunks were already completed before pause/restart
    if !resume_meta.chunks.is_empty() && resume_meta.chunks.iter().all(|c| c.completed) && file_path.is_file() {
        let completed_pl = {
            let mut mgr = state.manager.write();
            if let Some(handle) = mgr.tasks.get_mut(&id) {
                handle.metadata.status = TaskStatus::Completed;
                handle.metadata.updated_at = chrono::Utc::now().timestamp_millis();
                Some(ProgressPayload {
                    id: id.clone(),
                    status: TaskStatus::Completed,
                    downloaded_bytes: handle.metadata.total_bytes,
                    total_bytes: handle.metadata.total_bytes,
                    progress: 1.0,
                    speed: 0.0,
                    chunks: handle.metadata.chunks.iter().map(|c| ChunkProgressSnapshot {
                        index: c.index,
                        downloaded: c.downloaded(),
                        total: c.total_size(),
                        speed: 0.0,
                        completed: true,
                    }).collect(),
                    eta_secs: 0.0,
                    filename: Some(handle.metadata.filename.clone()),
                    destination: Some(handle.metadata.destination.clone()),
                })
            } else {
                None
            }
        };
        let _ = storage::delete_part_json(&file_path).await;
        if let Some(pl) = completed_pl {
            let _ = app.emit("download_progress", &pl);
        }
        let all_tasks: Vec<_> = state.manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
        let _ = storage::save_tasks_db(&all_tasks).await;
        return Ok(());
    }

    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>(4096);
    // Pre-populate atomic limits for ALL chunks before spawning workers so fast work-stealing can never miss a donor
    let chunk_limits: downloader::ChunkLimitMap = {
        let mut map = std::collections::HashMap::with_capacity(resume_meta.chunks.len());
        for c in &resume_meta.chunks {
            map.insert(c.index, Arc::new(std::sync::atomic::AtomicU64::new(c.end_byte)));
        }
        Arc::new(parking_lot::RwLock::new(map))
    };

    let max_retries = state.manager.read().max_retries;
    let resume_headers = resume_meta.custom_headers.clone();
    for chunk in &resume_meta.chunks {
        if chunk.completed {
            continue;
        }
        let client_c = client.clone();
        let url_c = resume_meta.url.clone();
        let chunk_c = chunk.clone();
        let file_path_c = file_path.clone();
        let throttler_c = throttler.clone();
        let cancel_rx_c = cancel_rx.clone();
        let headers_c = resume_headers.clone();
        let tx = event_tx.clone();
        let limits_c = Some(chunk_limits.clone());

        tokio::spawn(async move {
            downloader::download_chunk_with_retry(
                client_c,
                url_c,
                chunk_c,
                file_path_c,
                throttler_c,
                tx,
                cancel_rx_c,
                headers_c,
                limits_c,
                max_retries,
            )
            .await;
        });
    }

    let coordinator_ctx = CoordinatorContext {
        client: client.clone(),
        throttler: throttler.clone(),
        event_tx: event_tx.downgrade(),
        cancel_rx: cancel_rx.clone(),
        custom_headers: resume_headers,
        chunk_limits: chunk_limits.clone(),
        max_retries,
    };
    drop(event_tx);

    let manager_arc = state.manager.clone();
    let app_handle = app.clone();
    let task_id_c = id.clone();
    let file_path_c = file_path.clone();

    tokio::spawn(async move {
        run_coordinator(
            manager_arc,
            app_handle,
            task_id_c,
            file_path_c,
            event_rx,
            Some(coordinator_ctx),
        )
        .await;
    });

    Ok(())
}

fn normalize_alnum_stem(stem: &str) -> String {
    stem.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Resolve all candidate file paths for a task (never returning a bare directory), including
/// normalized stem matching in case Windows / yt-dlp sanitized punctuation (`|` -> `｜`, `?` -> `？`).
pub fn resolve_candidate_file_paths(
    raw_dest: Option<&str>,
    raw_filename: Option<&str>,
    default_dir: &std::path::Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut dirs_to_search: Vec<PathBuf> = Vec::new();

    if let Some(d_str) = raw_dest.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let dp = PathBuf::from(d_str);
        if dp.is_dir() {
            dirs_to_search.push(dp.clone());
            if let Some(fname) = raw_filename.map(|s| s.trim()).filter(|s| !s.is_empty()) {
                candidates.push(dp.join(fname));
            }
        } else {
            candidates.push(dp.clone());
            if let Some(parent) = dp.parent() {
                if parent.is_dir() {
                    dirs_to_search.push(parent.to_path_buf());
                    if let Some(fname) = raw_filename.map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        let p_fname = parent.join(fname);
                        if !candidates.contains(&p_fname) {
                            candidates.push(p_fname);
                        }
                    }
                }
            }
        }
    }

    if let Some(fname) = raw_filename.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let in_default = default_dir.join(fname);
        if !candidates.contains(&in_default) {
            candidates.push(in_default);
        }
        if default_dir.is_dir() && !dirs_to_search.iter().any(|d| d == default_dir) {
            dirs_to_search.push(default_dir.to_path_buf());
        }
    }

    // If none of the exact candidates exist, check sanitized-punctuation equivalent in search dirs
    if !candidates.iter().any(|c| c.is_file()) {
        let reference_name = raw_filename
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                candidates
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
            });
        if let Some(ref_name) = reference_name {
            let ref_path = std::path::Path::new(&ref_name);
            let target_ext = ref_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase());
            let target_norm = ref_path
                .file_stem()
                .map(|s| normalize_alnum_stem(&s.to_string_lossy()))
                .unwrap_or_default();

            if target_norm.chars().count() >= 6 {
                for dir in dirs_to_search {
                    if let Ok(entries) = std::fs::read_dir(&dir) {
                        for entry in entries.flatten() {
                            let ep = entry.path();
                            if !ep.is_file() {
                                continue;
                            }
                            let ep_ext = ep.extension().and_then(|e| e.to_str()).map(|s| s.to_lowercase());
                            if target_ext.is_some() && ep_ext != target_ext {
                                continue;
                            }
                            if let Some(estem) = ep.file_stem() {
                                if normalize_alnum_stem(&estem.to_string_lossy()) == target_norm {
                                    if !candidates.contains(&ep) {
                                        candidates.push(ep);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    candidates
}

async fn remove_file_with_retry(path: &std::path::Path) -> bool {
    if !path.exists() || path.is_dir() {
        return false;
    }
    for attempt in 0..6u64 {
        match tokio::fs::remove_file(path).await {
            Ok(()) => return true,
            Err(_) if attempt < 5 => {
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            Err(_) => return false,
        }
    }
    false
}

/// Remove the target file and/or associated temp fragments (`.part`, `.ytdl`, `.fNNN.*`).
pub async fn cleanup_task_files(
    candidates: &[PathBuf],
    delete_completed_file: bool,
) -> Vec<String> {
    let mut deleted = Vec::new();

    for path in candidates {
        if path.is_dir() {
            continue;
        }
        let _ = storage::delete_part_json(path).await;

        let part_path = PathBuf::from(format!("{}.part", path.to_string_lossy()));
        if remove_file_with_retry(&part_path).await {
            deleted.push(part_path.to_string_lossy().to_string());
        }
        let ytdl_path = PathBuf::from(format!("{}.ytdl", path.to_string_lossy()));
        if remove_file_with_retry(&ytdl_path).await {
            deleted.push(ytdl_path.to_string_lossy().to_string());
        }

        if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) {
            if parent.is_dir() && !stem.is_empty() {
                if let Ok(mut entries) = tokio::fs::read_dir(parent).await {
                    let folded_prefix_dot = format!("{}.", fold_ytdlp_windows_punctuation(stem));
                    while let Ok(Some(entry)) = entries.next_entry().await {
                        let ep = entry.path();
                        if !ep.is_file() {
                            continue;
                        }
                        if let Some(name) = ep.file_name().and_then(|n| n.to_str()) {
                            let folded_name = fold_ytdlp_windows_punctuation(name);
                            let is_yt_temp = folded_name
                                .strip_prefix(&folded_prefix_dot)
                                .map(|rest| {
                                    let low_rest = rest.to_ascii_lowercase();
                                    low_rest.contains(".part")
                                        || low_rest.ends_with(".ytdl")
                                        || low_rest.contains(".temp.")
                                        || rest.strip_prefix('f')
                                            .and_then(|after_f| after_f.split('.').next())
                                            .map(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit() || c == '-'))
                                            .unwrap_or(false)
                                })
                                .unwrap_or(false);
                            if is_yt_temp && remove_file_with_retry(&ep).await {
                                deleted.push(ep.to_string_lossy().to_string());
                            }
                        }
                    }
                }
            }
        }

        if delete_completed_file && path.is_file() && remove_file_with_retry(path).await {
            deleted.push(path.to_string_lossy().to_string());
        }
    }

    deleted
}

/// Resolve a path to a canonical form (with matching Windows `\\?\` prefix) even when the
/// target leaf file does not exist yet (e.g. active/paused `.part` downloads).
/// Rejects UNC paths and any `..` traversal components.
fn canonicalize_for_containment(path: &std::path::Path) -> Option<PathBuf> {
    if crate::engine::is_unc_path(path) {
        return None;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return Some(canon);
        }
        cur = parent;
    }
    None
}

/// Verify that a local file path is non-UNC and belongs to either a tracked task or a download directory.
fn is_path_within_allowed_roots(path: &std::path::Path, allowed_roots: &[PathBuf]) -> bool {
    let Some(canon_target) = canonicalize_for_containment(path) else {
        return false;
    };
    allowed_roots.iter().any(|root| {
        let Some(canon_root) = canonicalize_for_containment(root) else {
            return false;
        };
        canon_target == canon_root || canon_target.starts_with(&canon_root)
    })
}

/// Collect safe roots: default download dir + directories of tracked tasks (supports both file and folder destinations).
fn collect_allowed_download_roots(mgr: &downloader::DownloadManager) -> Vec<PathBuf> {
    let mut roots = vec![mgr.default_download_dir.clone()];
    for h in mgr.tasks.values() {
        let dp = PathBuf::from(&h.metadata.destination);
        let dir_opt = if dp.is_dir() {
            Some(dp.as_path())
        } else {
            dp.parent()
        };
        if let Some(dir) = dir_opt {
            if dir.is_dir() && !crate::engine::is_unc_path(dir) && !roots.iter().any(|r| r == dir) {
                roots.push(dir.to_path_buf());
            }
        }
    }
    roots
}

/// Fold ONLY yt-dlp's exact 7 Windows fullwidth punctuation substitutions (`？｜：＊＂／＼`) to `_`.
/// Unlike fuzzy alphanumeric matching, `-`, spaces, digits, and all other characters remain exact,
/// so `Report-2026.zip` and `Report_2026.zip` NEVER collide while `Video？.mp4` matches `Video_.mp4`.
fn fold_ytdlp_windows_punctuation(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '？' | '｜' | '：' | '＊' | '＂' | '／' | '＼' => '_',
            other => other,
        })
        .collect()
}

/// Resolve exact candidate file paths (NO fuzzy deletion matching — prevents accidentally deleting
/// unrelated files with similar names like `Report-2026.zip` when cancelling `Report_2026.zip`,
/// while still locating exact yt-dlp Windows fullwidth-punctuation filenames like `Video？.mp4`).
fn resolve_exact_candidate_paths(
    raw_dest: Option<&str>,
    raw_filename: Option<&str>,
    default_dir: &std::path::Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    let safe_fname = raw_filename
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.contains("..") && !s.contains('/') && !s.contains('\\'));
    if let Some(d_str) = raw_dest.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let dp = PathBuf::from(d_str);
        if !crate::engine::is_unc_path(&dp) {
            if dp.is_dir() {
                search_dirs.push(dp.clone());
                if let Some(fname) = safe_fname {
                    candidates.push(dp.join(fname));
                }
            } else {
                candidates.push(dp.clone());
                if let Some(parent) = dp.parent().filter(|p| p.is_dir()) {
                    search_dirs.push(parent.to_path_buf());
                    if let Some(fname) = safe_fname {
                        let p_fname = parent.join(fname);
                        if !candidates.contains(&p_fname) {
                            candidates.push(p_fname);
                        }
                    }
                }
            }
        }
    }
    if let Some(fname) = safe_fname {
        let in_default = default_dir.join(fname);
        if !candidates.contains(&in_default) {
            candidates.push(in_default);
        }
        if default_dir.is_dir() && !search_dirs.iter().any(|d| d == default_dir) {
            search_dirs.push(default_dir.to_path_buf());
        }
    }

    // If no exact candidate exists on disk, check exact yt-dlp fullwidth-punctuation equivalent ONLY
    if !candidates.iter().any(|c| c.is_file()) {
        if let Some(ref_name) = safe_fname.map(|s| s.to_string()).or_else(|| {
            candidates
                .first()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
        }) {
            let folded_ref = fold_ytdlp_windows_punctuation(&ref_name);
            for dir in search_dirs {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let ep = entry.path();
                        if !ep.is_file() {
                            continue;
                        }
                        if let Some(ename) = ep.file_name().and_then(|n| n.to_str()) {
                            if ename != ref_name && fold_ytdlp_windows_punctuation(ename) == folded_ref {
                                if !candidates.contains(&ep) {
                                    candidates.push(ep);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    candidates
}

/// Cancel / delete a download task and optionally delete its associated file on disk.
#[tauri::command]
pub async fn cancel_download(
    state: State<'_, AppState>,
    task_id: Option<String>,
    #[allow(non_snake_case)]
    taskId: Option<String>,
    destination: Option<String>,
    filename: Option<String>,
    delete_file: Option<bool>,
    #[allow(non_snake_case)]
    deleteFile: Option<bool>,
) -> Result<serde_json::Value, String> {
    let id = task_id.or(taskId).ok_or_else(|| "Missing task_id".to_string())?;
    let should_delete_file = delete_file.or(deleteFile).unwrap_or(true);

    let (removed_meta, default_dir, allowed_roots) = {
        let mut mgr = state.manager.write();
        let def = mgr.default_download_dir.clone();
        let roots = collect_allowed_download_roots(&mgr);
        if let Some(handle) = mgr.tasks.remove(&id) {
            let _ = handle.cancel_token.send(true);
            (Some(handle.metadata), def, roots)
        } else {
            (None, def, roots)
        }
    };

    let was_active = removed_meta
        .as_ref()
        .map(|m| m.status == TaskStatus::Downloading)
        .unwrap_or(false);
    if was_active {
        // Give child processes (`taskkill /T`) a moment to terminate and close handles
        tokio::time::sleep(Duration::from_millis(180)).await;
    }

    // Use exact paths only (never fuzzy-stem matching for physical deletion!) and scope to allowed download dirs
    let candidates: Vec<PathBuf> = if let Some(ref meta) = removed_meta {
        resolve_exact_candidate_paths(Some(meta.destination.as_str()), Some(meta.filename.as_str()), &default_dir)
    } else {
        resolve_exact_candidate_paths(destination.as_deref(), filename.as_deref(), &default_dir)
    }
    .into_iter()
    .filter(|p| is_path_within_allowed_roots(p, &allowed_roots))
    .collect();

    let deleted_paths = cleanup_task_files(&candidates, should_delete_file).await;

    let all_tasks: Vec<_> = state.manager.read().tasks.values().map(|h| h.metadata.clone()).collect();
    let _ = storage::save_tasks_db(&all_tasks).await;

    Ok(serde_json::json!({
        "removed": true,
        "deleted_file": !deleted_paths.is_empty(),
        "deleted_paths": deleted_paths,
    }))
}

/// Get all tasks as summaries for the frontend dashboard.
#[tauri::command]
pub fn get_all_tasks(state: State<'_, AppState>) -> Vec<TaskSummary> {
    let mgr = state.manager.read();
    mgr.tasks
        .values()
        .map(|h| {
            let meta = &h.metadata;
            let spd = h.speed_meter.speed_bps();
            let dld = meta.downloaded_bytes();
            let tot = meta.total_bytes;
            TaskSummary {
                id: meta.id.clone(),
                filename: meta.filename.clone(),
                url: meta.url.clone(),
                destination: meta.destination.clone(),
                total_bytes: tot,
                downloaded_bytes: dld,
                progress: if meta.status == TaskStatus::Completed {
                    1.0
                } else if meta.chunks.len() == 1 && meta.chunks[0].retry_count > 10 {
                    ((meta.chunks[0].retry_count as f64) / 10000.0).min(0.99)
                } else if tot > 0 {
                    meta.progress().min(0.99)
                } else {
                    0.0
                },
                speed: spd,
                status: meta.status.clone(),
                category: meta.category.clone(),
                priority: meta.priority,
                num_connections: meta.num_connections,
                supports_range: meta.supports_range,
                created_at: meta.created_at,
                eta_secs: if spd > 0.0 && tot > dld {
                    (tot - dld) as f64 / spd
                } else {
                    0.0
                },
            }
        })
        .collect()
}

/// Set global bandwidth throttle limit.
#[tauri::command]
pub async fn set_global_throttle(
    state: State<'_, AppState>,
    limit_bytes_per_sec: Option<u64>,
    #[allow(non_snake_case)]
    limitBytesPerSec: Option<u64>,
) -> Result<(), String> {
    let limit = limit_bytes_per_sec.or(limitBytesPerSec).unwrap_or(0);
    let throttler = state.manager.read().throttler.clone();
    throttler.set_limit(limit).await;
    Ok(())
}

/// Open a folder in Windows Explorer (highlighting the target file when present).
#[tauri::command]
pub async fn open_download_folder(
    state: State<'_, AppState>,
    path: Option<String>,
    #[allow(non_snake_case)]
    folderPath: Option<String>,
    filename: Option<String>,
) -> Result<(), String> {
    let (default_downloads, allowed_roots) = {
        let mgr = state.manager.read();
        (mgr.default_download_dir.clone(), collect_allowed_download_roots(&mgr))
    };
    let raw_target = path.or(folderPath).unwrap_or_default().trim().to_string();
    if !raw_target.is_empty() && crate::engine::is_unc_path(std::path::Path::new(&raw_target)) {
        return Err("Network UNC paths are not permitted".to_string());
    }

    let candidates = resolve_candidate_file_paths(
        if raw_target.is_empty() { None } else { Some(raw_target.as_str()) },
        filename.as_deref(),
        &default_downloads,
    );
    let existing_file = candidates
        .into_iter()
        .find(|c| c.is_file() && is_path_within_allowed_roots(c, &allowed_roots));

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let explorer_bin = crate::engine::system_binary_path("explorer.exe");
        if let Some(file_pb) = existing_file {
            let arg = format!("/select,\"{}\"", file_pb.to_string_lossy());
            let mut cmd = std::process::Command::new(&explorer_bin);
            cmd.raw_arg(arg);
            let _ = cmd.spawn();
        } else {
            let raw_pb = PathBuf::from(&raw_target);
            let dir_to_open = if raw_pb.is_dir() && is_path_within_allowed_roots(&raw_pb, &allowed_roots) {
                raw_pb
            } else if let Some(parent) = raw_pb
                .parent()
                .filter(|p| p.is_dir() && raw_pb.is_absolute() && is_path_within_allowed_roots(p, &allowed_roots))
            {
                parent.to_path_buf()
            } else {
                default_downloads
            };
            let _ = std::process::Command::new(&explorer_bin)
                .arg(&dir_to_open)
                .spawn();
        }
    }

    Ok(())
}

/// Open a downloaded file with its default associated Windows application (videos, programs, images, documents).
/// Scoped to tracked tasks and configured download directories (blocks UNC/SMB paths and arbitrary OS paths).
#[tauri::command]
pub async fn open_file(
    state: State<'_, AppState>,
    path: Option<String>,
    #[allow(non_snake_case)]
    filePath: Option<String>,
    filename: Option<String>,
) -> Result<(), String> {
    let (default_downloads, allowed_roots) = {
        let mgr = state.manager.read();
        (mgr.default_download_dir.clone(), collect_allowed_download_roots(&mgr))
    };
    let raw_target = path.or(filePath).unwrap_or_default().trim().to_string();
    if !raw_target.is_empty() && crate::engine::is_unc_path(std::path::Path::new(&raw_target)) {
        return Err("Refused to open remote network UNC path".to_string());
    }

    let candidates = resolve_candidate_file_paths(
        if raw_target.is_empty() { None } else { Some(raw_target.as_str()) },
        filename.as_deref(),
        &default_downloads,
    );
    let target_file = candidates
        .into_iter()
        .find(|c| c.is_file() && is_path_within_allowed_roots(c, &allowed_roots))
        .ok_or_else(|| {
            let display = filename.unwrap_or(raw_target);
            format!("File not found in download directory: {}", display)
        })?;

    #[cfg(target_os = "windows")]
    {
        // SystemRoot explorer.exe delegates safely via ShellExecute without cmd.exe parsing or CWD binary planting
        std::process::Command::new(crate::engine::system_binary_path("explorer.exe"))
            .arg(&target_file)
            .spawn()
            .map_err(|e| format!("Failed to open file: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(&target_file)
            .spawn()
            .map_err(|e| format!("Failed to open file: {}", e))?;
    }

    Ok(())
}

/// Extract media metadata, format options, and direct streams from any URL.
#[tauri::command]
pub async fn extract_media_info(
    state: State<'_, AppState>,
    url: String,
) -> Result<MediaExtractionInfo, String> {
    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };

    crate::engine::extractor::MediaExtractor::extract_info(&client, &url).await
}

/// Extract all items and metadata from a video/media playlist (YouTube playlist, channel, etc.).
#[tauri::command]
pub async fn extract_playlist(
    state: State<'_, AppState>,
    url: String,
) -> Result<PlaylistExtractionInfo, String> {
    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };

    crate::engine::extractor::MediaExtractor::extract_playlist_info(&client, &url).await
}

/// Refresh an expired temporary signed URL using the original source link or a new direct URL.
#[tauri::command]
pub async fn refresh_task_link(
    state: State<'_, AppState>,
    task_id: Option<String>,
    #[allow(non_snake_case)]
    taskId: Option<String>,
    new_url: Option<String>,
    #[allow(non_snake_case)]
    newUrl: Option<String>,
    original_url: Option<String>,
    #[allow(non_snake_case)]
    originalUrl: Option<String>,
) -> Result<String, String> {
    let id = task_id.or(taskId).ok_or_else(|| "Missing task_id".to_string())?;
    let provided_new = new_url.or(newUrl);
    let provided_orig = original_url.or(originalUrl);

    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };

    let fresh_url = if let Some(trimmed) = provided_new.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        crate::engine::extractor::MediaExtractor::validate_http_url(trimmed)?
    } else {
        let (source_url, mut placeholder) = {
            let mgr = state.manager.read();
            if let Some(h) = mgr.tasks.get(&id) {
                let s_url = provided_orig.unwrap_or_else(|| h.metadata.url.clone());
                (s_url, h.metadata.clone())
            } else {
                let s_url = provided_orig.ok_or_else(|| "Task not found".to_string())?;
                let now = chrono::Utc::now().timestamp_millis();
                let placeholder = DownloadMetadata {
                    id: id.clone(),
                    url: s_url.clone(),
                    destination: String::new(),
                    filename: String::new(),
                    total_bytes: 0,
                    status: TaskStatus::Paused,
                    etag: None,
                    last_modified: None,
                    supports_range: true,
                    num_connections: 1,
                    priority: 0,
                    category: "Videos".to_string(),
                    format_id: None,
                    custom_headers: None,
                    chunks: vec![],
                    created_at: now,
                    updated_at: now,
                };
                (s_url, placeholder)
            }
        };
        crate::engine::recovery::RecoveryEngine::refresh_expired_link(
            &client,
            &source_url,
            &mut placeholder,
        ).await?
    };

    let updated_in_mgr = {
        let mut mgr = state.manager.write();
        if let Some(h) = mgr.tasks.get_mut(&id) {
            h.metadata.url = fresh_url.clone();
            h.metadata.updated_at = chrono::Utc::now().timestamp_millis();
            if h.metadata.status == TaskStatus::Failed {
                h.metadata.status = TaskStatus::Paused;
            }
            let dest = PathBuf::from(&h.metadata.destination);
            let meta = h.metadata.clone();
            let all = mgr.tasks.values().map(|t| t.metadata.clone()).collect::<Vec<_>>();
            Some((dest, meta, all))
        } else {
            None
        }
    };

    if let Some((dest_path, meta_clone, all_tasks)) = updated_in_mgr {
        if !meta_clone.chunks.is_empty() && !should_use_media_engine(&meta_clone.url, Some(&meta_clone.filename), meta_clone.format_id.as_deref()) {
            let _ = storage::save_part_json_atomic(&dest_path, &meta_clone).await;
        }
        let _ = storage::save_tasks_db(&all_tasks).await;
    }

    Ok(fresh_url)
}

/// Send a native Windows Toast notification on download complete (when enabled).
#[tauri::command]
pub async fn notify_download_complete(
    state: State<'_, AppState>,
    app: AppHandle,
    title: String,
    body: String,
) -> Result<(), String> {
    if !state.manager.read().show_notifications {
        return Ok(());
    }
    use tauri_plugin_notification::NotificationExt;
    app.notification()
        .builder()
        .title(title)
        .body(body)
        .show()
        .map_err(|e| e.to_string())
}

/// Open the extension folder in Windows Explorer so the user can load it manually.
#[tauri::command]
pub async fn open_extension_folder() -> Result<(), String> {
    let target_dir = crate::engine::browser_integration::get_embedded_extension_dir();

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new(crate::engine::system_binary_path("explorer.exe"))
            .arg(&target_dir)
            .spawn()
            .map_err(|e| format!("Failed to open extension folder: {}", e))?;
    }

    Ok(())
}

/// Poll for pending RPC download requests from the browser extension.
/// Automatically unminimizes and brings the window to the front when a new request arrives!
#[tauri::command]
pub fn poll_rpc_downloads(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Vec<serde_json::Value> {
    let mut mgr = state.manager.write();
    let pending: Vec<_> = mgr.pending_rpc_downloads.drain(..).collect();
    if !pending.is_empty() {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_always_on_top(true);
            let _ = window.set_focus();
            let _ = window.set_always_on_top(false);
        }
    }
    pending
        .into_iter()
        .map(|req| {
            serde_json::json!({
                "task_id": req.task_id,
                "url": req.url,
                "filename": req.filename,
                "format": req.format,
                "headers": req.headers,
            })
        })
        .collect()
}

/// Explicitly bring the main window to the front and focus it.
#[tauri::command]
pub fn focus_window(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_always_on_top(true);
        let _ = window.set_focus();
        let _ = window.set_always_on_top(false);
    }
    Ok(())
}

/// Automatically install and register the SuperIDM extension into Chrome/Edge/Brave.
#[tauri::command]
pub fn install_browser_integration(browser: Option<String>) -> Result<String, String> {
    let token = crate::engine::rpc::get_or_create_rpc_token();
    let ext_dir = crate::engine::browser_integration::extract_and_sync_extension(&token)?;
    let target_browser = browser.unwrap_or_else(|| "all".to_string());
    crate::engine::browser_integration::register_browser_registry(&target_browser)?;
    Ok(format!("Extension ready at: {}", ext_dir.display()))
}

/// Get the path to the extracted extension directory.
#[tauri::command]
pub fn get_extension_path() -> Result<String, String> {
    let ext_dir = crate::engine::browser_integration::get_embedded_extension_dir();
    Ok(ext_dir.to_string_lossy().to_string())
}

/// Open the browser extensions page (e.g. chrome://extensions).
#[tauri::command]
pub fn launch_browser_extensions(browser: String) -> Result<(), String> {
    crate::engine::browser_integration::launch_browser_extension_page(&browser)
}

/// Check if the target partition has enough free space for the requested download.
#[tauri::command]
pub async fn check_disk_space(
    state: State<'_, AppState>,
    destination: Option<String>,
    required_bytes: u64,
) -> Result<serde_json::Value, String> {
    let dest_dir = if let Some(d) = destination {
        if !d.is_empty() {
            PathBuf::from(d)
        } else {
            state.manager.read().default_download_dir.clone()
        }
    } else {
        state.manager.read().default_download_dir.clone()
    };

    if crate::engine::is_unc_path(&dest_dir) {
        return Err("Network UNC paths are not permitted".to_string());
    }

    let available = storage::get_available_disk_space(&dest_dir)
        .map_err(|e| format!("Could not inspect disk space: {}", e))?;

    let is_sufficient = available >= required_bytes;
    Ok(serde_json::json!({
        "available_bytes": available,
        "required_bytes": required_bytes,
        "is_sufficient": is_sufficient
    }))
}

/// Force-update the decoupled video extractor core (yt-dlp) to the latest version,
/// make sure the FFmpeg merger is installed, and repair any leftover unmerged
/// `.fNNN.mp4` + `.fNNN.m4a` pairs in the default download folder.
#[tauri::command]
pub async fn update_extractor_core(state: State<'_, AppState>) -> Result<String, String> {
    let (client, download_dir) = {
        let mgr = state.manager.read();
        (mgr.http_client.clone(), mgr.default_download_dir.clone())
    };

    use crate::engine::extractor::MediaExtractor;

    let ytdlp_msg = MediaExtractor::update_ytdlp_core(&client).await?;

    let ffmpeg_msg = match MediaExtractor::ensure_ffmpeg_binary(&client).await {
        Ok(_) => "FFmpeg ready".to_string(),
        Err(e) => return Err(format!("{} | FFmpeg install failed: {}", ytdlp_msg, e)),
    };

    let deno_msg = match MediaExtractor::ensure_deno_binary(&client).await {
        Ok(_) => "YouTube JS runtime ready".to_string(),
        Err(e) => format!("JS runtime skipped ({})", e),
    };

    // Repair leftovers (loop: one pair merged per call)
    let mut repaired = 0;
    while repaired < 50 {
        match MediaExtractor::auto_merge_unmerged_parts(&client, &download_dir, None).await {
            Some(_) => repaired += 1,
            None => break,
        }
    }

    if repaired > 0 {
        Ok(format!("{} | {} | {} | Merged {} leftover file(s)", ytdlp_msg, ffmpeg_msg, deno_msg, repaired))
    } else {
        Ok(format!("{} | {} | {}", ytdlp_msg, ffmpeg_msg, deno_msg))
    }
}

/// On-demand auto-bootstrap of FFmpeg from yt-dlp/FFmpeg-Builds for high-res stream merging.
#[tauri::command]
pub async fn ensure_ffmpeg_core(state: State<'_, AppState>) -> Result<String, String> {
    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };

    let path = crate::engine::extractor::MediaExtractor::ensure_ffmpeg_binary(&client).await?;
    Ok(format!("FFmpeg core active at: {:?}", path))
}

/// Check if FFmpeg is installed and accessible.
#[tauri::command]
pub fn check_ffmpeg_status() -> Result<bool, String> {
    Ok(crate::engine::extractor::MediaExtractor::find_ffmpeg_binary().is_some())
}

/// Update the main window title for real-time taskbar speed display.
#[tauri::command]
pub async fn set_window_title(window: tauri::Window, title: String) -> Result<(), String> {
    window.set_title(&title).map_err(|e| e.to_string())
}

/// Open an external HTTP/HTTPS or Microsoft Store URL safely without shell command parsing.
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    let allowed = trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("ms-windows-store://");
    if !allowed {
        return Err("Only http://, https://, and ms-windows-store:// URLs can be opened externally".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        // SystemRoot explorer.exe opens URLs via ShellExecute safely (handles `&` query params without cmd.exe injection!)
        std::process::Command::new(crate::engine::system_binary_path("explorer.exe"))
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("Failed to open URL: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .map_err(|e| format!("Failed to open URL: {}", e))?;
    }
    Ok(())
}

/// Probe and return real measured versions and status of yt-dlp, FFmpeg, and JS runtime.
#[tauri::command]
pub async fn get_engine_status() -> Result<crate::engine::extractor::EngineStatus, String> {
    tokio::task::spawn_blocking(crate::engine::extractor::MediaExtractor::engine_status)
        .await
        .map_err(|e| format!("Engine status probe failed: {}", e))
}

/// Detect whether the currently running SuperIDM executable is packaged as MSIX (Microsoft Store),
/// NSIS (installed in Program Files / AppData), or Portable.
fn detect_install_channel_from_path(exe_path: &std::path::Path) -> &'static str {
    let lower = exe_path.to_string_lossy().to_lowercase();
    if lower.contains("\\windowsapps\\") || lower.contains("/windowsapps/") {
        "msix"
    } else if lower.contains("\\program files") || lower.contains("\\appdata\\local\\programs\\") {
        "nsis"
    } else {
        "portable"
    }
}

/// Verify that an update download URL strictly points to the official SuperIDM GitHub Releases path.
/// Never accepts arbitrary `objects.githubusercontent.com` / `release-assets.githubusercontent.com` URLs
/// as caller input because those CDN hosts serve assets for ALL public GitHub repositories.
fn is_trusted_update_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.contains("..") || trimmed.contains('\\') || trimmed.to_ascii_lowercase().contains("%2e") {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(trimmed) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().map(|h| h.eq_ignore_ascii_case("github.com")).unwrap_or(false)
        && parsed.path().starts_with("/pengener-crypto/SuperIDM/releases/download/")
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

/// Redirect host allowlist used ONLY after starting from a verified `is_trusted_update_url`.
fn is_trusted_update_redirect_host(url: &reqwest::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    match url.host_str().map(|h| h.to_ascii_lowercase()).as_deref() {
        Some("github.com")
        | Some("objects.githubusercontent.com")
        | Some("release-assets.githubusercontent.com") => true,
        _ => false,
    }
}

/// Check GitHub Releases for a newer version of SuperIDM desktop app.
/// Uses GitHub Releases API first and falls back to the rate-limit-free `/releases/latest` HTML redirect
/// if the IP hits GitHub's 60 req/hr unauthenticated API limit.
#[tauri::command]
pub async fn check_app_update(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let client = {
        let mgr = state.manager.read();
        mgr.http_client.clone()
    };
    let current = env!("CARGO_PKG_VERSION").trim_start_matches('v').to_string();
    let install_channel = std::env::current_exe()
        .map(|p| detect_install_channel_from_path(&p))
        .unwrap_or("portable");

    let api_req = client
        .get("https://api.github.com/repos/pengener-crypto/SuperIDM/releases/latest")
        .header("User-Agent", format!("SuperIDM-Core/{}", current))
        .header("Accept", "application/vnd.github+json")
        .send();

    let mut latest = current.clone();
    let mut setup_url = String::new();
    let mut portable_url = String::new();
    let mut asset_size: u64 = 0;
    let mut release_notes = String::new();
    let mut release_url = "https://github.com/pengener-crypto/SuperIDM/releases/latest".to_string();
    let mut resolved_via_api = false;

    match tokio::time::timeout(std::time::Duration::from_secs(8), api_req).await {
        Ok(Ok(resp)) if resp.status().is_success() => {
            let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
            if let Some(tag) = json.get("tag_name").and_then(|v| v.as_str()) {
                latest = tag.trim().trim_start_matches(['v', 'V']).to_string();
            }
            if let Some(body) = json.get("body").and_then(|v| v.as_str()) {
                release_notes = body.chars().take(1200).collect();
            }
            if let Some(html) = json.get("html_url").and_then(|v| v.as_str()) {
                if html.starts_with("https://github.com/pengener-crypto/SuperIDM/") {
                    release_url = html.to_string();
                }
            }
            if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
                for a in assets {
                    let name = a.get("name").and_then(|n| n.as_str()).unwrap_or("");
                    let dl = a.get("browser_download_url").and_then(|u| u.as_str());
                    if name == "SuperIDM_Setup.exe" {
                        if let Some(u) = dl {
                            setup_url = u.to_string();
                        }
                        if let Some(sz) = a.get("size").and_then(|s| s.as_u64()) {
                            asset_size = sz;
                        }
                    } else if name == "SuperIDM.exe" {
                        if let Some(u) = dl {
                            portable_url = u.to_string();
                        }
                    }
                }
            }
            resolved_via_api = true;
        }
        Ok(Ok(resp)) if resp.status().as_u16() == 403 || resp.status().as_u16() == 429 => {
            // Rate-limited on GitHub API — fall through to zero-quota HTML redirect probe below
            crate::engine::extractor::record_engine_log(format!(
                "[app-update] GitHub API returned HTTP {}, using redirect fallback",
                resp.status()
            ));
        }
        Ok(Ok(resp)) => {
            return Err(format!("GitHub API returned HTTP {}", resp.status()));
        }
        Ok(Err(e)) => {
            return Err(format!("Update check failed: {}", e));
        }
        Err(_) => {
            return Err("Update server timed out".to_string());
        }
    }

    // Zero-rate-limit fallback: follow redirect from github.com/.../releases/latest -> .../releases/tag/vX.Y.Z
    if !resolved_via_api {
        let fb_req = client
            .head("https://github.com/pengener-crypto/SuperIDM/releases/latest")
            .header("User-Agent", format!("SuperIDM-Core/{}", current))
            .send();
        let fb_resp = tokio::time::timeout(std::time::Duration::from_secs(8), fb_req)
            .await
            .map_err(|_| "Update server timed out".to_string())?
            .map_err(|e| format!("Update check failed: {}", e))?;
        let final_url = fb_resp.url().as_str().to_string();
        if let Some((_, tag_part)) = final_url.rsplit_once("/tag/") {
            let clean_tag = tag_part
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches(['v', 'V']);
            if !clean_tag.is_empty() {
                latest = clean_tag.to_string();
                release_url = final_url;
            }
        } else {
            return Err("Could not resolve latest release tag from GitHub".to_string());
        }
    }

    if setup_url.is_empty() {
        setup_url = format!(
            "https://github.com/pengener-crypto/SuperIDM/releases/download/v{}/SuperIDM_Setup.exe",
            latest
        );
    }
    if portable_url.is_empty() {
        portable_url = format!(
            "https://github.com/pengener-crypto/SuperIDM/releases/download/v{}/SuperIDM.exe",
            latest
        );
    }

    let update_available = crate::engine::extractor::compare_dot_versions(&latest, &current)
        == std::cmp::Ordering::Greater;

    Ok(serde_json::json!({
        "current_version": current,
        "latest_version": latest,
        "update_available": update_available,
        "install_channel": install_channel,
        "download_url": setup_url,
        "portable_url": portable_url,
        "store_url": "ms-windows-store://pdp/?ProductId=XP8M52XFHFS9Z2",
        "asset_size": asset_size,
        "release_notes": release_notes,
        "release_url": release_url,
    }))
}

/// Download the official SuperIDM installer directly from GitHub Releases with real-time progress events,
/// HTTPS-only redirect validation, private user-ACL staging directory, PE header (`MZ`) & size verification.
#[tauri::command]
pub async fn download_and_launch_update(
    app: AppHandle,
    _state: State<'_, AppState>,
    url: String,
    version: Option<String>,
) -> Result<String, String> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let install_channel = std::env::current_exe()
        .map(|p| detect_install_channel_from_path(&p))
        .unwrap_or("portable");
    if install_channel == "msix" {
        return Err("Microsoft Store (MSIX) installations update through Microsoft Store".to_string());
    }

    let clean_url = url.trim().to_string();
    if !is_trusted_update_url(&clean_url) {
        return Err("Refused untrusted update download URL".to_string());
    }

    // Dedicated HTTPS-only client that validates every redirect hop against official GitHub hosts
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 8 {
                attempt.error("Too many redirects during update download")
            } else if !is_trusted_update_redirect_host(attempt.url()) {
                attempt.error("Refused untrusted redirect host during update download")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|e| format!("Failed initializing secure update client: {}", e))?;

    let safe_ver: String = version
        .unwrap_or_else(|| "latest".to_string())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .take(24)
        .collect();
    let is_portable_exe = clean_url.ends_with("/SuperIDM.exe");
    let filename = if is_portable_exe {
        format!(
            "SuperIDM_v{}.exe",
            if safe_ver.is_empty() { "latest" } else { &safe_ver }
        )
    } else {
        format!(
            "SuperIDM_Setup_v{}.exe",
            if safe_ver.is_empty() { "latest" } else { &safe_ver }
        )
    };
    // Stage inside user-private %LOCALAPPDATA%\SuperIDM\updates instead of shared %TEMP% (TOCTOU defense)
    let update_dir = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SuperIDM")
        .join("updates");
    let _ = tokio::fs::create_dir_all(&update_dir).await;
    let dest_path = update_dir.join(&filename);
    let tmp_path = update_dir.join(format!("{}.{}.tmp", filename, &uuid::Uuid::new_v4().to_string()[..8]));

    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        client
            .get(&clean_url)
            .header("User-Agent", format!("SuperIDM-Core/{}", env!("CARGO_PKG_VERSION")))
            .send(),
    )
    .await
    .map_err(|_| "Update download connection timed out".to_string())?
    .map_err(|e| format!("Failed connecting to update server: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Update server returned HTTP {}", resp.status()));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&tmp_path)
        .await
        .map_err(|e| format!("Could not create temp installer file: {}", e))?;

    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut first_two = [0u8; 2];
    let mut header_captured: usize = 0;
    let mut last_emit = std::time::Instant::now();

    let _ = app.emit(
        "app_update_progress",
        serde_json::json!({ "downloaded": 0u64, "total": total_bytes, "pct": 0u32, "stage": "downloading" }),
    );

    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(45), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                if header_captured < 2 {
                    for &b in chunk.iter() {
                        if header_captured < 2 {
                            first_two[header_captured] = b;
                            header_captured += 1;
                        } else {
                            break;
                        }
                    }
                }
                if let Err(e) = file.write_all(&chunk).await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return Err(format!("Disk write error during update download: {}", e));
                }
                downloaded += chunk.len() as u64;
                if last_emit.elapsed().as_millis() >= 150 {
                    last_emit = std::time::Instant::now();
                    let pct = if total_bytes > 0 {
                        ((downloaded * 100) / total_bytes).min(99) as u32
                    } else {
                        0
                    };
                    let _ = app.emit(
                        "app_update_progress",
                        serde_json::json!({ "downloaded": downloaded, "total": total_bytes, "pct": pct, "stage": "downloading" }),
                    );
                }
            }
            Ok(Some(Err(e))) => {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(format!("Update download interrupted: {}", e));
            }
            Ok(None) => break,
            Err(_) => {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err("Update download stalled (no data for 45s)".to_string());
            }
        }
    }

    let _ = file.flush().await;
    drop(file);

    // Sanity & integrity checks: must be a real Windows PE executable ("MZ") and >= 5 MB
    if downloaded < 5_000_000 || header_captured < 2 || &first_two != b"MZ" {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err("Downloaded update installer failed integrity check (invalid executable)".to_string());
    }

    let _ = tokio::fs::remove_file(&dest_path).await;
    tokio::fs::rename(&tmp_path, &dest_path)
        .await
        .map_err(|e| format!("Could not finalize downloaded installer: {}", e))?;

    let _ = app.emit(
        "app_update_progress",
        serde_json::json!({ "downloaded": downloaded, "total": downloaded, "pct": 100u32, "stage": "launching" }),
    );

    // Launch installer cleanly via SystemRoot explorer.exe (handles UAC elevation safely on Windows)
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new(crate::engine::system_binary_path("explorer.exe"))
            .arg(&dest_path)
            .spawn()
            .map_err(|e| format!("Failed launching installer: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("xdg-open")
            .arg(&dest_path)
            .spawn()
            .map_err(|e| format!("Failed launching installer: {}", e))?;
    }

    Ok(dest_path.to_string_lossy().to_string())
}

/// Generate a complete diagnostic report (engine binaries, versions, tasks, backend & UI logs)
/// and save it to Desktop\SuperIDM_Diagnostic_Report.txt.
#[tauri::command]
pub async fn export_diagnostic_report(
    state: State<'_, AppState>,
    ui_logs: Option<Vec<String>>,
    #[allow(non_snake_case)] uiLogs: Option<Vec<String>>,
) -> Result<serde_json::Value, String> {
    let status = tokio::task::spawn_blocking(crate::engine::extractor::MediaExtractor::engine_status)
        .await
        .map_err(|e| format!("Engine probe failed: {}", e))?;

    let (tasks_snapshot, download_dir, active_tasks, max_concurrent, max_retries_cfg, auto_extract_cfg, throttler) = {
        let mgr = state.manager.read();
        let list: Vec<String> = mgr
            .tasks
            .values()
            .map(|h| {
                let m = &h.metadata;
                let short_id: String = m.id.chars().take(8).collect();
                format!(
                    "  - [{}] {:?} | {} | {} / {} ({}) | conns={} | url={}",
                    short_id,
                    m.status,
                    m.filename,
                    crate::engine::speed::format_bytes(m.downloaded_bytes()),
                    crate::engine::speed::format_bytes(m.total_bytes),
                    h.speed_meter.speed_formatted(),
                    m.num_connections,
                    crate::engine::redact_sensitive_url(&m.url)
                )
            })
            .collect();
        (
            list,
            mgr.default_download_dir.clone(),
            mgr.active_count(),
            mgr.max_concurrent,
            mgr.max_retries,
            mgr.auto_extract,
            mgr.throttler.clone(),
        )
    };

    let limit_bps = throttler.get_limit().await;
    let limit_str = if limit_bps == 0 {
        "Unlimited".to_string()
    } else {
        crate::engine::speed::format_bytes_per_sec(limit_bps as f64)
    };

    let backend_logs = crate::engine::extractor::recent_engine_log();
    let frontend_logs = ui_logs.or(uiLogs).unwrap_or_default();

    let mut report = String::new();
    report.push_str("============================================================\n");
    report.push_str(&format!(
        "SuperIDM Diagnostic Report — v{}\n",
        env!("CARGO_PKG_VERSION")
    ));
    report.push_str(&format!(
        "Generated At: {}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S %z")
    ));
    report.push_str(&format!(
        "OS / Arch:    {} / {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    report.push_str(&format!(
        "Download Dir: {}\n",
        download_dir.to_string_lossy()
    ));
    report.push_str(&format!(
        "Concurrency:  {} active / {} max | Throttle: {} | Retries: {} | Auto-Extract: {} | Min-to-Tray: {}\n",
        active_tasks,
        max_concurrent,
        limit_str,
        max_retries_cfg,
        auto_extract_cfg,
        crate::get_minimize_to_tray_flag()
    ));
    report.push_str("============================================================\n\n");

    report.push_str("[MEDIA ENGINE COMPONENTS]\n");
    report.push_str(&format!("  Overall Ready : {}\n", status.ready));
    report.push_str(&format!(
        "  yt-dlp Path   : {}\n",
        status.ytdlp_path.as_deref().unwrap_or("NOT FOUND")
    ));
    report.push_str(&format!(
        "  yt-dlp Ver    : {}\n",
        status.ytdlp_version.as_deref().unwrap_or("INVALID / MISSING")
    ));
    report.push_str(&format!(
        "  FFmpeg Path   : {}\n",
        status.ffmpeg_path.as_deref().unwrap_or("NOT FOUND")
    ));
    report.push_str(&format!("  FFmpeg OK     : {}\n", status.ffmpeg_ok));
    report.push_str(&format!(
        "  JS Runtime    : {}\n",
        status.js_runtime.as_deref().unwrap_or("NOT FOUND")
    ));
    report.push_str(&format!("  JS Runtime OK : {}\n\n", status.js_ok));

    report.push_str(&format!("[TASKS ({})]\n", tasks_snapshot.len()));
    if tasks_snapshot.is_empty() {
        report.push_str("  (no tasks)\n\n");
    } else {
        for t in &tasks_snapshot {
            report.push_str(t);
            report.push('\n');
        }
        report.push('\n');
    }

    report.push_str(&format!("[BACKEND ENGINE LOGS ({})]\n", backend_logs.len()));
    if backend_logs.is_empty() {
        report.push_str("  (no backend errors recorded)\n\n");
    } else {
        for l in &backend_logs {
            report.push_str("  ");
            report.push_str(l);
            report.push('\n');
        }
        report.push('\n');
    }

    report.push_str(&format!("[UI ACTIVITY LOGS ({})]\n", frontend_logs.len()));
    for l in frontend_logs.iter().take(60) {
        report.push_str("  ");
        report.push_str(l);
        report.push('\n');
    }

    let out_dir = dirs::desktop_dir().unwrap_or(download_dir);
    let out_path = out_dir.join("SuperIDM_Diagnostic_Report.txt");
    tokio::fs::write(&out_path, report.as_bytes())
        .await
        .map_err(|e| format!("Failed to save diagnostic report to {}: {}", out_path.display(), e))?;

    Ok(serde_json::json!({
        "path": out_path.to_string_lossy().to_string(),
        "report": report,
        "status": status,
    }))
}

/// Return the authoritative compiled application version from Cargo.toml.
#[tauri::command]
pub fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Update maximum simultaneous downloads tracked by the backend manager.
#[tauri::command]
pub fn set_max_concurrent(
    state: State<'_, AppState>,
    max_concurrent: Option<usize>,
    #[allow(non_snake_case)] maxConcurrent: Option<usize>,
) -> usize {
    let clamped = max_concurrent.or(maxConcurrent).unwrap_or(MAX_CONCURRENT_DOWNLOADS).clamp(1, 16);
    let mut mgr = state.manager.write();
    mgr.max_concurrent = clamped;
    clamped
}

/// Update auto-retry attempt limit for direct chunks and yt-dlp streams (0..=10).
#[tauri::command]
pub fn set_max_retries(
    state: State<'_, AppState>,
    max_retries: Option<usize>,
    #[allow(non_snake_case)] maxRetries: Option<usize>,
) -> usize {
    let clamped = max_retries.or(maxRetries).unwrap_or(3).min(10);
    let mut mgr = state.manager.write();
    mgr.max_retries = clamped;
    clamped
}

/// Control whether closing the window minimizes SuperIDM to the system tray or exits cleanly.
#[tauri::command]
pub fn set_minimize_to_tray(enabled: bool) -> bool {
    crate::set_minimize_to_tray_flag(enabled);
    enabled
}

/// Control whether supported downloaded archives (.zip, .tar, .tar.gz, .tgz, .gz) auto-extract.
#[tauri::command]
pub fn set_auto_extract(state: State<'_, AppState>, enabled: bool) -> bool {
    let mut mgr = state.manager.write();
    mgr.auto_extract = enabled;
    enabled
}

/// Control whether native completion notifications are shown.
#[tauri::command]
pub fn set_show_notifications(state: State<'_, AppState>, enabled: bool) -> bool {
    let mut mgr = state.manager.write();
    mgr.show_notifications = enabled;
    enabled
}

/// Store desktop-configured browser extension capture rules & active UI theme so the extension can sync them via RPC.
#[tauri::command]
pub fn set_browser_rules(
    state: State<'_, AppState>,
    file_extensions: Option<String>,
    excluded_domains: Option<String>,
    theme: Option<String>,
    updated_at: Option<i64>,
    #[allow(non_snake_case)] fileExtensions: Option<String>,
    #[allow(non_snake_case)] excludedDomains: Option<String>,
    #[allow(non_snake_case)] updatedAt: Option<i64>,
) -> i64 {
    let exts_opt = file_extensions.or(fileExtensions).map(|s| s.trim().to_string());
    let excl_opt = excluded_domains.or(excludedDomains).map(|s| s.trim().to_string());
    let theme_opt = theme
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "dark" || s == "light");
    let ts = updated_at
        .or(updatedAt)
        .filter(|v| *v > 0)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let mut mgr = state.manager.write();
    if let Some(exts) = exts_opt {
        mgr.browser_file_extensions = exts;
    }
    if let Some(excl) = excl_opt {
        mgr.browser_excluded_domains = excl;
    }
    if let Some(th) = theme_opt {
        mgr.ui_theme = th;
    }
    mgr.browser_rules_updated_at = ts;
    ts
}

/// Read the latest browser capture rules & UI theme (including updates pushed from the extension Popup via POST /api/rules).
#[tauri::command]
pub fn get_browser_rules(state: State<'_, AppState>) -> serde_json::Value {
    let mgr = state.manager.read();
    serde_json::json!({
        "file_extensions": mgr.browser_file_extensions,
        "excluded_domains": mgr.browser_excluded_domains,
        "theme": mgr.ui_theme,
        "updated_at": mgr.browser_rules_updated_at,
    })
}

/// Manually extract a downloaded archive file into a sibling folder.
/// Scoped to allowed download directories and blocks UNC paths.
#[tauri::command]
pub async fn extract_archive(
    state: State<'_, AppState>,
    path: Option<String>,
    file_path: Option<String>,
    #[allow(non_snake_case)] filePath: Option<String>,
    filename: Option<String>,
) -> Result<serde_json::Value, String> {
    let raw = path
        .or(file_path)
        .or(filePath)
        .ok_or_else(|| "Missing archive path".to_string())?;
    let (default_downloads, allowed_roots) = {
        let mgr = state.manager.read();
        (mgr.default_download_dir.clone(), collect_allowed_download_roots(&mgr))
    };
    if crate::engine::is_unc_path(std::path::Path::new(&raw)) {
        return Err("Refused to extract remote UNC path".to_string());
    }
    let candidates = resolve_candidate_file_paths(Some(raw.trim()), filename.as_deref(), &default_downloads);
    let p = candidates
        .into_iter()
        .find(|c| c.is_file() && is_path_within_allowed_roots(c, &allowed_roots))
        .ok_or_else(|| "Archive file not found in download directory".to_string())?;
    let (extracted_dir, files_count) = tokio::task::spawn_blocking(move || storage::extract_archive_to_folder(&p))
        .await
        .map_err(|e| format!("Extraction worker failed: {}", e))??;
    Ok(serde_json::json!({
        "extracted_dir": extracted_dir.to_string_lossy().to_string(),
        "files_count": files_count,
    }))
}

/// Schedule a safe OS shutdown after a grace countdown (clamped to 10..=600 seconds, or 0 for immediate).
#[tauri::command]
pub fn schedule_system_shutdown(
    delay_secs: Option<u64>,
    #[allow(non_snake_case)] delaySecs: Option<u64>,
) -> Result<u64, String> {
    let delay = delay_secs.or(delaySecs).unwrap_or(60).min(600);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let shutdown_bin = crate::engine::system_binary_path("shutdown.exe");
        // Abort any previously queued shutdown before scheduling a fresh countdown.
        let _ = std::process::Command::new(&shutdown_bin)
            .args(["/a"])
            .creation_flags(0x08000000)
            .output();
        let output = std::process::Command::new(&shutdown_bin)
            .args([
                "/s",
                "/t",
                &delay.to_string(),
                "/c",
                "SuperIDM: All downloads completed. Shutting down PC.",
            ])
            .creation_flags(0x08000000)
            .output()
            .map_err(|e| format!("Failed to invoke Windows shutdown: {}", e))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(format!("Windows shutdown command failed: {}", detail));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mins = ((delay + 59) / 60).max(1);
        let status = std::process::Command::new("shutdown")
            .args(["-h", &format!("+{}", mins)])
            .status()
            .map_err(|e| format!("Failed to schedule shutdown: {}", e))?;
        if !status.success() {
            return Err("System shutdown command exited with an error".to_string());
        }
    }
    Ok(delay)
}

/// Cancel a previously scheduled OS shutdown (`shutdown /a` on Windows).
#[tauri::command]
pub fn cancel_system_shutdown() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new(crate::engine::system_binary_path("shutdown.exe"))
            .args(["/a"])
            .creation_flags(0x08000000)
            .output()
            .map_err(|e| format!("Failed to cancel Windows shutdown: {}", e))?;
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("shutdown")
            .args(["-c"])
            .output();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_resolve_candidate_paths_exact_dir_and_sanitized() {
        let dir = TempDir::new().unwrap();
        let video_real = dir.path().join("Is Google Gemini Back？.mp4");
        std::fs::write(&video_real, b"video bytes").unwrap();

        // When destination is just the folder and UI sanitized `?` -> `_`
        let cands = resolve_candidate_file_paths(
            Some(&dir.path().to_string_lossy()),
            Some("Is Google Gemini Back_.mp4"),
            dir.path(),
        );
        assert!(cands.iter().any(|p| p == &video_real && p.is_file()));
    }

    #[tokio::test]
    async fn test_cleanup_task_files_deletes_video_and_parts() {
        let dir = TempDir::new().unwrap();
        let main_file = dir.path().join("My Video.mp4");
        let part_file = dir.path().join("My Video.mp4.part");
        let frag_file = dir.path().join("My Video.f399.mp4.part");
        let sidecar_file = PathBuf::from(format!("{}.part.json", main_file.to_string_lossy()));

        std::fs::write(&main_file, b"mp4").unwrap();
        std::fs::write(&part_file, b"part").unwrap();
        std::fs::write(&frag_file, b"frag").unwrap();
        std::fs::write(&sidecar_file, b"{}").unwrap();

        // delete_completed_file = false removes only sidecar/temp fragments, preserves main file
        let _ = cleanup_task_files(&[main_file.clone()], false).await;
        assert!(main_file.exists());
        assert!(!part_file.exists());
        assert!(!frag_file.exists());
        assert!(!sidecar_file.exists());

        // delete_completed_file = true physically deletes the video/program itself
        let deleted = cleanup_task_files(&[main_file.clone()], true).await;
        assert!(!main_file.exists());
        assert!(!deleted.is_empty());
    }

    #[test]
    fn test_validate_and_ensure_save_dir_creates_and_rejects_invalid() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("custom_downloads").join("sub");
        let ensured = validate_and_ensure_save_dir(&nested.to_string_lossy()).expect("should create nested dir");
        assert!(ensured.is_dir());

        // Reject empty path and file-as-dir path
        assert!(validate_and_ensure_save_dir("   ").is_err());
        let file_path = tmp.path().join("not_a_dir.txt");
        std::fs::write(&file_path, b"hi").unwrap();
        assert!(validate_and_ensure_save_dir(&file_path.to_string_lossy()).is_err());
    }

    #[test]
    fn test_detect_install_channel_and_trusted_update_url() {
        assert_eq!(
            detect_install_channel_from_path(std::path::Path::new(r"C:\Program Files\WindowsApps\KuthaSoftWorks.SuperIDM_2.7.7.0_x64\super-idm.exe")),
            "msix"
        );
        assert_eq!(
            detect_install_channel_from_path(std::path::Path::new(r"C:\Program Files\SuperIDM\super-idm.exe")),
            "nsis"
        );
        assert_eq!(
            detect_install_channel_from_path(std::path::Path::new(r"C:\Users\Haider\Desktop\SuperIDM.exe")),
            "portable"
        );

        assert!(is_trusted_update_url("https://github.com/pengener-crypto/SuperIDM/releases/download/v2.7.8/SuperIDM_Setup.exe"));
        assert!(!is_trusted_update_url("https://objects.githubusercontent.com/attacker-repo/evil.exe"));
        assert!(!is_trusted_update_url("https://release-assets.githubusercontent.com/attacker-repo/evil.exe"));
        assert!(!is_trusted_update_url("https://github.com/pengener-crypto/SuperIDM/releases/download/../../other/evil.exe"));
        assert!(!is_trusted_update_url("https://evil.example.com/SuperIDM_Setup.exe"));
        assert!(!is_trusted_update_url("http://github.com/pengener-crypto/SuperIDM/releases/download/v2.7.8/SuperIDM_Setup.exe"));

        assert!(crate::engine::is_unc_path(std::path::Path::new(r"\\attacker\share\payload.exe")));
        assert!(!crate::engine::is_unc_path(std::path::Path::new(r"C:\Users\Test\Downloads\app.exe")));
        let redacted = crate::engine::redact_sensitive_url("https://alice:secret@cdn.example.com/v.mp4?token=abc123&quality=1080&sig=xyz");
        assert!(!redacted.contains("secret") && !redacted.contains("abc123") && !redacted.contains("xyz"));
        assert!(redacted.contains("quality=1080"));
    }

    #[test]
    fn test_windows_path_containment_nonexistent_part_and_exact_cancel() {
        let dir = TempDir::new().unwrap();
        let allowed = vec![dir.path().to_path_buf()];

        // Non-existent target file (e.g. active/paused `.part` task) MUST pass Windows `\\?\` prefix check!
        let nonexistent_target = dir.path().join("in_progress_video.mp4");
        assert!(!nonexistent_target.exists());
        assert!(
            is_path_within_allowed_roots(&nonexistent_target, &allowed),
            "Non-existent download target inside allowed dir must pass containment check"
        );

        // Traversal (`..`), UNC, and outside paths MUST be rejected
        assert!(!is_path_within_allowed_roots(&dir.path().join("..").join("escape.exe"), &allowed));
        assert!(!is_path_within_allowed_roots(std::path::Path::new(r"\\attacker\share\evil.exe"), &allowed));
        assert!(validate_and_ensure_save_dir(r"\\attacker\share\downloads").is_err());

        // Exact yt-dlp fullwidth punctuation matches `？` <-> `_`, NEVER collides `-` vs `_`
        let ytdlp_video = dir.path().join("Is Google Gemini Back？.mp4");
        let unrelated_zip = dir.path().join("Report-2026.zip");
        std::fs::write(&ytdlp_video, b"mp4").unwrap();
        std::fs::write(&unrelated_zip, b"zip").unwrap();

        let video_cands = resolve_exact_candidate_paths(
            Some(&dir.path().to_string_lossy()),
            Some("Is Google Gemini Back_.mp4"),
            dir.path(),
        );
        assert!(video_cands.contains(&ytdlp_video), "Should resolve exact yt-dlp fullwidth punctuation variant");

        let zip_cands = resolve_exact_candidate_paths(
            Some(&dir.path().to_string_lossy()),
            Some("Report_2026.zip"),
            dir.path(),
        );
        assert!(!zip_cands.contains(&unrelated_zip), "Must NEVER match unrelated Report-2026.zip when cancelling Report_2026.zip");
    }
}


