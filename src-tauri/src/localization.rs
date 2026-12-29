use chrono::Local;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use tauri::Emitter;

// ── Data structures ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct L10nPackage {
    pub path: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_blitz_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FontPackage {
    pub id: String,
    pub name: String,
    pub path: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlitzMetadataItem {
    pub id: String,
    pub name: String,
    pub l10n: L10nPackage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<FontPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractManifest {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub supported_game_version: String,
    pub files: HashMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompatibilityStatus {
    Compatible,
    UpdateGame,
    WaitingAdaptation,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstInfo {
    pub language: String,
    pub date: String,
    pub loc_version: String,
    pub l10n_etag: String,
    pub font_version: String,
    pub font_etag: String,
    pub font_id: String,
    pub installed_game_version: String,
    #[serde(default)]
    pub supported_game_version: String,
    pub app_version: String,
    pub backups: HashMap<String, String>,
    #[serde(default)]
    pub l10n_files: Vec<String>,
    #[serde(default)]
    pub font_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalizationUpdateInfo {
    pub has_update: bool,
    pub l10n_update_available: bool,
    pub font_update_available: bool,
    pub remote_loc_version: String,
    pub remote_supported_game_version: String,
    pub remote_compatible: bool,
    pub remote_compatibility: CompatibilityStatus,
    pub remote_l10n_etag: String,
    pub remote_font_etag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlitzStatus {
    pub path: String,
    pub version: String,
    pub loc_installed: bool,
    pub loc_version: String,
    pub font_version: String,
    pub loc_language: String,
    pub is_compatible: bool,
    pub supported_game_version: String,
    pub compatibility: CompatibilityStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgressPayload {
    pub step: String,
    pub percent: u32,
    pub message: String,
    pub message_key: String,
    pub message_params: HashMap<String, String>,
    pub instance: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

const INST_INFO_FILE: &str = "lbi_inst.json";
const METADATA_CACHE_FILE: &str = "blitz_metadata.json";
static INSPECT_COUNTER: AtomicU64 = AtomicU64::new(0);
static CACHE_DOWNLOAD_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn normalize_etag(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix("W/").or_else(|| s.strip_prefix("w/")).unwrap_or(s);
    s.trim_matches('"').trim().to_string()
}

fn etags_match(a: &str, b: &str) -> bool {
    let na = normalize_etag(a);
    let nb = normalize_etag(b);
    !na.is_empty() && !nb.is_empty() && na == nb
}

fn instance_fingerprint(blitz_path: &str) -> String {
    let normalized = blitz_path.to_lowercase().replace('\\', "/");
    let mut hasher = Sha256::new();
    hasher.update(normalized.as_bytes());
    let result = hasher.finalize();
    hex::encode(&result[..8])
}

fn backup_dir(fingerprint: &str) -> PathBuf {
    crate::config::get_data_dir().join("backups").join(fingerprint)
}

fn cache_dir() -> PathBuf { crate::config::get_data_dir().join("cache") }

fn temp_extract_dir() -> PathBuf { std::env::temp_dir().join("lbi_extract") }

pub fn build_client(proxy_url: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(120));
    if let Some(url) = proxy_url {
        let proxy = reqwest::Proxy::all(url).map_err(|e| format!("Failed to create proxy: {}", e))?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|e| format!("Failed to build HTTP client: {}", e))
}

fn is_version_compatible(supported: &str, actual: &str) -> bool {
    if supported == "*" || supported == actual { return true; }
    if let Some(stripped) = actual.strip_prefix(supported) {
        return stripped.is_empty() || stripped.starts_with('.');
    }
    false
}

fn parse_version_segments(v: &str) -> Vec<u32> {
    v.split('.')
        .filter_map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() { None } else { digits.parse::<u32>().ok() }
        })
        .collect()
}

fn compare_game_version(supported: &str, actual: &str) -> CompatibilityStatus {
    let sup = supported.trim();
    let act = actual.trim();
    if sup == "*" {
        return CompatibilityStatus::Compatible;
    }
    if sup.is_empty() || act.is_empty() {
        return CompatibilityStatus::Unknown;
    }
    if is_version_compatible(sup, act) {
        return CompatibilityStatus::Compatible;
    }
    let sup_segs = parse_version_segments(sup);
    let act_segs = parse_version_segments(act);
    if sup_segs.is_empty() || act_segs.is_empty() {
        return CompatibilityStatus::Unknown;
    }
    for i in 0..sup_segs.len().max(act_segs.len()) {
        let s = sup_segs.get(i).copied().unwrap_or(0);
        let a = act_segs.get(i).copied().unwrap_or(0);
        if s > a {
            return CompatibilityStatus::UpdateGame;
        }
        if s < a {
            return CompatibilityStatus::WaitingAdaptation;
        }
    }
    CompatibilityStatus::Compatible
}

// ── Metadata ──

pub async fn fetch_blitz_metadata(_proxy_url: Option<&str>) -> Result<Vec<BlitzMetadataItem>, String> {
    let items = vec![BlitzMetadataItem {
        id: "zh_CN".into(), name: "简体中文".into(),
        l10n: L10nPackage { path: "https://gitee.com/localizedblitz/blitz-l10n-chs/raw/main/l10n.7z".into(), version: String::new(), supported_blitz_version: None },
        font: Some(FontPackage { id: "srcwagon_mc".into(), name: "SrcWagon MainlandCN".into(), path: "https://pub-e75a159ebad9491ea3597f0b48e69823.r2.dev/blitz/fonts/SrcWagon-MainlandCN.7z".into(), version: String::new() }),
    }];
    let _ = write_cached_blitz_metadata(&items);
    Ok(items)
}

pub fn read_cached_blitz_metadata() -> Option<Vec<BlitzMetadataItem>> {
    let path = cache_dir().join(METADATA_CACHE_FILE);
    let content = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&content).ok()
}

fn write_cached_blitz_metadata(items: &[BlitzMetadataItem]) -> Result<(), String> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create cache dir: {}", e))?;
    let content = serde_json::to_string_pretty(items).map_err(|e| format!("Failed to serialize metadata: {}", e))?;
    std::fs::write(dir.join(METADATA_CACHE_FILE), content).map_err(|e| format!("Failed to write metadata cache: {}", e))?;
    Ok(())
}

fn emit_progress(app: &tauri::AppHandle, instance: &str, step: &str, percent: u32, message_key: &str, downloaded_bytes: u64, total_bytes: u64) {
    let payload = ProgressPayload { step: step.to_string(), percent, message: String::new(), message_key: message_key.to_string(), message_params: HashMap::new(), instance: instance.to_string(), downloaded_bytes, total_bytes };
    let _ = app.emit("install-progress", payload);
}

// ── HTTP HEAD & 7z helpers ──

async fn fetch_head_info(client: &reqwest::Client, url: &str) -> Result<(u64, String), String> {
    let resp = client
        .head(url)
        .send()
        .await
        .map_err(|e| format!("HEAD request failed for {}: {}", url, e))?;
    if !resp.status().is_success() {
        return Err(format!("HEAD request failed for {}: HTTP {}", url, resp.status()));
    }
    let len = resp.content_length().unwrap_or(0);
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(normalize_etag)
        .unwrap_or_default();
    Ok((len, etag))
}

fn read_manifest_from_7z(archive_path: &Path) -> Result<ExtractManifest, String> {
    let id = INSPECT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = temp_extract_dir().join(format!("inspect_{}_{}", std::process::id(), id));
    let result = (|| {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create temp inspect dir: {}", e))?;
        sevenz_rust::decompress_file(archive_path, &dir)
            .map_err(|e| format!("Failed to extract archive for inspection: {}", e))?;
        let manifest_path = dir.join("metadata.json");
        let content = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("Failed to read metadata.json from archive: {}", e))?;
        serde_json::from_str::<ExtractManifest>(&content)
            .map_err(|e| format!("Failed to parse metadata.json from archive: {}", e))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn ensure_cached_7z(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    expected_etag: &str,
) -> Result<(PathBuf, String), String> {
    let _guard = CACHE_DOWNLOAD_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    let cache = cache_dir();
    let cached_7z = cache.join(format!("{}.7z", label));
    let cached_etag_path = cache.join(format!("{}.etag", label));
    let cached_etag = std::fs::read_to_string(&cached_etag_path).unwrap_or_default();

    if cached_7z.exists() && etags_match(&cached_etag, expected_etag) {
        return Ok((cached_7z, normalize_etag(&cached_etag)));
    }

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed to download {}: {}", label, e))?;
    if !response.status().is_success() {
        return Err(format!("Failed to download {}: HTTP {}", label, response.status()));
    }
    let resp_etag = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(normalize_etag)
        .unwrap_or_default();
    let final_etag = if !resp_etag.is_empty() {
        resp_etag
    } else {
        normalize_etag(expected_etag)
    };

    std::fs::create_dir_all(&cache).map_err(|e| format!("Failed to create cache dir: {}", e))?;
    let temp_dl = cache.join(format!("{}.7z.dl", label));
    let mut file =
        std::fs::File::create(&temp_dl).map_err(|e| format!("Failed to create cache file: {}", e))?;
    let mut stream = response.bytes_stream();
    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|e| format!("Download error: {}", e))?;
        file.write_all(&chunk).map_err(|e| format!("Write error: {}", e))?;
    }
    drop(file);

    let _ = std::fs::remove_file(&cached_7z);
    std::fs::rename(&temp_dl, &cached_7z).map_err(|e| format!("Failed to save cached 7z: {}", e))?;
    let _ = std::fs::write(&cached_etag_path, &final_etag);

    Ok((cached_7z, final_etag))
}

pub async fn check_localization_update(
    blitz_path: &str,
    lang_id: &str,
    proxy_url: Option<&str>,
) -> Result<LocalizationUpdateInfo, String> {
    let data_dir = PathBuf::from(blitz_path).join("Data");
    let inst_info_path = data_dir.join(INST_INFO_FILE);
    let old_inst: Option<InstInfo> = std::fs::read_to_string(&inst_info_path)
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok());

    let target_lang = match old_inst.as_ref() {
        Some(inst) if !inst.language.is_empty() => inst.language.as_str(),
        _ => lang_id,
    };

    let metadata_items = fetch_blitz_metadata(proxy_url).await?;
    let lang_meta = metadata_items
        .iter()
        .find(|m| m.id == target_lang)
        .ok_or_else(|| format!("Language '{}' not found", target_lang))?;

    let client = build_client(proxy_url)?;
    let (_, mut remote_l10n_etag) = fetch_head_info(&client, &lang_meta.l10n.path).await?;
    let exe_version = crate::version::get_exe_version(blitz_path).unwrap_or_default();

    let Some(old_inst) = old_inst else {
        let (cached_l10n_path, effective_etag) =
            ensure_cached_7z(&client, &lang_meta.l10n.path, "l10n", &remote_l10n_etag).await?;
        let manifest = read_manifest_from_7z(&cached_l10n_path)?;
        let remote_compatibility = compare_game_version(&manifest.supported_game_version, &exe_version);
        return Ok(LocalizationUpdateInfo {
            has_update: false,
            l10n_update_available: false,
            font_update_available: false,
            remote_loc_version: manifest.version,
            remote_supported_game_version: manifest.supported_game_version,
            remote_compatible: remote_compatibility == CompatibilityStatus::Compatible,
            remote_compatibility,
            remote_l10n_etag: effective_etag,
            remote_font_etag: String::new(),
        });
    };

    let remote_font_etag = if let Some(fm) = &lang_meta.font {
        match fetch_head_info(&client, &fm.path).await {
            Ok((_, et)) => et,
            Err(e) => {
                log::warn!("Font HEAD check failed: {}", e);
                String::new()
            }
        }
    } else {
        String::new()
    };

    let l10n_etag_changed =
        !remote_l10n_etag.is_empty() && !etags_match(&old_inst.l10n_etag, &remote_l10n_etag);
    let font_update_available = lang_meta.font.is_some()
        && !old_inst.font_etag.is_empty()
        && !remote_font_etag.is_empty()
        && !etags_match(&old_inst.font_etag, &remote_font_etag);

    let (
        l10n_update_available,
        remote_loc_version,
        remote_supported_game_version,
        remote_compatibility,
    ) = if l10n_etag_changed {
        let (cached_l10n_path, effective_etag) =
            ensure_cached_7z(&client, &lang_meta.l10n.path, "l10n", &remote_l10n_etag).await?;
        let manifest = read_manifest_from_7z(&cached_l10n_path)?;
        let compat = compare_game_version(&manifest.supported_game_version, &exe_version);
        remote_l10n_etag = effective_etag;
        (true, manifest.version, manifest.supported_game_version, compat)
    } else {
        let supported_ver = if !old_inst.supported_game_version.is_empty() {
            old_inst.supported_game_version.clone()
        } else {
            let cache = cache_dir();
            let cached_7z = cache.join("l10n.7z");
            let cached_etag = std::fs::read_to_string(cache.join("l10n.etag")).unwrap_or_default();
            if cached_7z.exists() && etags_match(&cached_etag, &remote_l10n_etag) {
                read_manifest_from_7z(&cached_7z)
                    .map(|m| m.supported_game_version)
                    .unwrap_or_else(|_| old_inst.installed_game_version.clone())
            } else {
                old_inst.installed_game_version.clone()
            }
        };
        let compat = compare_game_version(&supported_ver, &exe_version);
        (false, old_inst.loc_version.clone(), supported_ver, compat)
    };

    let remote_compatible = remote_compatibility == CompatibilityStatus::Compatible;
    let has_update = (l10n_update_available && remote_compatible) || font_update_available;

    Ok(LocalizationUpdateInfo {
        has_update,
        l10n_update_available,
        font_update_available,
        remote_loc_version,
        remote_supported_game_version,
        remote_compatible,
        remote_compatibility,
        remote_l10n_etag,
        remote_font_etag,
    })
}

// ── 7z download + extract ──

async fn download_and_extract_7z(
    app: Option<&tauri::AppHandle>,
    instance: &str,
    url: &str,
    dest_dir: &Path,
    proxy_url: Option<&str>,
    label: &str,
    if_none_match: Option<&str>,
) -> Result<(String, bool), String> {
    let client = build_client(proxy_url)?;

    // HEAD request to get file size and ETag
    let (total_bytes, etag) = fetch_head_info(&client, url).await.unwrap_or((0u64, String::new()));

    // If stored ETag from lbi_inst matches remote ETag → skip extraction completely
    if let Some(stored) = if_none_match {
        if etags_match(stored, &etag) {
            log::info!("{}: ETag unchanged, skipping download and extraction", label);
            if let Some(app) = app { emit_progress(app, instance, "download", 100, label, 0, 0); }
            return Ok((normalize_etag(&etag), false));
        }
    }

    // Check cache: cached 7z + matching ETag
    let cache = cache_dir();
    let cached_7z = cache.join(format!("{}.7z", label));
    let cached_etag_path = cache.join(format!("{}.etag", label));
    let cached_etag = std::fs::read_to_string(&cached_etag_path).unwrap_or_default();

    // If cached file exists and ETag matches → extract from cache
    if cached_7z.exists() && etags_match(&cached_etag, &etag) {
        log::info!("{}: cached 7z matches ETag, extracting from cache", label);
        if let Some(app) = app { emit_progress(app, instance, "download", 100, label, 0, 0); }
        if let Some(app) = app { emit_progress(app, instance, "extract", 0, "extracting", 0, 0); }
        std::fs::create_dir_all(dest_dir).map_err(|e| format!("Failed to create extract dir: {}", e))?;
        sevenz_rust::decompress_file(&cached_7z, dest_dir).map_err(|e| format!("Failed to extract {}: {}", label, e))?;
        if let Some(app) = app { emit_progress(app, instance, "extract", 100, "extracted", 0, 0); }
        return Ok((normalize_etag(&etag), true));
    }

    // Need to download — save to cache dir
    let response = client.get(url).send().await.map_err(|e| format!("Failed to download {}: {}", label, e))?;
    if !response.status().is_success() {
        return Err(format!("Failed to download {}: HTTP {}", label, response.status()));
    }
    let total_bytes = if total_bytes > 0 { total_bytes } else { response.content_length().unwrap_or(0) };
    let etag = if etag.is_empty() {
        response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(normalize_etag)
            .unwrap_or_default()
    } else {
        etag
    };
    let mut downloaded: u64 = 0;

    std::fs::create_dir_all(&cache).map_err(|e| format!("Failed to create cache dir: {}", e))?;
    let temp_dl = cache.join(format!("{}.7z.dl", label));
    let mut file = std::fs::File::create(&temp_dl).map_err(|e| format!("Failed to create cache file: {}", e))?;
    let mut stream = response.bytes_stream();
    while let Some(chunk_result) = stream.next().await {
        let chunk = chunk_result.map_err(|e| format!("Download error: {}", e))?;
        file.write_all(&chunk).map_err(|e| format!("Write error: {}", e))?;
        downloaded += chunk.len() as u64;
        let pct = if total_bytes > 0 { ((downloaded as f64 / total_bytes as f64) * 100.0).min(99.0) as u32 } else { 0 };
        if let Some(app) = app { emit_progress(app, instance, "download", pct, label, downloaded, total_bytes); }
    }
    drop(file);
    if let Some(app) = app { emit_progress(app, instance, "download", 100, label, downloaded, total_bytes); }

    // Atomically move to cached location and write ETag
    let _ = std::fs::remove_file(&cached_7z);
    std::fs::rename(&temp_dl, &cached_7z).map_err(|e| format!("Failed to save cached 7z: {}", e))?;
    let _ = std::fs::write(&cached_etag_path, &etag);

    // Extract from cache
    if let Some(app) = app { emit_progress(app, instance, "extract", 0, "extracting", 0, 0); }
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("Failed to create extract dir: {}", e))?;
    sevenz_rust::decompress_file(&cached_7z, dest_dir).map_err(|e| format!("Failed to extract {}: {}", label, e))?;
    if let Some(app) = app { emit_progress(app, instance, "extract", 100, "extracted", 0, 0); }

    Ok((etag, true))
}

// ── File backup ──

fn backup_single_file_in(bkp_dir: &Path, data_dir: &Path, relative_path: &str) -> Result<String, String> {
    let src = data_dir.join(relative_path);
    if !src.is_file() { return Ok(String::new()); }
    std::fs::create_dir_all(bkp_dir).map_err(|e| format!("Failed to create backup dir: {}", e))?;
    let mut hasher = Sha256::new();
    hasher.update(relative_path.as_bytes());
    let hash = hex::encode(&hasher.finalize()[..12]);
    let ext = Path::new(relative_path).extension().and_then(|e| e.to_str()).unwrap_or("");
    let backup_name = if ext.is_empty() { format!("{}.bak", hash) } else { format!("{}.{}", hash, ext) };
    let dst = bkp_dir.join(&backup_name);
    std::fs::copy(&src, &dst).map_err(|e| format!("Failed to backup {}: {}", relative_path, e))?;
    Ok(backup_name)
}

fn preserve_or_backup_file_in(
    bkp_dir: &Path,
    data_dir: &Path,
    relative_path: &str,
    existing_backups: &HashMap<String, String>,
) -> Result<String, String> {
    if let Some(existing_name) = existing_backups.get(relative_path) {
        if existing_name.is_empty() {
            return Ok(String::new());
        }
        if bkp_dir.join(existing_name).is_file() {
            return Ok(existing_name.clone());
        }
    }
    backup_single_file_in(bkp_dir, data_dir, relative_path)
}

fn restore_single_file_in(bkp_dir: &Path, data_dir: &Path, relative_path: &str, backup_name: &str) -> Result<(), String> {
    if backup_name.is_empty() {
        let target = data_dir.join(relative_path);
        if target.is_file() { let _ = std::fs::remove_file(&target); }
        return Ok(());
    }
    let src = bkp_dir.join(backup_name);
    let dst = data_dir.join(relative_path);
    if let Some(parent) = dst.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir for restore: {}", e))?; }
    std::fs::copy(&src, &dst).map_err(|e| format!("Failed to restore {}: {}", relative_path, e))?;
    Ok(())
}

fn cleanup_removed_files_in(
    bkp_dir: &Path,
    data_dir: &Path,
    old_files: &[String],
    new_files: &HashSet<String>,
    keep_files: &HashSet<String>,
    backups: &mut HashMap<String, String>,
) -> Result<(), String> {
    for rel in old_files {
        if !new_files.contains(rel) && !keep_files.contains(rel) {
            if let Some(backup_name) = backups.remove(rel) {
                restore_single_file_in(bkp_dir, data_dir, rel, &backup_name)?;
                if !backup_name.is_empty() {
                    let _ = std::fs::remove_file(bkp_dir.join(&backup_name));
                }
            }
        }
    }
    Ok(())
}

fn restore_single_file(data_dir: &Path, relative_path: &str, backup_name: &str, fingerprint: &str) -> Result<(), String> {
    let bkp_dir = backup_dir(fingerprint);
    restore_single_file_in(&bkp_dir, data_dir, relative_path, backup_name)
}

fn collect_manifest_dst_files(manifest: &ExtractManifest, extract_dir: &Path) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for (src_rel, dst_list) in &manifest.files {
        let src_file = extract_dir.join(src_rel);
        if !src_file.is_file() { continue; }
        for dst_rel in dst_list {
            if seen.insert(dst_rel.clone()) {
                list.push(dst_rel.clone());
            }
        }
    }
    list
}

// ── Install ──

pub async fn install_blitz(app: Option<&tauri::AppHandle>, blitz_path: &str, lang_id: &str, proxy_url: Option<&str>) -> Result<String, String> {
    let blitz_dir = PathBuf::from(blitz_path);
    let data_dir = blitz_dir.join("Data");
    let fingerprint = instance_fingerprint(blitz_path);
    let bkp_dir = backup_dir(&fingerprint);
    if let Some(app) = app { emit_progress(app, blitz_path, "start", 0, "preparing", 0, 0); }

    let metadata_items = match fetch_blitz_metadata(proxy_url).await {
        Ok(items) if !items.is_empty() => items,
        _ => return Err("No localization metadata available.".to_string()),
    };
    let lang_meta = metadata_items.iter().find(|m| m.id == lang_id).ok_or_else(|| format!("Language '{}' not found", lang_id))?;
    let font_meta = lang_meta.font.as_ref();
    let game_version = crate::version::get_exe_version(blitz_path).unwrap_or_default();
    let inst_info_path = data_dir.join(INST_INFO_FILE);
    let old_inst: Option<InstInfo> = std::fs::read_to_string(&inst_info_path).ok().and_then(|c| serde_json::from_str(&c).ok());

    let same_base_install = old_inst
        .as_ref()
        .map(|i| i.installed_game_version == game_version && i.language == lang_id)
        .unwrap_or(false);
    let mut all_backups: HashMap<String, String> = old_inst
        .as_ref()
        .map(|i| i.backups.clone())
        .unwrap_or_default();
    let old_l10n_files: Vec<String> = old_inst
        .as_ref()
        .map(|i| i.l10n_files.clone())
        .unwrap_or_default();
    let old_font_files: Vec<String> = old_inst
        .as_ref()
        .map(|i| i.font_files.clone())
        .unwrap_or_default();

    // L10n
    let l10n_extract_dir = temp_extract_dir().join("l10n");
    let _ = std::fs::remove_dir_all(&l10n_extract_dir);
    let l10n_if_none_match = if same_base_install {
        old_inst.as_ref().map(|i| i.l10n_etag.as_str())
    } else {
        None
    };
    let (l10n_etag, l10n_extracted) = download_and_extract_7z(
        app,
        blitz_path,
        &lang_meta.l10n.path,
        &l10n_extract_dir,
        proxy_url,
        "l10n",
        l10n_if_none_match,
    )
    .await?;

    let (l10n_version, final_l10n_files, l10n_supported_game_version) = if l10n_extracted {
        if l10n_extract_dir.join("metadata.json").exists() {
            let l10n_manifest: ExtractManifest = {
                let content = std::fs::read_to_string(l10n_extract_dir.join("metadata.json")).map_err(|e| format!("Failed to read l10n metadata.json: {}", e))?;
                serde_json::from_str(&content).map_err(|e| format!("Failed to parse l10n metadata.json: {}", e))?
            };
            if compare_game_version(&l10n_manifest.supported_game_version, &game_version) != CompatibilityStatus::Compatible {
                let _ = std::fs::remove_dir_all(&l10n_extract_dir);
                return Err(format!("No supported version: artifact requires game version {}, but you have {}", l10n_manifest.supported_game_version, game_version));
            }
            let new_l10n_files = collect_manifest_dst_files(&l10n_manifest, &l10n_extract_dir);
            let new_l10n_set: HashSet<String> = new_l10n_files.iter().cloned().collect();
            let keep_font_set: HashSet<String> = old_font_files.iter().cloned().collect();
            cleanup_removed_files_in(&bkp_dir, &data_dir, &old_l10n_files, &new_l10n_set, &keep_font_set, &mut all_backups)?;

            let mut idx: u32 = 0;
            for (src_rel, dst_list) in &l10n_manifest.files {
                let src_file = l10n_extract_dir.join(src_rel);
                if !src_file.is_file() { continue; }
                for dst_rel in dst_list {
                    let backup_name = preserve_or_backup_file_in(&bkp_dir, &data_dir, dst_rel, &all_backups)?;
                    all_backups.insert(dst_rel.clone(), backup_name);
                    let dst_path = data_dir.join(dst_rel);
                    if let Some(parent) = dst_path.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir {}: {}", parent.display(), e))?; }
                    std::fs::copy(&src_file, &dst_path).map_err(|e| format!("Failed to install {}: {}", dst_rel, e))?;
                }
                idx += 1;
                if let Some(app) = app { emit_progress(app, blitz_path, "install_l10n", (idx as f64 / l10n_manifest.files.len().max(1) as f64 * 100.0).min(99.0) as u32, "installing_l10n", 0, 0); }
            }
            (l10n_manifest.version, new_l10n_files, l10n_manifest.supported_game_version)
        } else {
            (
                old_inst.as_ref().map(|i| i.loc_version.clone()).unwrap_or_default(),
                old_l10n_files.clone(),
                old_inst.as_ref().map(|i| i.supported_game_version.clone()).unwrap_or_default(),
            )
        }
    } else {
        (
            old_inst.as_ref().map(|i| i.loc_version.clone()).unwrap_or_default(),
            old_l10n_files.clone(),
            old_inst.as_ref().map(|i| i.supported_game_version.clone()).unwrap_or_default(),
        )
    };
    let _ = std::fs::remove_dir_all(&l10n_extract_dir);

    // Font
    let (font_version, font_etag, final_font_files) = if let Some(fm) = font_meta {
        let font_extract_dir = temp_extract_dir().join("font");
        let _ = std::fs::remove_dir_all(&font_extract_dir);
        let font_if_none_match = if same_base_install && old_inst.as_ref().map(|i| !i.font_etag.is_empty()).unwrap_or(false) {
            old_inst.as_ref().map(|i| i.font_etag.as_str())
        } else {
            None
        };
        let (etag, font_extracted) = download_and_extract_7z(
            app,
            blitz_path,
            &fm.path,
            &font_extract_dir,
            proxy_url,
            "font",
            font_if_none_match,
        )
        .await?;

        if font_extracted {
            if font_extract_dir.join("metadata.json").exists() {
                let font_manifest: ExtractManifest = {
                    let content = std::fs::read_to_string(font_extract_dir.join("metadata.json")).map_err(|e| format!("Failed to read font metadata.json: {}", e))?;
                    serde_json::from_str(&content).map_err(|e| format!("Failed to parse font metadata.json: {}", e))?
                };
                if !is_version_compatible(&font_manifest.supported_game_version, &game_version) {
                    log::warn!("Font not compatible with game {}; skipping.", game_version);
                    let empty_new: HashSet<String> = HashSet::new();
                    let keep_l10n_set: HashSet<String> = final_l10n_files.iter().cloned().collect();
                    cleanup_removed_files_in(&bkp_dir, &data_dir, &old_font_files, &empty_new, &keep_l10n_set, &mut all_backups)?;
                    let _ = std::fs::remove_dir_all(&font_extract_dir);
                    (String::new(), String::new(), Vec::new())
                } else {
                    let new_font_files = collect_manifest_dst_files(&font_manifest, &font_extract_dir);
                    let new_font_set: HashSet<String> = new_font_files.iter().cloned().collect();
                    let keep_l10n_set: HashSet<String> = final_l10n_files.iter().cloned().collect();
                    cleanup_removed_files_in(&bkp_dir, &data_dir, &old_font_files, &new_font_set, &keep_l10n_set, &mut all_backups)?;

                    let mut idx: u32 = 0;
                    for (src_rel, dst_list) in &font_manifest.files {
                        let src_file = font_extract_dir.join(src_rel);
                        if !src_file.is_file() { continue; }
                        for dst_rel in dst_list {
                            let backup_name = preserve_or_backup_file_in(&bkp_dir, &data_dir, dst_rel, &all_backups)?;
                            all_backups.insert(dst_rel.clone(), backup_name);
                            let dst_path = data_dir.join(dst_rel);
                            if let Some(parent) = dst_path.parent() { std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create dir {}: {}", parent.display(), e))?; }
                            std::fs::copy(&src_file, &dst_path).map_err(|e| format!("Failed to install font {}: {}", dst_rel, e))?;
                        }
                        idx += 1;
                        if let Some(app) = app { emit_progress(app, blitz_path, "install_font", (idx as f64 / font_manifest.files.len().max(1) as f64 * 100.0).min(99.0) as u32, "installing_font", 0, 0); }
                    }
                    let _ = std::fs::remove_dir_all(&font_extract_dir);
                    (font_manifest.version, etag, new_font_files)
                }
            } else {
                let _ = std::fs::remove_dir_all(&font_extract_dir);
                (
                    old_inst.as_ref().map(|i| i.font_version.clone()).unwrap_or_default(),
                    etag,
                    old_font_files.clone(),
                )
            }
        } else {
            let _ = std::fs::remove_dir_all(&font_extract_dir);
            (
                old_inst.as_ref().map(|i| i.font_version.clone()).unwrap_or_default(),
                etag,
                old_font_files.clone(),
            )
        }
    } else {
        let empty_new: HashSet<String> = HashSet::new();
        let keep_l10n_set: HashSet<String> = final_l10n_files.iter().cloned().collect();
        cleanup_removed_files_in(&bkp_dir, &data_dir, &old_font_files, &empty_new, &keep_l10n_set, &mut all_backups)?;
        (String::new(), String::new(), Vec::new())
    };

    let inst_info = InstInfo {
        language: lang_id.to_string(),
        date: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        loc_version: l10n_version,
        l10n_etag,
        font_version,
        font_etag,
        font_id: font_meta.map(|f| f.id.clone()).unwrap_or_default(),
        installed_game_version: game_version,
        supported_game_version: l10n_supported_game_version,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        backups: all_backups,
        l10n_files: final_l10n_files,
        font_files: final_font_files,
    };
    let content = serde_json::to_string_pretty(&inst_info).map_err(|e| format!("Failed to serialize inst info: {}", e))?;
    std::fs::write(&inst_info_path, content).map_err(|e| format!("Failed to write inst info: {}", e))?;
    let _ = std::fs::remove_dir_all(&temp_extract_dir());
    if let Some(app) = app { emit_progress(app, blitz_path, "done", 100, "done", 0, 0); }
    Ok(lang_id.to_string())
}

pub fn full_uninstall(target_dir: &Path) -> Result<String, String> {
    let data_dir = target_dir.join("Data");
    let inst_info_path = data_dir.join(INST_INFO_FILE);
    if !inst_info_path.exists() { return Err("No localization installation found.".to_string()); }
    let content = std::fs::read_to_string(&inst_info_path).map_err(|e| format!("Failed to read inst info: {}", e))?;
    let inst_info: InstInfo = serde_json::from_str(&content).map_err(|e| format!("Failed to parse inst info: {}", e))?;
    let blitz_path = target_dir.to_string_lossy().replace('\\', "/");
    let fingerprint = instance_fingerprint(&blitz_path);
    for (rel_path, backup_name) in &inst_info.backups { restore_single_file(&data_dir, rel_path, backup_name, &fingerprint)?; }
    let _ = std::fs::remove_file(&inst_info_path);
    let bkp_dir = backup_dir(&fingerprint);
    let _ = std::fs::remove_dir_all(&bkp_dir);
    log::info!("Uninstall complete for {}", blitz_path);
    Ok("Uninstall complete".to_string())
}

pub fn check_blitz_status(blitz_path: &str, exe_version: &str) -> BlitzStatus {
    let data_dir = PathBuf::from(blitz_path).join("Data");
    let inst_info_path = data_dir.join(INST_INFO_FILE);
    if let Ok(content) = std::fs::read_to_string(&inst_info_path) {
        if let Ok(info) = serde_json::from_str::<InstInfo>(&content) {
            let target_ver = if !info.supported_game_version.is_empty() {
                &info.supported_game_version
            } else {
                &info.installed_game_version
            };
            let compatibility = compare_game_version(target_ver, exe_version);
            let is_compatible = compatibility == CompatibilityStatus::Compatible;
            return BlitzStatus {
                path: blitz_path.to_string(),
                version: exe_version.to_string(),
                loc_installed: true,
                loc_version: info.loc_version,
                font_version: info.font_version,
                loc_language: info.language,
                is_compatible,
                supported_game_version: info.supported_game_version,
                compatibility,
            };
        }
    }
    BlitzStatus {
        path: blitz_path.to_string(),
        version: exe_version.to_string(),
        loc_installed: false,
        loc_version: String::new(),
        font_version: String::new(),
        loc_language: String::new(),
        is_compatible: false,
        supported_game_version: String::new(),
        compatibility: CompatibilityStatus::Unknown,
    }
}

pub fn get_cache_size_bytes() -> u64 {
    let dir = cache_dir();
    if !dir.exists() { return 0; }
    let mut total: u64 = 0;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() { if meta.is_file() { total += meta.len(); } }
        }
    }
    total
}

pub fn clear_all_caches() -> Result<(), String> {
    let dir = cache_dir();
    if dir.exists() { std::fs::remove_dir_all(&dir).map_err(|e| format!("Failed to clear cache: {}", e))?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_etag_and_match() {
        assert_eq!(normalize_etag(r#"W/"41fc33d6baf5a137""#), "41fc33d6baf5a137");
        assert_eq!(normalize_etag(r#"w/"41fc33d6baf5a137""#), "41fc33d6baf5a137");
        assert_eq!(normalize_etag(r#""abc123""#), "abc123");
        // Legacy v0.1.0 malformed weak ETag (missing trailing quote)
        assert_eq!(normalize_etag(r#"W/"41fc33d6baf5a137"#), "41fc33d6baf5a137");
        assert_eq!(normalize_etag("  "), "");
        assert_eq!(normalize_etag(r#"W/"""#), "");

        assert!(etags_match(r#"W/"41fc33d6baf5a137""#, r#"W/"41fc33d6baf5a137"#));
        assert!(etags_match(r#""abc123""#, "abc123"));
        assert!(!etags_match(r#""abc123""#, r#""def456""#));
        assert!(!etags_match("", ""));
        assert!(!etags_match(r#"W/"""#, ""));
    }

    #[test]
    fn test_inplace_update_preserves_vanilla_backup_and_cleans_removed_files() {
        let base = std::env::temp_dir().join(format!(
            "lbi_test_inplace_{}_{}",
            std::process::id(),
            INSPECT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let data_dir = base.join("game").join("Data");
        let bkp_dir = base.join("backups");
        let strings_dir = data_dir.join("Strings");
        std::fs::create_dir_all(&strings_dir).unwrap();

        // Vanilla game files
        let ru_yaml = strings_dir.join("ru.yaml.dvpl");
        let extra = strings_dir.join("extra.txt");
        let added_v1 = strings_dir.join("added_v1.txt");
        let added_v2 = strings_dir.join("added_v2.txt");
        std::fs::write(&ru_yaml, "vanilla").unwrap();
        std::fs::write(&extra, "vanilla_extra").unwrap();

        // Simulate v1 install
        let mut backups: HashMap<String, String> = HashMap::new();
        for (rel, content) in [
            ("Strings/ru.yaml.dvpl", "l10n_v1"),
            ("Strings/extra.txt", "l10n_v1_extra"),
            ("Strings/added_v1.txt", "added_v1"),
        ] {
            let bkp_name = preserve_or_backup_file_in(&bkp_dir, &data_dir, rel, &backups).unwrap();
            backups.insert(rel.to_string(), bkp_name);
            std::fs::write(data_dir.join(rel), content).unwrap();
        }
        let old_l10n_files = vec![
            "Strings/ru.yaml.dvpl".to_string(),
            "Strings/extra.txt".to_string(),
            "Strings/added_v1.txt".to_string(),
        ];

        assert_eq!(backups.get("Strings/added_v1.txt").map(String::as_str), Some(""));
        let ru_bkp_name = backups.get("Strings/ru.yaml.dvpl").unwrap().clone();
        assert!(!ru_bkp_name.is_empty());
        assert_eq!(std::fs::read_to_string(bkp_dir.join(&ru_bkp_name)).unwrap(), "vanilla");

        // Simulate v2 in-place update: keep ru.yaml.dvpl, remove extra.txt & added_v1.txt, add added_v2.txt
        let new_l10n_set: HashSet<String> = [
            "Strings/ru.yaml.dvpl".to_string(),
            "Strings/added_v2.txt".to_string(),
        ]
        .into_iter()
        .collect();
        let keep_files: HashSet<String> = HashSet::new();

        cleanup_removed_files_in(&bkp_dir, &data_dir, &old_l10n_files, &new_l10n_set, &keep_files, &mut backups).unwrap();

        for (rel, content) in [
            ("Strings/ru.yaml.dvpl", "l10n_v2"),
            ("Strings/added_v2.txt", "added_v2"),
        ] {
            let bkp_name = preserve_or_backup_file_in(&bkp_dir, &data_dir, rel, &backups).unwrap();
            backups.insert(rel.to_string(), bkp_name);
            std::fs::write(data_dir.join(rel), content).unwrap();
        }

        // Removed vanilla-backed file restored and dropped from backups
        assert_eq!(std::fs::read_to_string(&extra).unwrap(), "vanilla_extra");
        assert!(!backups.contains_key("Strings/extra.txt"));
        // Removed added file deleted and dropped from backups
        assert!(!added_v1.exists());
        assert!(!backups.contains_key("Strings/added_v1.txt"));
        // Retained file's vanilla backup is preserved (NOT overwritten with l10n_v1)
        assert_eq!(backups.get("Strings/ru.yaml.dvpl").unwrap(), &ru_bkp_name);
        assert_eq!(std::fs::read_to_string(bkp_dir.join(&ru_bkp_name)).unwrap(), "vanilla");
        // Newly added v2 file has empty backup marker
        assert_eq!(backups.get("Strings/added_v2.txt").map(String::as_str), Some(""));

        // Simulate uninstall restoring all remaining backups
        for (rel, bkp_name) in &backups {
            restore_single_file_in(&bkp_dir, &data_dir, rel, bkp_name).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&ru_yaml).unwrap(), "vanilla");
        assert!(!added_v2.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_compare_game_version() {
        assert_eq!(compare_game_version("*", "26.12.1.19"), CompatibilityStatus::Compatible);
        assert_eq!(compare_game_version("26.12", "26.12.1.19"), CompatibilityStatus::Compatible);
        assert_eq!(compare_game_version("26.12.1.19", "26.12.1.19"), CompatibilityStatus::Compatible);
        assert_eq!(compare_game_version("26.13", "26.12.1.19"), CompatibilityStatus::UpdateGame);
        assert_eq!(compare_game_version("26.12.2", "26.12.1.19"), CompatibilityStatus::UpdateGame);
        assert_eq!(compare_game_version("26.11", "26.12.1.19"), CompatibilityStatus::WaitingAdaptation);
        assert_eq!(compare_game_version("26.12.0", "26.12.1.19"), CompatibilityStatus::WaitingAdaptation);
        assert_eq!(compare_game_version("", "26.12.1.19"), CompatibilityStatus::Unknown);
        assert_eq!(compare_game_version("26.12", ""), CompatibilityStatus::Unknown);
    }
}
