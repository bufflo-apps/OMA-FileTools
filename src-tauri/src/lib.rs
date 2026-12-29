//! OMA-FileTools Tauri shell: OMA-Compare + OMA-Dupe + OMA-Renamer tabs,
//! unified history, settings backup, update check, error-log export.

use filetools_core::common::{self, HistoryEntry};
use filetools_core::{compare, dupe, renamer};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use tauri::{Emitter, State};

pub const VERSION: &str = "0.4.0";

#[derive(Default)]
struct AppState {
    cancel: Arc<AtomicBool>,
    last_compare: Mutex<Option<compare::CompareResult>>,
    last_dupe: Mutex<Option<dupe::ScanResult>>,
    last_dupe_options: Mutex<Option<dupe::ScanOptions>>,
    last_rename_pairs: Mutex<Vec<(String, String)>>,
}

fn settings_path() -> PathBuf {
    common::data_dir().join("settings.json")
}

fn expand_home(path: &str) -> PathBuf {
    let path = path.trim();
    if let Some(rest) = path.strip_prefix("~/") {
        return PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest);
    }
    if path == "~" {
        return PathBuf::from(std::env::var("HOME").unwrap_or_default());
    }
    PathBuf::from(path)
}

fn parse_excludes(text: &str) -> Vec<String> {
    text.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn emit_progress(app: &tauri::AppHandle, phase: &str, done: usize, total: usize, current: &str) {
    let _ = app.emit(
        "progress",
        serde_json::json!({"phase": phase, "done": done, "total": total, "current": current}),
    );
}

// ---------------------------------------------------------------- settings
#[tauri::command]
fn get_settings() -> serde_json::Value {
    let path = settings_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return serde_json::json!({}),
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if v.is_object() => v,
        _ => {
            // 깨진 설정은 조용히 버리지 않는다: 옆으로 치워 두고
            // 화면에 알린다. 다음 저장이 깨진 원본을 덮어쓰지 않는다.
            let aside = path.with_extension(format!(
                "json.corrupt-{}",
                common::now_secs()
            ));
            let _ = fs::rename(&path, &aside);
            common::append_error_log(&format!(
                "설정 파일이 깨져 {}(으)로 옮겼습니다",
                aside.display()
            ));
            serde_json::json!({
                "_load_error": format!(
                    "설정 파일이 깨져 있어 기본값으로 시작합니다. 깨진 파일은 {} 에 보관했습니다.",
                    aside.display()
                )
            })
        }
    }
}

#[tauri::command]
fn save_settings(mut settings: serde_json::Value) -> Result<(), String> {
    if let Some(obj) = settings.as_object_mut() {
        obj.remove("_load_error");
    } else {
        return Err("설정은 JSON 객체여야 합니다.".into());
    }
    let path = settings_path();
    // 직전 정상 설정을 .bak으로 남긴다.
    if let Ok(prev) = fs::read_to_string(&path) {
        if serde_json::from_str::<serde_json::Value>(&prev)
            .map(|v| v.is_object())
            .unwrap_or(false)
        {
            let _ = common::write_file_atomic(
                &path.with_extension("json.bak"),
                prev.as_bytes(),
            );
        }
    }
    let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    common::write_file_atomic(&path, text.as_bytes())
}

#[tauri::command]
fn cancel_cmd(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::Relaxed);
}

#[tauri::command]
fn pick_path(directory: bool, start: String) -> Result<Option<String>, String> {
    let start_path = expand_home(&start);
    let start_dir = if start_path.is_dir() {
        start_path
    } else {
        start_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()))
    };
    // zenity first, kdialog fallback; paths can always be typed instead.
    if let Ok(out) = std::process::Command::new("zenity")
        .arg("--file-selection")
        .args(if directory { vec!["--directory"] } else { vec![] })
        .arg(format!("--filename={}/", start_dir.display()))
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok(if p.is_empty() { None } else { Some(p) });
        }
        return Ok(None);
    }
    let mut cmd = std::process::Command::new("kdialog");
    if directory {
        cmd.arg("--getexistingdirectory");
    } else {
        cmd.arg("--getopenfilename");
    }
    cmd.arg(&start_dir);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if p.is_empty() { None } else { Some(p) })
        }
        _ => Err("파일 선택 창을 열 수 없습니다 (zenity/kdialog 없음). 경로를 직접 입력하세요.".into()),
    }
}

#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let target = if path.starts_with("http://") || path.starts_with("https://") {
        path.clone()
    } else {
        expand_home(&path).to_string_lossy().into_owned()
    };
    match std::process::Command::new("xdg-open").arg(&target).spawn() {
        Ok(_) => Ok(()),
        Err(_) => std::process::Command::new("gio")
            .args(["open", "--"])
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("열 수 없습니다 (xdg-open/gio 없음): {e}")),
    }
}

/// Save text through a save dialog (zenity/kdialog). Returns chosen path.
#[tauri::command]
fn save_text_file_cmd(suggested: String, content: String) -> Result<Option<String>, String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut chosen: Option<PathBuf> = None;
    if let Ok(out) = std::process::Command::new("zenity")
        .args(["--file-selection", "--save", "--confirm-overwrite"])
        .arg(format!("--filename={home}/{suggested}"))
        .output()
    {
        if out.status.success() {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                chosen = Some(PathBuf::from(p));
            }
        }
    }
    if chosen.is_none() {
        if let Ok(out) = std::process::Command::new("kdialog")
            .arg("--getsavefilename")
            .arg(format!("{home}/{suggested}"))
            .output()
        {
            if out.status.success() {
                let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !p.is_empty() {
                    chosen = Some(PathBuf::from(p));
                }
            }
        }
    }
    match chosen {
        Some(p) => {
            common::write_file_atomic(&p, content.as_bytes())?;
            Ok(Some(p.to_string_lossy().into_owned()))
        }
        None => Ok(None),
    }
}

#[tauri::command]
fn write_text_file_cmd(path: String, content: String) -> Result<(), String> {
    let target = expand_home(&path);
    // Keep a one-time backup next to the file before overwriting (merge save).
    if target.exists() {
        let backup = target.with_extension(format!(
            "{}.bak",
            target.extension().map(|e| e.to_string_lossy()).unwrap_or_default()
        ));
        if !backup.exists() {
            let _ = fs::copy(&target, &backup);
        }
    }
    // FIFO 등 특수 파일이면 쓰기에서 멈추지 않고 오류를 낸다.
    if let Ok(md) = fs::metadata(&target) {
        if !md.is_file() {
            return Err(format!("일반 파일이 아닙니다: {}", target.display()));
        }
    }
    fs::write(&target, content).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- compare
fn criterion_of(s: &str) -> compare::Criterion {
    match s {
        "size" => compare::Criterion::Size,
        "hash" => compare::Criterion::Hash,
        _ => compare::Criterion::SizeDate,
    }
}

#[tauri::command]
async fn compare_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    left: String,
    right: String,
    criterion: String,
    excludes: String,
) -> Result<compare::CompareResult, String> {
    state.cancel.store(false, Ordering::Relaxed);
    let cancel = state.cancel.clone();
    // Share the cancel flag with cancel_cmd via a watcher thread.
    let app2 = app.clone();
    let (l, r) = (expand_home(&left), expand_home(&right));
    let crit = criterion_of(&criterion);
    let excl = parse_excludes(&excludes);
    let result = tauri::async_runtime::spawn_blocking(move || {
        compare::compare_folders(&l, &r, crit, &excl, &cancel, &|done, total, cur| {
            emit_progress(&app2, "비교", done, total, cur);
        })
    })
    .await
    .map_err(|e| e.to_string())??;
    if !result.summary.errors.is_empty() {
        common::append_error_log(&format!(
            "폴더 비교 부분 오류 {}건: {}",
            result.summary.errors.len(),
            result.summary.errors.join(" / ")
        ));
    }
    *state.last_compare.lock().unwrap() = Some(result.clone());
    common::append_history(&HistoryEntry {
        ts: common::now_secs(),
        tool: "compare".into(),
        action: "폴더 비교".into(),
        detail: format!(
            "{left} ↔ {right}: 같음 {} 다름 {} 왼쪽만 {} 오른쪽만 {}",
            result.summary.same,
            result.summary.different,
            result.summary.left_only,
            result.summary.right_only
        ),
        ok: true,
        pairs: vec![],
    });
    Ok(result)
}

#[tauri::command]
fn diff_cmd(
    left: String,
    right: String,
    ignore_whitespace: bool,
) -> Result<compare::TextDiff, String> {
    compare::diff_text_files(&expand_home(&left), &expand_home(&right), ignore_whitespace)
}

#[tauri::command]
fn hex_cmd(left: String, right: String) -> Result<compare::HexDiff, String> {
    compare::hex_diff(&expand_home(&left), &expand_home(&right))
}

#[tauri::command]
fn image_cmd(left: String, right: String) -> Result<compare::ImageCompare, String> {
    Ok(compare::image_compare(&expand_home(&left), &expand_home(&right)))
}

#[tauri::command]
fn archive_cmd(left: String, right: String) -> Result<compare::ArchiveCompare, String> {
    compare::archive_compare(&expand_home(&left), &expand_home(&right))
}

#[tauri::command]
async fn three_cmd(
    base: String,
    left: String,
    right: String,
    criterion: String,
    excludes: String,
) -> Result<compare::ThreeResult, String> {
    let (b, l, r) = (expand_home(&base), expand_home(&left), expand_home(&right));
    let crit = criterion_of(&criterion);
    let excl = parse_excludes(&excludes);
    tauri::async_runtime::spawn_blocking(move || {
        compare::compare_three(&b, &l, &r, crit, &excl)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn merge_cmd(base: String, left: String, right: String) -> Result<compare::MergeResult, String> {
    compare::merge_text(&expand_home(&base), &expand_home(&left), &expand_home(&right))
}

fn direction_of(s: &str) -> compare::Direction {
    if s == "right_to_left" {
        compare::Direction::RightToLeft
    } else {
        compare::Direction::LeftToRight
    }
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn plan_sync_cmd(
    left: String,
    right: String,
    direction: String,
    criterion: String,
    excludes: String,
    selected: Option<Vec<String>>,
    mirror_delete: bool,
) -> Result<compare::SyncPlan, String> {
    compare::sync_plan(
        &expand_home(&left),
        &expand_home(&right),
        direction_of(&direction),
        criterion_of(&criterion),
        &parse_excludes(&excludes),
        selected.as_deref(),
        mirror_delete,
    )
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn run_sync_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    left: String,
    right: String,
    direction: String,
    criterion: String,
    excludes: String,
    selected: Option<Vec<String>>,
    mirror_delete: bool,
    plan: compare::SyncPlan,
) -> Result<compare::SyncReport, String> {
    state.cancel.store(false, Ordering::Relaxed);
    let cancel = state.cancel.clone();
    let (l, r) = (expand_home(&left), expand_home(&right));
    let dir = direction_of(&direction);
    let crit = criterion_of(&criterion);
    let excl = parse_excludes(&excludes);
    let app2 = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || {
        compare::sync_run(
            &l,
            &r,
            dir,
            crit,
            &excl,
            selected.as_deref(),
            mirror_delete,
            &plan,
            &cancel,
            &|done, total, cur| emit_progress(&app2, "동기화", done, total, cur),
        )
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(report)
}

#[tauri::command]
fn compare_report_cmd(state: State<'_, AppState>, format: String) -> Result<String, String> {
    let guard = state.last_compare.lock().unwrap();
    let result = guard.as_ref().ok_or("먼저 폴더 비교를 실행하세요.")?;
    Ok(compare::compare_report(result, &format))
}

// ---------------------------------------------------------------- dupe
#[tauri::command]
async fn dupe_scan_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    folders: Vec<String>,
    mode: String,
    options: dupe::ScanOptions,
) -> Result<dupe::ScanResult, String> {
    state.cancel.store(false, Ordering::Relaxed);
    let cancel = state.cancel.clone();
    let mode = match mode.as_str() {
        "name" => dupe::ScanMode::Name,
        "similar_photo" => dupe::ScanMode::SimilarPhoto,
        _ => dupe::ScanMode::Hash,
    };
    let folders: Vec<String> = folders
        .iter()
        .map(|f| expand_home(f).to_string_lossy().into_owned())
        .collect();
    let mut options = options;
    options.protected_folders = options
        .protected_folders
        .iter()
        .map(|f| expand_home(f).to_string_lossy().into_owned())
        .collect();
    options.keep_folder_priority = options
        .keep_folder_priority
        .iter()
        .map(|f| expand_home(f).to_string_lossy().into_owned())
        .collect();
    *state.last_dupe_options.lock().unwrap() = Some(options.clone());
    let app2 = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let progress = |p: dupe::Progress| {
            emit_progress(&app2, &p.phase, p.done, p.total, &p.current);
        };
        let (entries, mut errors) = dupe::collect(&folders, &options, &cancel, &progress);
        let mut result = dupe::find_duplicates(entries, mode, &options, &cancel, &progress);
        result.errors.append(&mut errors);
        result
    })
    .await
    .map_err(|e| e.to_string())?;
    common::append_history(&HistoryEntry {
        ts: common::now_secs(),
        tool: "dupe".into(),
        action: "중복 찾기".into(),
        detail: format!(
            "검사 {}개, 그룹 {}개, 확보 가능 {}바이트",
            result.scanned_files,
            result.groups.len(),
            result.wasted_bytes
        ),
        ok: !result.cancelled,
        pairs: vec![],
    });
    if !result.errors.is_empty() {
        common::append_error_log(&format!(
            "중복 찾기 부분 오류 {}건: {}",
            result.errors.len(),
            result.errors.join(" / ")
        ));
    }
    *state.last_dupe.lock().unwrap() = Some(result.clone());
    Ok(result)
}

/// 마지막 스캔의 그룹·보호 폴더. 삭제/이동/하드링크는 백엔드 가드를
/// 거치므로 스캔 결과가 없으면 실행하지 않는다.
fn last_dupe_guard(
    state: &State<'_, AppState>,
) -> Result<(Vec<dupe::DupeGroup>, Vec<String>), String> {
    let groups = state
        .last_dupe
        .lock()
        .unwrap()
        .as_ref()
        .map(|r| r.groups.clone())
        .ok_or("먼저 중복 찾기를 실행하세요.")?;
    let protected = state
        .last_dupe_options
        .lock()
        .unwrap()
        .as_ref()
        .map(|o| o.protected_folders.clone())
        .unwrap_or_default();
    Ok((groups, protected))
}

fn keep_rule_of(s: &str) -> dupe::KeepRule {
    match s {
        "newest" => dupe::KeepRule::Newest,
        "shortest_path" => dupe::KeepRule::ShortestPath,
        "folder_priority" => dupe::KeepRule::FolderPriority,
        "regex_match" => dupe::KeepRule::RegexMatch,
        "highest_resolution" => dupe::KeepRule::HighestResolution,
        "original_name" => dupe::KeepRule::OriginalName,
        _ => dupe::KeepRule::Oldest,
    }
}

#[tauri::command]
fn dupe_auto_select_cmd(
    state: State<'_, AppState>,
    rule: String,
    options: dupe::ScanOptions,
) -> Result<Vec<String>, String> {
    let guard = state.last_dupe.lock().unwrap();
    let result = guard.as_ref().ok_or("먼저 중복 찾기를 실행하세요.")?;
    Ok(dupe::auto_select(
        &result.groups,
        keep_rule_of(&rule),
        &options,
    ))
}

#[tauri::command]
async fn dupe_trash_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    paths: Vec<String>,
) -> Result<dupe::OpResult, String> {
    state.cancel.store(false, Ordering::Relaxed);
    // Expected (size, mtime, hash) from the last scan for re-verification.
    let mut expected: HashMap<String, (u64, i64, String)> = HashMap::new();
    if let Some(result) = state.last_dupe.lock().unwrap().as_ref() {
        for g in &result.groups {
            // 해시 모드에서만 키가 BLAKE3다. 같은 이름/비슷한 사진/빈
            // 파일 모드의 키("similar:...", "empty", 파일명)를 해시로
            // 대조하면 삭제가 항상 실패한다. 비슷한 사진 모드는
            // modified가 EXIF 촬영일일 수 있어 mtime 대조도 끈다.
            let is_hash = g.key.len() == 64
                && g.key.chars().all(|c| c.is_ascii_hexdigit());
            let hash = if is_hash { g.key.clone() } else { String::new() };
            for f in &g.files {
                let mtime = if g.key.starts_with("similar:") {
                    0
                } else {
                    f.modified
                };
                expected.insert(f.path.clone(), (f.size, mtime, hash.clone()));
            }
        }
    }
    let (groups, protected) = last_dupe_guard(&state)?;
    let cancel = state.cancel.clone();
    let app2 = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        dupe::trash_files_guarded(
            &paths,
            &groups,
            &protected,
            &expected,
            &cancel,
            &|p: dupe::Progress| {
                emit_progress(&app2, &p.phase, p.done, p.total, &p.current);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(result)
}

#[tauri::command]
async fn dupe_move_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    paths: Vec<String>,
    dest_dir: String,
) -> Result<dupe::OpResult, String> {
    let (groups, protected) = last_dupe_guard(&state)?;
    let cancel = state.cancel.clone();
    let dest = expand_home(&dest_dir).to_string_lossy().into_owned();
    let app2 = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        dupe::move_files_guarded(
            &paths,
            &groups,
            &protected,
            &dest,
            &cancel,
            &|p: dupe::Progress| {
                emit_progress(&app2, &p.phase, p.done, p.total, &p.current);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;
    Ok(result)
}

#[derive(Debug, Deserialize)]
struct HardlinkJob {
    keep: String,
    dupes: Vec<String>,
}

#[tauri::command]
async fn dupe_hardlink_cmd(
    state: State<'_, AppState>,
    jobs: Vec<HardlinkJob>,
) -> Result<dupe::OpResult, String> {
    let (groups, protected) = last_dupe_guard(&state)?;
    let jobs: Vec<(String, Vec<String>)> =
        jobs.into_iter().map(|j| (j.keep, j.dupes)).collect();
    tauri::async_runtime::spawn_blocking(move || {
        dupe::replace_with_hardlink_guarded(&jobs, &groups, &protected)
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn dupe_thumb_cmd(path: String, max_px: u32) -> Result<String, String> {
    dupe::thumbnail(&path, max_px)
}

#[tauri::command]
fn dupe_report_cmd(state: State<'_, AppState>, format: String) -> Result<String, String> {
    let guard = state.last_dupe.lock().unwrap();
    let result = guard.as_ref().ok_or("먼저 중복 찾기를 실행하세요.")?;
    Ok(dupe::report(result, &format))
}

// ---------------------------------------------------------------- renamer
#[tauri::command]
async fn rename_collect_cmd(
    paths: Vec<String>,
    include_subfolders: bool,
) -> Result<Vec<renamer::Entry>, String> {
    let paths: Vec<String> = paths
        .iter()
        .map(|p| expand_home(p).to_string_lossy().into_owned())
        .collect();
    tauri::async_runtime::spawn_blocking(move || renamer::collect(&paths, include_subfolders))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn rename_preview_cmd(
    entries: Vec<renamer::Entry>,
    rules: renamer::Rules,
) -> Vec<renamer::PreviewRow> {
    renamer::preview(&entries, &rules)
}

#[tauri::command]
async fn rename_apply_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    rows: Vec<renamer::PreviewRow>,
) -> Result<renamer::ApplyResult, String> {
    let app2 = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        renamer::apply(&rows, |done, total, cur| {
            emit_progress(&app2, "이름변경", done, total, cur);
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    *state.last_rename_pairs.lock().unwrap() = result.pairs.clone();
    Ok(result)
}

#[tauri::command]
async fn rename_undo_cmd(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<renamer::ApplyResult, String> {
    let pairs = state.last_rename_pairs.lock().unwrap().clone();
    if pairs.is_empty() {
        // Fall back to the newest renamer history entry. If that entry
        // is itself an undo (no pairs), there is nothing to undo --
        // searching further back would re-undo an already-undone batch.
        let from_history = common::read_history(100)
            .into_iter()
            .find(|h| h.tool == "renamer")
            .map(|h| h.pairs)
            .unwrap_or_default();
        if from_history.is_empty() {
            return Err("되돌릴 이름변경 기록이 없습니다.".into());
        }
        let app2 = app.clone();
        return tauri::async_runtime::spawn_blocking(move || {
            renamer::undo(&from_history, |done, total, cur| {
                emit_progress(&app2, "되돌리기", done, total, cur);
            })
        })
        .await
        .map_err(|e| e.to_string());
    }
    let app2 = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        renamer::undo(&pairs, |done, total, cur| {
            emit_progress(&app2, "되돌리기", done, total, cur);
        })
    })
    .await
    .map_err(|e| e.to_string())?;
    state.last_rename_pairs.lock().unwrap().clear();
    Ok(result)
}

#[tauri::command]
fn rename_journal_cmd() -> Option<String> {
    renamer::pending_journal()
}

#[tauri::command]
fn presets_cmd() -> Result<Vec<renamer::Preset>, String> {
    renamer::load_presets_checked()
}

#[tauri::command]
fn preset_save_cmd(preset: renamer::Preset) -> Result<(), String> {
    renamer::save_preset(&preset)
}

#[tauri::command]
fn preset_delete_cmd(name: String) -> Result<(), String> {
    renamer::delete_preset(&name)
}

// ---------------------------------------------------------------- history
#[tauri::command]
fn history_cmd(limit: usize) -> Vec<HistoryEntry> {
    common::read_history(limit.max(1))
}

#[tauri::command]
async fn history_undo_cmd(
    app: tauri::AppHandle,
    pairs: Vec<(String, String)>,
) -> Result<renamer::ApplyResult, String> {
    let app2 = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        renamer::undo(&pairs, |done, total, cur| {
            emit_progress(&app2, "되돌리기", done, total, cur);
        })
    })
    .await
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- system
#[derive(Debug, Serialize)]
struct UpdateInfo {
    current: String,
    latest: String,
    update_available: bool,
    url: String,
    message: String,
}

fn version_tuple(v: &str) -> (u64, u64, u64) {
    let mut parts = v.trim().trim_start_matches('v').split('.');
    let mut next = || {
        parts
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .unwrap_or(0)
    };
    (next(), next(), next())
}

/// Check a JSON endpoint like {"version":"0.4.0","url":"https://..."}.
/// Uses curl when available (https), plain HTTP otherwise. Read-only.
#[tauri::command]
fn update_check_cmd(url: String) -> Result<UpdateInfo, String> {
    if url.trim().is_empty() {
        return Ok(UpdateInfo {
            current: VERSION.into(),
            latest: String::new(),
            update_available: false,
            url: String::new(),
            message: format!("현재 버전 {VERSION}. 업데이트 정보 주소를 설정하면 새 버전을 확인할 수 있습니다."),
        });
    }
    let body = fetch_text(&url)?;
    let json: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("업데이트 정보 해석 실패: {e}"))?;
    let latest = json["version"].as_str().unwrap_or("").to_string();
    let dl_url = json["url"].as_str().unwrap_or("").to_string();
    if latest.is_empty() {
        return Err("업데이트 정보에 version이 없습니다.".into());
    }
    let available = version_tuple(&latest) > version_tuple(VERSION);
    Ok(UpdateInfo {
        current: VERSION.into(),
        message: if available {
            format!("새 버전 {latest}이(가) 있습니다. (현재 {VERSION})")
        } else {
            format!("최신 버전입니다. (현재 {VERSION})")
        },
        latest,
        update_available: available,
        url: dl_url,
    })
}

fn fetch_text(url: &str) -> Result<String, String> {
    // Argument array + "--" guard: the URL can never become a curl option.
    if let Ok(out) = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "15", "--"])
        .arg(url)
        .output()
    {
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        return Err(format!(
            "업데이트 확인 실패: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Err("curl이 없어 업데이트를 확인할 수 없습니다.".into())
}

#[tauri::command]
fn settings_backup_cmd() -> Result<Option<String>, String> {
    let content = match fs::read_to_string(settings_path()) {
        Ok(c) => {
            // 깨진 설정을 백업이라고 저장하지 않는다.
            serde_json::from_str::<serde_json::Value>(&c)
                .map_err(|e| format!("현재 설정 파일이 깨져 있어 백업할 수 없습니다: {e}"))?;
            c
        }
        Err(_) => "{}".into(),
    };
    save_text_file_cmd("omafiletools-settings-backup.json".into(), content)
}

#[tauri::command]
fn settings_restore_cmd() -> Result<bool, String> {
    let picked = pick_path(false, String::new())?;
    let Some(path) = picked else {
        return Ok(false);
    };
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    // Validate JSON before replacing the live settings.
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("백업 파일이 올바른 JSON이 아닙니다: {e}"))?;
    if !value.is_object() {
        return Err("백업 파일이 설정 객체가 아닙니다.".into());
    }
    save_settings(value)?;
    common::append_history(&HistoryEntry {
        ts: common::now_secs(),
        tool: "system".into(),
        action: "설정 복원".into(),
        detail: path,
        ok: true,
        pairs: vec![],
    });
    Ok(true)
}

#[tauri::command]
fn error_log_export_cmd() -> Result<Option<String>, String> {
    let content = fs::read_to_string(common::error_log_path()).unwrap_or_default();
    save_text_file_cmd("omafiletools-errors.log".into(), content)
}

pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            cancel_cmd,
            pick_path,
            open_path,
            save_text_file_cmd,
            write_text_file_cmd,
            compare_cmd,
            diff_cmd,
            hex_cmd,
            image_cmd,
            archive_cmd,
            three_cmd,
            merge_cmd,
            plan_sync_cmd,
            run_sync_cmd,
            compare_report_cmd,
            dupe_scan_cmd,
            dupe_auto_select_cmd,
            dupe_trash_cmd,
            dupe_move_cmd,
            dupe_hardlink_cmd,
            dupe_thumb_cmd,
            dupe_report_cmd,
            rename_collect_cmd,
            rename_preview_cmd,
            rename_apply_cmd,
            rename_undo_cmd,
            rename_journal_cmd,
            presets_cmd,
            preset_save_cmd,
            preset_delete_cmd,
            history_cmd,
            history_undo_cmd,
            update_check_cmd,
            settings_backup_cmd,
            settings_restore_cmd,
            error_log_export_cmd,
        ])
        .run(tauri::generate_context!())
        .expect("error while running OMA-FileTools");
}
