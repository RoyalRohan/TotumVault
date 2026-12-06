use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
#[cfg(not(target_os = "android"))]
use tauri::Manager;
use tauri::Emitter;
use tauri::State;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::network::policy::{NetworkPolicyService, NetworkStatus};
use crate::calendar::{
    ad_str_to_bs, bs_str_to_ad, format_dual_date, get_bs_month_days,
    DualDateResult, GregorianDate, NepaliDate,
};
use chrono::Datelike;

use crate::totp::generator::{generate_totp_code as calc_totp, validate_totp_secret};
use crate::vault::health::evaluate_vault_health;
use crate::vault::manager::SharedVaultManager;
use crate::clipboard::service::{ClipboardSessionStatus, SharedClipboardManager};
use crate::security::{apply_screen_protection, ScreenProtectionStatus};
use crate::reminders::service::DocumentReminderService;
use crate::vault::models::{
    DecryptedEntry, DocumentDetail, DocumentMetadata, DocumentReminderSettings, ImportCommitOptions,
    ImportPreview, ImportResultSummary, LoginFolder, PwGenConfig, SaveDocumentInput, SavePageInput,
    TotpResult, VaultHealthReport, VaultStatus,
};

use crate::vault::password_gen::generate_password_csprng;

fn ensure_unlocked_manager(manager: &mut crate::vault::manager::VaultManager) -> Result<(), String> {
    manager.check_auto_lock();
    if !manager.is_unlocked() {
        return Err("Vault is locked".to_string());
    }
    Ok(())
}

fn ensure_unlocked_or_uninitialized_manager(
    manager: &mut crate::vault::manager::VaultManager,
) -> Result<(), String> {
    manager.check_auto_lock();
    if manager.is_initialized() && !manager.is_unlocked() {
        return Err("Vault is locked".to_string());
    }
    Ok(())
}

fn ensure_unlocked(state: &State<'_, SharedVaultManager>) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    ensure_unlocked_manager(&mut manager)
}

fn ensure_unlocked_or_uninitialized(state: &State<'_, SharedVaultManager>) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    ensure_unlocked_or_uninitialized_manager(&mut manager)
}

#[tauri::command]
pub fn get_vault_status(state: State<'_, SharedVaultManager>) -> Result<VaultStatus, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.check_auto_lock();

    let entry_count = if manager.is_unlocked() {
        manager.get_entries().map(|e| e.len()).unwrap_or(0)
    } else {
        0
    };

    Ok(VaultStatus {
        exists: manager.is_initialized(),
        unlocked: manager.is_unlocked(),
        auto_lock_minutes: manager.auto_lock_minutes(),
        entry_count,
    })
}

#[tauri::command]
pub fn create_vault(
    state: State<'_, SharedVaultManager>,
    mut master_password: String,
) -> Result<VaultStatus, String> {
    let res = (|| {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.create_vault(&master_password)?;

        Ok(VaultStatus {
            exists: true,
            unlocked: true,
            auto_lock_minutes: manager.auto_lock_minutes(),
            entry_count: 0,
        })
    })();
    master_password.zeroize();
    res
}

#[tauri::command]
pub fn unlock_vault(
    state: State<'_, SharedVaultManager>,
    mut master_password: String,
) -> Result<bool, String> {
    let res = (|| {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.unlock_vault(&master_password)
    })();
    master_password.zeroize();
    res
}

#[tauri::command]
pub fn lock_vault(
    _app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    clipboard_mgr: State<'_, SharedClipboardManager>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.lock_vault();
    let _ = clipboard_mgr.clear_on_lock();
    Ok(())
}

#[tauri::command]
pub fn set_auto_lock_timer(state: State<'_, SharedVaultManager>, minutes: u32) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    ensure_unlocked_manager(&mut manager)?;
    manager.set_auto_lock_minutes(minutes);
    Ok(())
}

#[tauri::command]
pub fn touch_user_activity(state: State<'_, SharedVaultManager>) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.touch_activity();
    Ok(())
}

#[tauri::command]
pub fn get_entries(state: State<'_, SharedVaultManager>) -> Result<Vec<DecryptedEntry>, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.get_entries()
}

#[tauri::command]
pub fn save_entry(
    state: State<'_, SharedVaultManager>,
    entry: DecryptedEntry,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.save_entry(entry)
}

#[tauri::command]
pub fn delete_entry(state: State<'_, SharedVaultManager>, id: String) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.delete_entry(&id)
}

#[tauri::command]
pub fn generate_password(config: PwGenConfig) -> Result<String, String> {
    generate_password_csprng(&config)
}

#[tauri::command]
pub fn generate_totp_code(
    mut secret: String,
    digits: Option<u32>,
    period: Option<u64>,
) -> Result<TotpResult, String> {
    let res = if secret.trim().is_empty() {
        Err("Secret is empty".to_string())
    } else {
        calc_totp(&secret, digits, period)
            .map(|(code, time_remaining)| TotpResult { code, time_remaining })
    };
    secret.zeroize();
    res
}

#[tauri::command]
pub fn validate_totp(mut secret: String) -> Result<bool, String> {
    let res = if secret.trim().is_empty() {
        Ok(false)
    } else {
        validate_totp_secret(&secret)
    };
    secret.zeroize();
    res
}

#[tauri::command]
pub fn get_vault_health(state: State<'_, SharedVaultManager>) -> Result<VaultHealthReport, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    let entries = manager.get_entries()?;
    Ok(evaluate_vault_health(&entries))
}

fn write_bytes_to_destination(app: &tauri::AppHandle, path: &str, data: &[u8]) -> Result<(), String> {
    if path.starts_with("content://") {
        #[cfg(target_os = "android")]
        {
            use std::io::Write;
            use std::str::FromStr;
            use tauri_plugin_fs::{FilePath, FsExt, OpenOptions};

            let mut opts = OpenOptions::new();
            opts.write(true).truncate(true).create(true);

            let target = FilePath::from_str(path)
                .map_err(|e| format!("Failed to parse destination URI: {}", e))?;

            let mut file = app
                .fs()
                .open(target, opts)
                .map_err(|e| format!("Failed to open destination URI: {}", e))?;
            file.write_all(data)
                .map_err(|e| format!("Failed to write data: {}", e))?;
            file.flush()
                .map_err(|e| format!("Failed to flush data: {}", e))?;
            return Ok(());
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = app;
            return Err("Content URIs are only supported on Android".to_string());
        }
    }

    let p = std::path::Path::new(path);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    fs::write(p, data).map_err(|e| format!("Failed to write file to disk ({}): {}", path, e))
}

fn write_to_destination(app: &tauri::AppHandle, path: &str, data: &str) -> Result<(), String> {
    write_bytes_to_destination(app, path, data.as_bytes())
}

fn read_from_source(app: &tauri::AppHandle, src: &str) -> Result<String, String> {
    if src.trim().starts_with('{') || src.contains('\n') || src.starts_with("title") || src.starts_with("Title") {
        return Ok(src.to_string());
    }

    if src.starts_with("content://") {
        #[cfg(target_os = "android")]
        {
            use std::io::Read;
            use std::str::FromStr;
            use tauri_plugin_fs::{FilePath, FsExt, OpenOptions};

            let mut opts = OpenOptions::new();
            opts.read(true);

            let source = FilePath::from_str(src)
                .map_err(|e| format!("Failed to parse source URI: {}", e))?;

            let mut file = app
                .fs()
                .open(source, opts)
                .map_err(|e| format!("Failed to open source URI: {}", e))?;
            let mut buf = String::new();
            file.read_to_string(&mut buf)
                .map_err(|e| format!("Failed to read source URI: {}", e))?;
            return Ok(buf);
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = app;
            return Err("Content URIs are only supported on Android".to_string());
        }
    }

    fs::read_to_string(src).map_err(|e| format!("Failed to read file from {}: {}", src, e))
}

#[derive(serde::Serialize)]
pub struct BinarySourceFileData {
    pub file_name: String,
    pub file_size: usize,
    pub data_b64: String,
}

const MAX_BINARY_SOURCE_BYTES: usize = 50 * 1024 * 1024;

fn read_capped_binary_stream(
    reader: &mut impl Read,
    max_bytes: usize,
    file_name: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read \"{}\": {}", file_name, e))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "\"{}\" exceeds the maximum supported file size of 50 MB.",
            file_name
        ));
    }
    Ok(buf)
}

fn read_binary_from_source(app: &tauri::AppHandle, src: &str) -> Result<BinarySourceFileData, String> {
    if src.starts_with("content://") {
        #[cfg(target_os = "android")]
        {
            use std::str::FromStr;
            use tauri_plugin_fs::{FilePath, FsExt, OpenOptions};

            let fallback_name = src
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("document")
                .to_string();

            let mut opts = OpenOptions::new();
            opts.read(true);

            let source = FilePath::from_str(src)
                .map_err(|e| format!("Failed to parse source URI: {}", e))?;

            let mut file = app
                .fs()
                .open(source, opts)
                .map_err(|e| format!("Failed to open source URI: {}", e))?;

            let mut bytes = read_capped_binary_stream(&mut file, MAX_BINARY_SOURCE_BYTES, &fallback_name)?;
            let file_size = bytes.len();
            let data_b64 = BASE64.encode(&bytes);
            bytes.zeroize();
            return Ok(BinarySourceFileData {
                file_name: fallback_name,
                file_size,
                data_b64,
            });
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = app;
            return Err("Content URIs are only supported on Android".to_string());
        }
    }

    let p = Path::new(src);
    let meta = fs::metadata(p).map_err(|e| format!("Failed to inspect file \"{}\": {}", src, e))?;
    if !meta.is_file() {
        return Err("Folders cannot be uploaded directly. Please select or drop files.".to_string());
    }
    let file_name = p
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("document")
        .to_string();

    if meta.len() > MAX_BINARY_SOURCE_BYTES as u64 {
        return Err(format!(
            "\"{}\" exceeds the maximum supported file size of 50 MB.",
            file_name
        ));
    }

    let mut file = fs::File::open(p)
        .map_err(|e| format!("Failed to open file \"{}\": {}", file_name, e))?;
    let mut bytes = read_capped_binary_stream(&mut file, MAX_BINARY_SOURCE_BYTES, &file_name)?;
    let file_size = bytes.len();
    let data_b64 = BASE64.encode(&bytes);
    bytes.zeroize();

    Ok(BinarySourceFileData {
        file_name,
        file_size,
        data_b64,
    })
}

#[tauri::command]
pub fn read_source_file(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    path: String,
) -> Result<String, String> {
    ensure_unlocked_or_uninitialized(&state)?;
    read_from_source(&app, &path)
}

#[tauri::command]
pub fn read_binary_source_file(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    path: String,
) -> Result<BinarySourceFileData, String> {
    ensure_unlocked(&state)?;
    read_binary_from_source(&app, &path)
}

fn resolve_save_path(app: &tauri::AppHandle, custom_path: Option<&str>, ext: &str) -> Result<String, String> {
    if let Some(p) = custom_path {
        let p = p.trim();
        if !p.is_empty() {
            if p.starts_with("content://") {
                return Ok(p.to_string());
            }
            let path = std::path::Path::new(p);
            if path.is_absolute() {
                return Ok(p.to_string());
            }
        }
    }

    #[cfg(target_os = "android")]
    {
        let _ = (app, ext);
        return Err("Please choose a location to save your backup using the system file picker.".to_string());
    }

    #[cfg(not(target_os = "android"))]
    {
        let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let filename = format!("totumvault_backup_{}.{}", date, ext);

        // Try Tauri download_dir()
        if let Ok(dl) = app.path().download_dir() {
            return Ok(dl.join(&filename).to_string_lossy().to_string());
        }

        // Try Tauri document_dir()
        if let Ok(doc) = app.path().document_dir() {
            return Ok(doc.join(&filename).to_string_lossy().to_string());
        }

        // Try home directory Downloads
        if let Ok(home) = app.path().home_dir() {
            let downloads = home.join("Downloads");
            if downloads.exists() {
                return Ok(downloads.join(&filename).to_string_lossy().to_string());
            }
            return Ok(home.join(&filename).to_string_lossy().to_string());
        }

        Err("Could not automatically determine downloads directory. Please specify a file path.".to_string())
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub struct ExportResult {
    pub path: String,
    pub content: String,
}

#[tauri::command]
pub fn export_vault_backup_string(
    state: State<'_, SharedVaultManager>,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.export_backup_string()
}

#[tauri::command]
pub fn export_vault_backup(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    dest_path: Option<String>,
) -> Result<ExportResult, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    let json_str = manager.export_backup_string()?;

    let target_path = resolve_save_path(&app, dest_path.as_deref(), "tvault")?;
    write_to_destination(&app, &target_path, &json_str)?;

    Ok(ExportResult {
        path: target_path,
        content: json_str,
    })
}

#[tauri::command]
pub fn import_vault_backup(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    src_path: String,
    mut master_password: String,
) -> Result<(), String> {
    let res = (|| {
        ensure_unlocked_or_uninitialized(&state)?;
        let mut content = read_from_source(&app, &src_path)?;
        let import_res = {
            let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
            manager.import_backup(&content, &master_password)
        };
        content.zeroize();
        import_res
    })();
    master_password.zeroize();
    res
}

#[tauri::command]
pub fn analyze_import(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    src_path: String,
    mut master_password: Option<String>,
) -> Result<ImportPreview, String> {
    let res = (|| {
        ensure_unlocked(&state)?;
        let mut content = read_from_source(&app, &src_path)?;
        let analyze_res = {
            let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
            manager.analyze_import(&content, master_password.as_deref())
        };
        content.zeroize();
        analyze_res
    })();
    if let Some(ref mut pw) = master_password {
        pw.zeroize();
    }
    res
}

#[tauri::command]
pub fn commit_import(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    mut options: ImportCommitOptions,
) -> Result<ImportResultSummary, String> {
    if let Err(e) = ensure_unlocked(&state) {
        options.src_path.zeroize();
        if let Some(ref mut pw) = options.master_password {
            pw.zeroize();
        }
        return Err(e);
    }
    let content = match read_from_source(&app, &options.src_path) {
        Ok(c) => c,
        Err(e) => {
            options.src_path.zeroize();
            if let Some(ref mut pw) = options.master_password {
                pw.zeroize();
            }
            return Err(e);
        }
    };
    options.src_path.zeroize();
    options.src_path = content;
    let mut manager = match state.lock() {
        Ok(m) => m,
        Err(_) => {
            options.src_path.zeroize();
            if let Some(ref mut pw) = options.master_password {
                pw.zeroize();
            }
            return Err("Failed to acquire vault lock".to_string());
        }
    };
    manager.commit_import(options)
}

#[tauri::command]
pub fn list_documents(
    state: State<'_, SharedVaultManager>,
) -> Result<Vec<DocumentMetadata>, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.list_documents()
}

#[tauri::command]
pub fn get_document(
    state: State<'_, SharedVaultManager>,
    id: String,
) -> Result<DocumentDetail, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.get_document(&id)
}

#[tauri::command]
pub fn get_document_page_data(
    state: State<'_, SharedVaultManager>,
    page_id: String,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.get_document_page_data(&page_id)
}

#[tauri::command]
pub fn export_document_page(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    page_id: String,
    dest_path: String,
) -> Result<(), String> {
    let (_mime, mut raw_bytes) = {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.get_document_page_raw(&page_id)?
    };
    let res = write_bytes_to_destination(&app, &dest_path, &raw_bytes);
    raw_bytes.zeroize();
    res
}

#[tauri::command]
pub fn save_document(
    state: State<'_, SharedVaultManager>,
    document: SaveDocumentInput,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.save_document(document)
}

#[tauri::command]
pub fn add_document_page(
    state: State<'_, SharedVaultManager>,
    document_id: String,
    page: SavePageInput,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.add_document_page(&document_id, page)
}

#[tauri::command]
pub fn delete_document(
    state: State<'_, SharedVaultManager>,
    id: String,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.delete_document(&id)
}

#[tauri::command]
pub fn delete_document_page(
    state: State<'_, SharedVaultManager>,
    page_id: String,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.delete_document_page(&page_id)
}

#[tauri::command]
pub fn reorder_document_pages(
    state: State<'_, SharedVaultManager>,
    document_id: String,
    page_ids: Vec<String>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.reorder_document_pages(&document_id, page_ids)
}

#[tauri::command]
pub fn toggle_document_favorite(
    state: State<'_, SharedVaultManager>,
    id: String,
) -> Result<bool, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.toggle_document_favorite(&id)
}

#[tauri::command]
pub fn get_document_reminder_settings(
    service: State<'_, Arc<DocumentReminderService>>,
) -> Result<DocumentReminderSettings, String> {
    service.get_settings()
}

#[tauri::command]
pub fn set_document_reminder_settings(
    state: State<'_, SharedVaultManager>,
    service: State<'_, Arc<DocumentReminderService>>,
    enabled: bool,
) -> Result<(), String> {
    ensure_unlocked(&state)?;
    service.set_globally_enabled(enabled)
}

#[tauri::command]
pub fn sync_document_reminders(
    state: State<'_, SharedVaultManager>,
    service: State<'_, Arc<DocumentReminderService>>,
) -> Result<usize, String> {
    ensure_unlocked(&state)?;
    service.check_and_deliver_reminders()
}

#[tauri::command]
pub fn test_document_reminder(
    state: State<'_, SharedVaultManager>,
    service: State<'_, Arc<DocumentReminderService>>,
    document_id: String,
) -> Result<String, String> {
    ensure_unlocked(&state)?;
    service.test_document_reminder(&document_id)
}

#[tauri::command]
pub fn schedule_test_document_reminder(
    state: State<'_, SharedVaultManager>,
    service: State<'_, Arc<DocumentReminderService>>,
    delay_secs: u64,
) -> Result<String, String> {
    ensure_unlocked(&state)?;
    service.schedule_test_timer(delay_secs)?;
    Ok(format!("Test reminder scheduled for {} seconds in the future.", delay_secs))
}


#[tauri::command]
pub fn change_master_password(
    state: State<'_, SharedVaultManager>,
    mut old_password: String,
    mut new_password: String,
) -> Result<(), String> {
    let res = (|| {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.change_master_password(&old_password, &new_password)
    })();
    old_password.zeroize();
    new_password.zeroize();
    res
}

fn format_entries_as_csv(entries: &[DecryptedEntry]) -> String {
    let mut csv_out = String::from("title,username,email,password,url,category,notes,totp_secret\r\n");
    for e in entries {
        let title = escape_csv(&e.title);
        let user = escape_csv(&e.username);
        let email = escape_csv(&e.email);
        let pass = escape_csv(&e.password);
        let url = escape_csv(&e.url);
        let cat = escape_csv(&e.category);
        let notes = escape_csv(&e.notes);
        let totp = escape_csv(e.totp_secret.as_deref().unwrap_or(""));

        csv_out.push_str(&format!(
            "{},{},{},{},{},{},{},{}\r\n",
            title, user, email, pass, url, cat, notes, totp
        ));
    }
    csv_out
}

#[tauri::command]
pub fn export_plaintext_csv_string(
    state: State<'_, SharedVaultManager>,
) -> Result<String, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    let entries = manager.get_entries()?;
    Ok(format_entries_as_csv(&entries))
}

#[tauri::command]
pub fn export_plaintext_csv(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    dest_path: Option<String>,
) -> Result<ExportResult, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    let entries = manager.get_entries()?;
    let csv_out = format_entries_as_csv(&entries);

    let target_path = resolve_save_path(&app, dest_path.as_deref(), "csv")?;
    write_to_destination(&app, &target_path, &csv_out)?;

    Ok(ExportResult {
        path: target_path,
        content: csv_out,
    })
}

fn is_csv_formula_trigger(val: &str) -> bool {
    if let Some(raw_first) = val.chars().next() {
        if matches!(raw_first, '\t' | '\r' | '\n') {
            return true;
        }
    }
    if let Some(trimmed_first) = val.trim_start().chars().next() {
        if matches!(trimmed_first, '=' | '+' | '-' | '@' | '|') {
            return true;
        }
    }
    false
}

fn escape_csv(val: &str) -> String {
    let mut sanitized = val.to_string();
    // Neutralize formula injection in spreadsheet software (Excel, LibreOffice),
    // including leading-whitespace or pipe-delimited command triggers.
    if is_csv_formula_trigger(&sanitized) {
        sanitized = format!("'{}", sanitized);
    }

    if sanitized.contains(',')
        || sanitized.contains('"')
        || sanitized.contains('\n')
        || sanitized.contains('\r')
        || sanitized.starts_with('\'')
    {
        format!("\"{}\"", sanitized.replace('"', "\"\""))
    } else {
        sanitized
    }
}

fn clean_csv_field(val: &str) -> String {
    let trimmed = val.trim();
    if let Some(stripped) = trimmed.strip_prefix('\'') {
        if is_csv_formula_trigger(stripped) {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

fn parse_rfc4180_csv(input: &str) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut current_record = Vec::new();
    let mut current_field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next(); // consume escaped quote
                    current_field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current_field.push(c);
            }
        } else {
            match c {
                '"' => {
                    in_quotes = true;
                }
                ',' => {
                    current_record.push(std::mem::take(&mut current_field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    current_record.push(std::mem::take(&mut current_field));
                    if !current_record.iter().all(|f| f.trim().is_empty()) {
                        records.push(std::mem::take(&mut current_record));
                    } else {
                        current_record.clear();
                    }
                }
                '\n' => {
                    current_record.push(std::mem::take(&mut current_field));
                    if !current_record.iter().all(|f| f.trim().is_empty()) {
                        records.push(std::mem::take(&mut current_record));
                    } else {
                        current_record.clear();
                    }
                }
                _ => {
                    current_field.push(c);
                }
            }
        }
    }

    if !current_field.is_empty() || !current_record.is_empty() {
        current_record.push(current_field);
        if !current_record.iter().all(|f| f.trim().is_empty()) {
            records.push(current_record);
        }
    }

    records
}

#[tauri::command]
pub fn import_plaintext_csv(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    src_path: String,
) -> Result<usize, String> {
    ensure_unlocked(&state)?;
    let mut content = read_from_source(&app, &src_path)?;

    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    ensure_unlocked_manager(&mut manager)?;

    let records = parse_rfc4180_csv(&content);
    content.zeroize();
    if records.is_empty() {
        return Ok(0);
    }

    let mut count = 0;
    let mut title_idx = 0;
    let mut user_idx = 1;
    let mut email_idx = 2;
    let mut pass_idx = 3;
    let mut url_idx = 4;
    let mut cat_idx = 5;
    let mut notes_idx = 6;
    let mut totp_idx = 7;
    let mut start_row = 0;

    // Check if first row is header
    if let Some(first_row) = records.first() {
        let is_header = first_row.iter().any(|h| {
            let lh = h.trim().to_lowercase();
            lh == "title" || lh == "password" || lh == "username"
        });

        if is_header {
            start_row = 1;
            for (idx, col) in first_row.iter().enumerate() {
                let name = col.trim().to_lowercase();
                match name.as_str() {
                    "title" => title_idx = idx,
                    "username" | "user" | "login" => user_idx = idx,
                    "email" => email_idx = idx,
                    "password" | "pass" => pass_idx = idx,
                    "url" | "website" => url_idx = idx,
                    "category" => cat_idx = idx,
                    "notes" | "note" => notes_idx = idx,
                    "totp_secret" | "totp" | "otp" => totp_idx = idx,
                    _ => {}
                }
            }
        }
    }

    for row in records.into_iter().skip(start_row) {
        if row.is_empty() {
            continue;
        }

        let title = row.get(title_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        let pass = row.get(pass_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        if title.is_empty() && pass.is_empty() {
            continue;
        }

        let user = row.get(user_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        let email = row.get(email_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        let url = row.get(url_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        let mut category = row.get(cat_idx).map(|s| clean_csv_field(s)).unwrap_or_else(|| "logins".to_string());
        if category.is_empty() {
            category = "logins".to_string();
        }
        let notes = row.get(notes_idx).map(|s| clean_csv_field(s)).unwrap_or_default();
        let totp_secret = row.get(totp_idx).map(|s| clean_csv_field(s)).filter(|s| !s.is_empty());

        let entry = DecryptedEntry {
            id: Uuid::new_v4().to_string(),
            title: if title.is_empty() { "Imported Credential".to_string() } else { title },
            username: user,
            email,
            password: pass,
            url,
            category,
            notes,
            favorite: false,
            tags: vec![],
            custom_fields: vec![],
            totp_secret,
            totp_issuer: None,
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            last_used_at: None,
            ..Default::default()
        };

        if manager.save_entry(entry).is_ok() {
            count += 1;
        }
    }

    Ok(count)
}

#[derive(serde::Serialize)]
pub struct AppVersionInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub bundle_type: Option<String>,
}

fn detect_bundle_type_label() -> Option<String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri::utils::config::BundleType;
        if let Some(bt) = tauri::utils::platform::bundle_type() {
            let label = match bt {
                BundleType::Rpm => "rpm",
                BundleType::Deb => {
                    #[cfg(target_os = "linux")]
                    {
                        if Path::new("/etc/arch-release").exists() && !Path::new("/usr/bin/dpkg").exists() {
                            "pacman"
                        } else {
                            "deb"
                        }
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        "deb"
                    }
                }
                BundleType::AppImage => "appimage",
                BundleType::Nsis => "nsis",
                BundleType::Msi => "msi",
                BundleType::App | BundleType::Dmg => "app",
            };
            return Some(label.to_string());
        }
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("APPIMAGE").is_some() {
                return Some("appimage".to_string());
            }
        }
        None
    }
    #[cfg(target_os = "android")]
    {
        Some("apk".to_string())
    }
    #[cfg(target_os = "ios")]
    {
        Some("ipa".to_string())
    }
}

#[tauri::command]
pub fn get_app_version() -> AppVersionInfo {
    AppVersionInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        bundle_type: detect_bundle_type_label(),
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "event", content = "data")]
pub enum DesktopUpdateProgressEvent {
    #[serde(rename_all = "camelCase")]
    Started {
        content_length: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Progress {
        chunk_length: usize,
    },
    Finished,
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxPkgFormat {
    Rpm,
    Deb,
}

#[cfg(target_os = "linux")]
pub(crate) fn verify_linux_package_magic(bytes: &[u8], format: LinuxPkgFormat) -> Result<(), String> {
    match format {
        LinuxPkgFormat::Rpm => {
            // Standard RPM lead magic: 0xED 0xAB 0xEE 0xDB (minimum 96-byte lead header)
            if bytes.len() < 96 || bytes[0..4] != [0xed, 0xab, 0xee, 0xdb] {
                return Err("Downloaded update archive is not a valid RPM package.".to_string());
            }
            Ok(())
        }
        LinuxPkgFormat::Deb => {
            if bytes.len() < 64 || !bytes.starts_with(b"!<arch>\n") {
                return Err("Downloaded update archive is not a valid Debian (.deb) package.".to_string());
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PkexecOutcome {
    Installed,
    CancelledByUser,
    AgentUnavailable,
    CommandFailed(String),
}

#[cfg(target_os = "linux")]
pub(crate) fn classify_pkexec_exit(exit_code: Option<i32>, stderr: &str, stdout: &str) -> PkexecOutcome {
    match exit_code {
        Some(0) => PkexecOutcome::Installed,
        Some(126) => PkexecOutcome::CancelledByUser,
        Some(127) => {
            let combined = format!("{} {}", stderr, stdout).to_lowercase();
            if combined.contains("no authentication agent")
                || combined.contains("agent was not")
                || combined.contains("error getting authority")
                || combined.trim().is_empty()
            {
                PkexecOutcome::AgentUnavailable
            } else {
                PkexecOutcome::CommandFailed(
                    "Administrator authentication failed or was not authorized.".to_string(),
                )
            }
        }
        _ => {
            let detail = stderr.trim();
            let fallback = stdout.trim();
            let msg = if !detail.is_empty() {
                detail.to_string()
            } else if !fallback.is_empty() {
                fallback.to_string()
            } else {
                format!(
                    "Package installer exited with code {}",
                    exit_code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string())
                )
            };
            PkexecOutcome::CommandFailed(msg)
        }
    }
}

#[cfg(target_os = "linux")]
struct TempUpdatePackageGuard {
    dir: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for TempUpdatePackageGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
fn stage_verified_linux_package(
    bytes: &[u8],
    ext: &str,
) -> Result<(TempUpdatePackageGuard, std::path::PathBuf), String> {
    use std::os::unix::fs::PermissionsExt;

    let candidates = [
        std::env::temp_dir(),
        std::path::PathBuf::from("/var/tmp"),
    ];

    for base in candidates {
        if !base.exists() {
            continue;
        }
        let dir = base.join(format!("totumvault_update_{}", Uuid::new_v4()));
        if fs::create_dir_all(&dir).is_err() {
            continue;
        }
        // 0o755 on directory + 0o644 on verified package so root/rpm/dpkg under SELinux can read cleanly
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o755));
        let pkg_path = dir.join(format!("totumvault-update.{}", ext));
        if fs::write(&pkg_path, bytes).is_ok() {
            let _ = fs::set_permissions(&pkg_path, fs::Permissions::from_mode(0o644));
            return Ok((TempUpdatePackageGuard { dir }, pkg_path));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    Err("Unable to create temporary staging directory for update package.".to_string())
}

#[cfg(target_os = "linux")]
fn prompt_graphical_sudo_password() -> Result<String, String> {
    use std::process::Command;

    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_lowercase();
    let prefer_kde = desktop.contains("kde") || desktop.contains("plasma");

    let try_kdialog = || -> Option<Result<String, String>> {
        let out = Command::new("kdialog")
            .args([
                "--title",
                "TotumVault Update",
                "--password",
                "Enter your administrator password to install the TotumVault update:",
            ])
            .output()
            .ok()?;
        if out.status.success() {
            Some(Ok(String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(&['\r', '\n'][..])
                .to_string()))
        } else {
            Some(Err("Update cancelled: authentication dialog was dismissed.".to_string()))
        }
    };

    let try_zenity = || -> Option<Result<String, String>> {
        let out = Command::new("zenity")
            .args([
                "--password",
                "--title=TotumVault Update",
                "--text=Enter your administrator password to install the TotumVault update:",
            ])
            .output()
            .ok()?;
        if out.status.success() {
            Some(Ok(String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(&['\r', '\n'][..])
                .to_string()))
        } else {
            Some(Err("Update cancelled: authentication dialog was dismissed.".to_string()))
        }
    };

    if prefer_kde {
        if let Some(res) = try_kdialog() {
            return res;
        }
        if let Some(res) = try_zenity() {
            return res;
        }
    } else {
        if let Some(res) = try_zenity() {
            return res;
        }
        if let Some(res) = try_kdialog() {
            return res;
        }
    }

    Err("No graphical Polkit authentication agent (or kdialog/zenity) is available to authorize package installation. Please download and install the package manually.".to_string())
}

#[cfg(target_os = "linux")]
fn install_staged_linux_package(pkg_path: &Path, format: LinuxPkgFormat) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // Note: `bytes` have ALREADY been cryptographically verified against TotumVault's
    // Ed25519 Minisign public key (`tauri.conf.json` -> `plugins.updater.pubkey`).
    // On Fedora 43+/45+ (RPM 6.x), `%{_pkgverify_level}` defaults to `all`, which rejects
    // `rpm -U` unless `--nosignature` is passed or an RPM GPG key was pre-imported into `/var/lib/rpm`.
    // Passing `--nosignature` keeps RPM SHA-256 header/payload digest checks enabled while
    // relying on Tauri's verified Ed25519 signature for authenticity.
    let (cmd_bin, cmd_args): (&str, Vec<&str>) = match format {
        LinuxPkgFormat::Rpm => ("rpm", vec!["-U", "--nosignature", "--replacepkgs"]),
        LinuxPkgFormat::Deb => ("dpkg", vec!["-i"]),
    };

    let pkexec_res = Command::new("pkexec")
        .arg("--disable-internal-agent")
        .arg(cmd_bin)
        .args(&cmd_args)
        .arg(pkg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    match pkexec_res {
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            match classify_pkexec_exit(output.status.code(), &stderr, &stdout) {
                PkexecOutcome::Installed => return Ok(()),
                PkexecOutcome::CancelledByUser => {
                    return Err("Update cancelled: authentication dialog was dismissed.".to_string());
                }
                PkexecOutcome::CommandFailed(msg) => {
                    return Err(format!("Failed to install update package: {}", msg));
                }
                PkexecOutcome::AgentUnavailable => {
                    // Fall through to single graphical sudo prompt when no Polkit agent is running
                }
            }
        }
        Err(_) => {
            // `pkexec` not installed; fall through to graphical sudo prompt
        }
    }

    let mut password = prompt_graphical_sudo_password()?;
    let sudo_res = (|| -> Result<(), String> {
        let mut child = Command::new("sudo")
            .args(["-S", "-k", "-p", ""])
            .arg(cmd_bin)
            .args(&cmd_args)
            .arg(pkg_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to invoke sudo for update installation: {}", e))?;

        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "{}", password);
        }

        let out = child
            .wait_with_output()
            .map_err(|e| format!("Failed waiting for package installer: {}", e))?;

        if out.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if stderr.to_lowercase().contains("incorrect password")
                || stderr.to_lowercase().contains("sorry, try again")
            {
                Err("Administrator password was incorrect. Please try again.".to_string())
            } else if !stderr.is_empty() {
                Err(format!("Failed to install update package: {}", stderr))
            } else {
                Err("Failed to install update package via sudo.".to_string())
            }
        }
    })();
    password.zeroize();
    sudo_res
}

#[tauri::command]
pub async fn install_desktop_update(
    #[cfg(not(any(target_os = "android", target_os = "ios")))] webview: tauri::Webview,
    #[cfg(not(any(target_os = "android", target_os = "ios")))] rid: tauri::ResourceId,
    #[cfg(not(any(target_os = "android", target_os = "ios")))] on_event: tauri::ipc::Channel<DesktopUpdateProgressEvent>,
    policy: State<'_, Arc<NetworkPolicyService>>,
) -> Result<(), String> {
    let _net_guard = policy
        .require_network_access("updater:download")
        .map_err(|e| e.to_string())?;

    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        Err("Desktop updater is not supported on mobile platforms.".to_string())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let update = {
            let res = webview
                .resources_table()
                .get::<tauri_plugin_updater::Update>(rid)
                .map_err(|e| format!("Updater session expired or invalid: {}", e))?;
            (*res).clone()
        };

        #[cfg(target_os = "linux")]
        {
            use tauri::utils::config::BundleType;
            let linux_pkg_format = match tauri::utils::platform::bundle_type() {
                Some(BundleType::Rpm) => Some(LinuxPkgFormat::Rpm),
                Some(BundleType::Deb) => {
                    if Path::new("/etc/arch-release").exists() && !Path::new("/usr/bin/dpkg").exists() {
                        return Err("Arch Linux installation detected: please click 'Download Package Manually' to upgrade with pacman -U.".to_string());
                    }
                    Some(LinuxPkgFormat::Deb)
                }
                _ => None,
            };

            if let Some(pkg_format) = linux_pkg_format {
                let mut first_chunk = true;
                let verified_bytes = update
                    .download(
                        |chunk_length, content_length| {
                            if first_chunk {
                                first_chunk = false;
                                let _ = on_event.send(DesktopUpdateProgressEvent::Started { content_length });
                            }
                            let _ = on_event.send(DesktopUpdateProgressEvent::Progress { chunk_length });
                        },
                        || {
                            let _ = on_event.send(DesktopUpdateProgressEvent::Finished);
                        },
                    )
                    .await
                    .map_err(|e| format!("Update download or signature verification failed: {}", e))?;

                verify_linux_package_magic(&verified_bytes, pkg_format)?;

                let ext = match pkg_format {
                    LinuxPkgFormat::Rpm => "rpm",
                    LinuxPkgFormat::Deb => "deb",
                };

                return tauri::async_runtime::spawn_blocking(move || {
                    let (_guard, pkg_path) = stage_verified_linux_package(&verified_bytes, ext)?;
                    install_staged_linux_package(&pkg_path, pkg_format)
                })
                .await
                .map_err(|e| format!("Installer task error: {}", e))?;
            }
        }

        let mut first_chunk = true;
        update
            .download_and_install(
                |chunk_length, content_length| {
                    if first_chunk {
                        first_chunk = false;
                        let _ = on_event.send(DesktopUpdateProgressEvent::Started { content_length });
                    }
                    let _ = on_event.send(DesktopUpdateProgressEvent::Progress { chunk_length });
                },
                || {
                    let _ = on_event.send(DesktopUpdateProgressEvent::Finished);
                },
            )
            .await
            .map_err(|e| format!("Update installation failed: {}", e))
    }
}

#[tauri::command]
pub fn get_login_folders(state: State<'_, SharedVaultManager>) -> Result<Vec<LoginFolder>, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.get_login_folders()
}

#[tauri::command]
pub fn create_login_folder(
    state: State<'_, SharedVaultManager>,
    name: String,
    parent_id: Option<String>,
) -> Result<LoginFolder, String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.create_login_folder(&name, parent_id)
}

#[tauri::command]
pub fn rename_login_folder(
    state: State<'_, SharedVaultManager>,
    id: String,
    name: String,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.rename_login_folder(&id, &name)
}

#[tauri::command]
pub fn delete_login_folder(
    state: State<'_, SharedVaultManager>,
    id: String,
    delete_contents: bool,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.delete_login_folder(&id, delete_contents)
}

#[tauri::command]
pub fn move_entry_to_folder(
    state: State<'_, SharedVaultManager>,
    entry_id: String,
    folder_id: Option<String>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.move_entry_to_folder(&entry_id, folder_id)
}

#[tauri::command]
pub fn move_login_folder(
    state: State<'_, SharedVaultManager>,
    folder_id: String,
    new_parent_id: Option<String>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.move_login_folder(&folder_id, new_parent_id)
}

#[tauri::command]
pub fn reorder_login_folders(
    state: State<'_, SharedVaultManager>,
    ordered_ids: Vec<String>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.reorder_login_folders(ordered_ids)
}

#[tauri::command]
pub fn reorder_login_entries(
    state: State<'_, SharedVaultManager>,
    ordered_ids: Vec<String>,
) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.reorder_login_entries(ordered_ids)
}

#[tauri::command]
pub fn setup_biometric_unlock(
    state: State<'_, SharedVaultManager>,
    mut master_password: String,
) -> Result<String, String> {
    let res = (|| {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.setup_biometric_unlock(&master_password)
    })();
    master_password.zeroize();
    res
}

#[tauri::command]
pub fn unlock_vault_biometric(
    state: State<'_, SharedVaultManager>,
    mut biometric_token: String,
) -> Result<bool, String> {
    let res = (|| {
        let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
        manager.unlock_vault_biometric(&biometric_token)
    })();
    biometric_token.zeroize();
    res
}

#[tauri::command]
pub fn disable_biometric_unlock(state: State<'_, SharedVaultManager>) -> Result<(), String> {
    let mut manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    manager.disable_biometric_unlock()
}

#[tauri::command]
pub fn is_biometric_enabled(state: State<'_, SharedVaultManager>) -> Result<bool, String> {
    let manager = state.lock().map_err(|_| "Failed to acquire vault lock")?;
    Ok(manager.is_biometric_enabled())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BiometricCapability {
    pub supported: bool,
    pub platform: String,
    pub description: String,
}

#[tauri::command]
pub fn check_biometric_capability() -> Result<BiometricCapability, String> {
    #[cfg(target_os = "android")]
    {
        Ok(BiometricCapability {
            supported: true,
            platform: "android".to_string(),
            description: "Android BiometricPrompt & Keystore hardware capability".to_string(),
        })
    }
    #[cfg(target_os = "linux")]
    {
        Ok(BiometricCapability {
            supported: false,
            platform: "linux".to_string(),
            description: "Biometric hardware is not available on standard Linux desktop; master password is used".to_string(),
        })
    }
    #[cfg(target_os = "windows")]
    {
        Ok(BiometricCapability {
            supported: false,
            platform: "windows".to_string(),
            description: "Windows Hello biometric integration requires hardware enrollment".to_string(),
        })
    }
    #[cfg(target_os = "macos")]
    {
        Ok(BiometricCapability {
            supported: false,
            platform: "macos".to_string(),
            description: "Touch ID requires local authentication hardware".to_string(),
        })
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Ok(BiometricCapability {
            supported: false,
            platform: "unknown".to_string(),
            description: "Biometric authentication not supported on this platform".to_string(),
        })
    }
}

#[tauri::command]
pub fn set_screen_protection(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<ScreenProtectionStatus, String> {
    apply_screen_protection(&app, enabled)
}

#[tauri::command]
pub fn clear_clipboard(
    clipboard_mgr: State<'_, SharedClipboardManager>,
) -> Result<(), String> {
    let _ = clipboard_mgr.clear_now(true);
    Ok(())
}

#[tauri::command]
pub fn clear_clipboard_if_matches(
    clipboard_mgr: State<'_, SharedClipboardManager>,
    _expected: Option<String>,
) -> Result<bool, String> {
    // Backward-compatible endpoint: uses native HMAC session verification
    // instead of serializing raw secrets over IPC.
    clipboard_mgr.clear_now(false)
}

#[tauri::command]
pub fn copy_to_clipboard_secure(
    clipboard_mgr: State<'_, SharedClipboardManager>,
    mut text: String,
    timeout_secs: u64,
) -> Result<u64, String> {
    let res = clipboard_mgr.copy_and_track(&text, timeout_secs);
    text.zeroize();
    res
}

#[tauri::command]
pub fn track_clipboard_session(
    clipboard_mgr: State<'_, SharedClipboardManager>,
    mut text: String,
    timeout_secs: u64,
) -> Result<u64, String> {
    let res = clipboard_mgr.track_session(&text, timeout_secs);
    text.zeroize();
    res
}

#[tauri::command]
pub fn clear_clipboard_now(
    clipboard_mgr: State<'_, SharedClipboardManager>,
    force: Option<bool>,
) -> Result<bool, String> {
    clipboard_mgr.clear_now(force.unwrap_or(false))
}

#[tauri::command]
pub fn cancel_clipboard_timer(
    clipboard_mgr: State<'_, SharedClipboardManager>,
) -> Result<(), String> {
    clipboard_mgr.cancel_timer()
}

#[tauri::command]
pub fn get_clipboard_status(
    clipboard_mgr: State<'_, SharedClipboardManager>,
) -> Result<ClipboardSessionStatus, String> {
    clipboard_mgr.get_status()
}

#[tauri::command]
pub fn get_network_policy_status(
    policy: State<'_, Arc<NetworkPolicyService>>,
) -> Result<NetworkStatus, String> {
    Ok(policy.get_network_status())
}

#[tauri::command]
pub fn set_air_gap_mode(
    app: tauri::AppHandle,
    state: State<'_, SharedVaultManager>,
    policy: State<'_, Arc<NetworkPolicyService>>,
    enabled: bool,
) -> Result<NetworkStatus, String> {
    ensure_unlocked_or_uninitialized(&state)?;
    let status = policy.set_air_gap_enabled(enabled)?;
    let _ = app.emit("totumvault://air-gap-changed", &status);
    Ok(status)
}

#[tauri::command]
pub fn check_network_allowed(
    policy: State<'_, Arc<NetworkPolicyService>>,
    operation: String,
) -> Result<bool, String> {
    Ok(policy.is_network_allowed(&operation))
}

#[tauri::command]
pub fn require_network_access_command(
    policy: State<'_, Arc<NetworkPolicyService>>,
    operation: String,
) -> Result<(), String> {
    policy
        .require_network_access(&operation)
        .map(|_token| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn test_air_gap_blocking(
    policy: State<'_, Arc<NetworkPolicyService>>,
) -> Result<String, String> {
    policy.test_network_access().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn convert_ad_to_bs_command(ad_date: String) -> Result<NepaliDate, String> {
    ad_str_to_bs(&ad_date).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn convert_bs_to_ad_command(bs_date: String) -> Result<GregorianDate, String> {
    bs_str_to_ad(&bs_date).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_bs_month_days_command(year: i32, month: u8) -> Result<u8, String> {
    get_bs_month_days(year, month).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_dual_date_info(ad_date: String, in_nepali: Option<bool>) -> Result<DualDateResult, String> {
    format_dual_date(&ad_date, in_nepali.unwrap_or(false)).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_today_dual_command(in_nepali: Option<bool>) -> Result<DualDateResult, String> {
    let now = chrono::Utc::now().date_naive();
    let ad_str = format!("{:04}-{:02}-{:02}", now.year(), now.month(), now.day());
    format_dual_date(&ad_str, in_nepali.unwrap_or(false)).map_err(|e| e.to_string())
}



#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_csv_formula_injection() {
        assert_eq!(escape_csv("=SUM(A1:B1)"), "\"'=SUM(A1:B1)\"");
        assert_eq!(escape_csv("+12345"), "\"'+12345\"");
        assert_eq!(escape_csv("-cmd"), "\"'-cmd\"");
        assert_eq!(escape_csv(" =SUM(A1:B1)"), "\"' =SUM(A1:B1)\"");
        assert_eq!(escape_csv("|calc"), "\"'|calc\"");
        assert_eq!(escape_csv("\n=1+1"), "\"'\n=1+1\"");
        assert_eq!(escape_csv("hello, world"), "\"hello, world\"");
    }

    #[test]
    fn test_clean_csv_field() {
        assert_eq!(clean_csv_field("'=SUM(A1:B1)"), "=SUM(A1:B1)");
        assert_eq!(clean_csv_field("' =SUM(A1:B1)"), " =SUM(A1:B1)");
        assert_eq!(clean_csv_field("'|calc"), "|calc");
        assert_eq!(clean_csv_field("'quoted_literal"), "'quoted_literal");
        assert_eq!(clean_csv_field("normal_text"), "normal_text");
    }

    #[test]
    fn test_locked_vault_guard_helpers() {
        let db_path = std::env::temp_dir().join(format!("totum_guard_{}.sqlite", Uuid::new_v4()));
        let mut manager = crate::vault::manager::VaultManager::new(db_path.clone());

        // Uninitialized vault: allowed for setup/restore, blocked for unlocked-only commands
        assert!(ensure_unlocked_or_uninitialized_manager(&mut manager).is_ok());
        assert!(ensure_unlocked_manager(&mut manager).is_err());

        // Create vault -> unlocked
        manager.create_vault("StrongMaster#2026!").unwrap();
        assert!(ensure_unlocked_or_uninitialized_manager(&mut manager).is_ok());
        assert!(ensure_unlocked_manager(&mut manager).is_ok());

        // Lock vault -> both guards block
        manager.lock_vault();
        assert!(ensure_unlocked_or_uninitialized_manager(&mut manager).is_err());
        assert!(ensure_unlocked_manager(&mut manager).is_err());

        drop(manager);
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(format!("{}-wal", db_path.display()));
        let _ = fs::remove_file(format!("{}-shm", db_path.display()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_updater_magic_and_pkexec_classification() {
        let mut valid_rpm = vec![0u8; 128];
        valid_rpm[0..4].copy_from_slice(&[0xed, 0xab, 0xee, 0xdb]);
        assert!(verify_linux_package_magic(&valid_rpm, LinuxPkgFormat::Rpm).is_ok());
        assert!(verify_linux_package_magic(b"not an rpm", LinuxPkgFormat::Rpm).is_err());

        let mut valid_deb = b"!<arch>\n".to_vec();
        valid_deb.resize(96, 0x20);
        assert!(verify_linux_package_magic(&valid_deb, LinuxPkgFormat::Deb).is_ok());
        assert!(verify_linux_package_magic(&valid_rpm, LinuxPkgFormat::Deb).is_err());

        assert_eq!(classify_pkexec_exit(Some(0), "", ""), PkexecOutcome::Installed);
        assert_eq!(
            classify_pkexec_exit(Some(126), "Request dismissed", ""),
            PkexecOutcome::CancelledByUser
        );
        assert_eq!(
            classify_pkexec_exit(Some(127), "Error: No authentication agent available.", ""),
            PkexecOutcome::AgentUnavailable
        );
        assert_eq!(
            classify_pkexec_exit(
                Some(1),
                "package totum-vault-0:2.0.2-1.x86_64 does not verify: no signature\n",
                ""
            ),
            PkexecOutcome::CommandFailed(
                "package totum-vault-0:2.0.2-1.x86_64 does not verify: no signature".to_string()
            )
        );
    }

    #[test]
    fn test_parse_rfc4180_csv() {
        let raw = "title,username,password\r\n\"Google, Inc.\",user@example.com,\"p@ss\"\"word\"\r\n";
        let records = parse_rfc4180_csv(raw);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1][0], "Google, Inc.");
        assert_eq!(records[1][1], "user@example.com");
        assert_eq!(records[1][2], "p@ss\"word");
    }

    #[test]
    fn test_read_capped_binary_stream_enforces_limit_and_roundtrips() {
        let pdf_sample = b"%PDF-1.4\n%test\n%%EOF";
        let mut cursor = std::io::Cursor::new(pdf_sample);
        let read_back = read_capped_binary_stream(&mut cursor, 1024, "sample.pdf").unwrap();
        assert_eq!(read_back, pdf_sample);

        let oversized = vec![0x25u8; 64];
        let mut big_cursor = std::io::Cursor::new(oversized);
        let err = read_capped_binary_stream(&mut big_cursor, 32, "huge.pdf").unwrap_err();
        assert!(err.contains("exceeds the maximum supported file size"));
    }
}
