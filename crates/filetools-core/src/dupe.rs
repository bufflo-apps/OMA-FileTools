//! OMA-FileTools 중복 파일 찾기 모듈.
//!
//! 기존 OMA-Dupe(폴더 수집, 크기+해시/같은 이름 중복, 남길 규칙,
//! 휴지통/폴더 이동+진행+취소)를 유지하면서 다음을 더했다.
//! - 병렬 수집(폴더 큐+워커), 확장자/크기/날짜/숨김/제외 패턴 필터,
//!   보호 폴더 표시, 하드링크(같은 inode) 1회만, 겹친 폴더 dedup,
//!   빈 파일·빈 폴더 수집
//! - 해시 모드: 크기 그룹 -> 샘플 해시 -> 전체 BLAKE3 단계별 병렬,
//!   디스크 해시 캐시 사용/저장
//! - 유사 사진 모드: dHash(9x8)+aHash 해밍 거리 그룹핑, 해상도 표시,
//!   EXIF 촬영일(간단 파싱)이 있으면 `modified`에 반영해 표시
//! - 남길 규칙 확장(폴더 우선순위/정규식/최고 해상도/원본 이름),
//!   보호 폴더 파일은 자동 선택에서 절대 고르지 않음
//! - 삭제 직전 크기·mtime·해시 재확인, 파일별 성공 경로(`done_paths`)
//!   정확 반환, 하드링크 교체, 썸네일 data URL, csv/json/html 보고서
//!
//! 규칙: 영구 삭제 금지(휴지통 이동만). 심볼릭 링크는 따라가지 않는다.

use crate::common::{
    append_history, ctime_parts, default_workers, dev_of, exif_orientation, flatten_alpha_white,
    hash_file_blake3, hash_file_sha256, inode_of, mtime_parts, mtime_secs, now_secs,
    open_regular_file, orient_image, parallel_map, random_suffix, read_regular_file, sample_hash,
    trash_one_dest, wildcard_match, FileStamp, HashCache, HistoryEntry,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

// ------------------------------------------------------------------ 타입

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: i64,
    /// 해시 캐시 키용 나노초 mtime/ctime (화면 표시용 아님).
    #[serde(default)]
    pub modified_nanos: i64,
    #[serde(default)]
    pub ctime: i64,
    #[serde(default)]
    pub ctime_nanos: i64,
    #[serde(default)]
    pub inode: u64,
    #[serde(default)]
    pub dev: u64,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DupeGroup {
    pub id: usize,
    pub key: String,
    pub size: u64,
    pub files: Vec<FileEntry>,
    pub wasted: u64,
    /// 유사 사진 모드에서만 채워지는 그룹 평균 유사도(0~100).
    #[serde(default)]
    pub similarity: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScanMode {
    Hash,
    Name,
    SimilarPhoto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeepRule {
    Oldest,
    Newest,
    ShortestPath,
    FolderPriority,
    RegexMatch,
    HighestResolution,
    OriginalName,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanOptions {
    pub include_subfolders: bool,
    /// 확장자 목록(점 유무 무관, 대소문자 무관). 비어 있으면 전부.
    pub extensions: Vec<String>,
    pub min_size: u64,
    /// 0이면 무제한.
    pub max_size: u64,
    /// epoch 초, 0이면 제한 없음. 이 시각 이후 수정된 파일만.
    pub modified_after: i64,
    /// epoch 초, 0이면 제한 없음. 이 시각 이전 수정된 파일만.
    pub modified_before: i64,
    pub include_hidden: bool,
    /// 와일드카드(`*`, `?`) 제외 패턴. 파일 이름과 전체 경로에 대조.
    pub exclude_patterns: Vec<String>,
    /// 이 폴더 아래 파일은 `protected`로 표시되고 자동 선택에서 제외.
    pub protected_folders: Vec<String>,
    /// 0바이트 파일도 중복 그룹으로 만들지 여부.
    pub include_empty: bool,
    /// 유사 사진 임계값 0~100. 0이면 기본값 90으로 본다.
    pub similarity: u32,
    /// FolderPriority 규칙에서 먼저 남길 폴더 순서.
    pub keep_folder_priority: Vec<String>,
    /// RegexMatch 규칙에서 남길 파일 경로 정규식.
    pub keep_regex: String,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            include_subfolders: true,
            extensions: Vec::new(),
            min_size: 0,
            max_size: 0,
            modified_after: 0,
            modified_before: 0,
            include_hidden: false,
            exclude_patterns: Vec::new(),
            protected_folders: Vec::new(),
            include_empty: false,
            similarity: 90,
            keep_folder_priority: Vec::new(),
            keep_regex: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScanResult {
    pub groups: Vec<DupeGroup>,
    pub scanned_files: usize,
    pub scanned_bytes: u64,
    pub duplicate_files: usize,
    pub wasted_bytes: u64,
    pub cancelled: bool,
    pub errors: Vec<String>,
    #[serde(default)]
    pub empty_files: Vec<String>,
    #[serde(default)]
    pub empty_folders: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Progress {
    pub phase: String,
    pub done: usize,
    pub total: usize,
    pub current: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OpResult {
    pub done: usize,
    pub failed: Vec<String>,
    /// 실제로 성공한 파일 경로만 정확히 담는다(부분 실패 시에도).
    #[serde(default)]
    pub done_paths: Vec<String>,
    pub freed_bytes: u64,
    pub cancelled: bool,
}

// 빈 파일·빈 폴더는 collect의 반환형(파일, 오류)에 실을 자리가 없어
// 같은 스레드의 다음 find_duplicates 호출로 넘긴다. collect와
// find_duplicates를 같은 스레드에서 연달아 부르는 일반 흐름에서 동작하며,
// 한 번 읽으면 비워지므로 다음 스캔으로 새지 않는다.
thread_local! {
    static LAST_EMPTY: RefCell<(Vec<String>, Vec<String>)> =
        RefCell::new((Vec::new(), Vec::new()));
}

fn take_last_empty() -> (Vec<String>, Vec<String>) {
    LAST_EMPTY.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

// ------------------------------------------------------------------ 수집

struct Collected {
    entry: FileEntry,
    dev: u64,
}

fn is_hidden_name(name: &str) -> bool {
    name.len() > 1 && name.starts_with('.')
}

fn excluded(path: &Path, name: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let lower_name = name.to_lowercase();
    let lower_path = path.to_string_lossy().to_lowercase();
    patterns
        .iter()
        .any(|p| wildcard_match(p, &lower_name) || wildcard_match(p, &lower_path))
}

fn passes_filters(
    path: &Path,
    name: &str,
    size: u64,
    modified: i64,
    options: &ScanOptions,
    extensions: &HashSet<String>,
    patterns: &[String],
    ignore_min_size: bool,
) -> bool {
    if !extensions.is_empty() {
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !extensions.contains(&ext) {
            return false;
        }
    }
    if !ignore_min_size && size < options.min_size {
        return false;
    }
    if options.max_size > 0 && size > options.max_size {
        return false;
    }
    if options.modified_after > 0 && modified < options.modified_after {
        return false;
    }
    if options.modified_before > 0 && modified > options.modified_before {
        return false;
    }
    !excluded(path, name, patterns)
}

struct CollectShared {
    entries: Mutex<Vec<Collected>>,
    errors: Mutex<Vec<String>>,
    empty_files: Mutex<Vec<String>>,
    empty_folders: Mutex<Vec<String>>,
    pending: AtomicUsize,
}

/// 보호 폴더 목록을 절대 경로로 정규화한다. 상대 경로는 현재 폴더,
/// 없으면 스캔 루트 기준으로 찾아보고, 어디에도 없으면 경고와 함께
/// 절대 경로로 바꿔 둔다. 조용히 무효가 되는 일이 없어야 한다.
/// 반환값은 (정규화된 폴더들, 경고 목록).
pub fn normalize_protected_folders(
    folders: &[String],
    roots: &[PathBuf],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for raw in folders {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest)
        } else if trimmed == "~" {
            PathBuf::from(std::env::var("HOME").unwrap_or_default())
        } else {
            PathBuf::from(trimmed)
        };
        let mut candidates: Vec<(PathBuf, bool)> = Vec::new(); // (경로, 스캔루트 기준인가)
        if expanded.is_absolute() {
            candidates.push((expanded.clone(), false));
        } else {
            if let Ok(cwd) = std::env::current_dir() {
                candidates.push((cwd.join(&expanded), false));
            }
            for root in roots {
                if root.is_dir() {
                    candidates.push((root.join(&expanded), true));
                }
            }
        }
        let mut resolved: Option<PathBuf> = None;
        for (cand, from_root) in &candidates {
            if let Ok(canon) = std::fs::canonicalize(cand) {
                if *from_root {
                    warnings.push(format!(
                        "보호 폴더 '{trimmed}'를 스캔 폴더 기준 {}(으)로 적용합니다. 절대 경로로 입력하면 확실합니다.",
                        canon.display()
                    ));
                }
                resolved = Some(canon);
                break;
            }
        }
        match resolved {
            Some(canon) => {
                if !out.contains(&canon) {
                    out.push(canon);
                }
            }
            None => {
                // 없는 폴더: 절대 경로로 정규화해 두되 적용 안 됨을 알린다.
                let abs = candidates
                    .first()
                    .map(|(c, _)| lexical_normalize(c))
                    .unwrap_or_else(|| expanded.clone());
                warnings.push(format!(
                    "보호 폴더가 없어 적용되지 않습니다: {trimmed} ({}). 절대 경로가 맞는지 확인하세요.",
                    abs.display()
                ));
                if !out.contains(&abs) {
                    out.push(abs);
                }
            }
        }
    }
    (out, warnings)
}

/// `.`/`..`를 파일시스템 접근 없이 정리한다.
fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 폴더(와 파일) 목록에서 파일을 병렬로 수집한다.
/// 반환값은 (파일 목록, 오류 목록). 빈 파일·빈 폴더는 내부에 보관되어
/// 다음 [`find_duplicates`] 결과의 `empty_files`/`empty_folders`에 실린다.
///
/// - 겹친 폴더(상위 폴더와 그 하위 폴더 동시 지정)는 canonical 경로로 dedup
/// - 같은 inode(하드링크)는 한 번만 수집(보호 폴더 쪽을 우선 유지)
/// - 심볼릭 링크는 따라가지 않는다
/// - 명시적으로 지정한 루트 파일/폴더 자체에는 숨김·제외 필터를 적용하지 않는다
pub fn collect(
    folders: &[String],
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> (Vec<FileEntry>, Vec<String>) {
    let mut errors: Vec<String> = Vec::new();

    // 루트 canonical dedup + 겹침 제거
    let mut roots: Vec<PathBuf> = Vec::new();
    for f in folders {
        match std::fs::canonicalize(f) {
            Ok(p) => roots.push(p),
            Err(e) => errors.push(format!("{f}: 읽을 수 없습니다 ({e})")),
        }
    }
    roots.sort();
    roots.dedup();
    if options.include_subfolders {
        let mut kept: Vec<PathBuf> = Vec::new();
        for r in roots {
            // 이미 담긴 상위 폴더 아래면 그 폴더 스캔에 포함된다.
            if kept.iter().any(|k: &PathBuf| k.is_dir() && r.starts_with(k)) {
                continue;
            }
            kept.push(r);
        }
        roots = kept;
    }

    let (protected, protected_warnings) =
        normalize_protected_folders(&options.protected_folders, &roots);
    errors.extend(protected_warnings);
    let extensions: HashSet<String> = options
        .extensions
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    let patterns: Vec<String> = options
        .exclude_patterns
        .iter()
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();

    let shared = CollectShared {
        entries: Mutex::new(Vec::new()),
        errors: Mutex::new(Vec::new()),
        empty_files: Mutex::new(Vec::new()),
        empty_folders: Mutex::new(Vec::new()),
        pending: AtomicUsize::new(roots.len()),
    };

    let (work_tx, work_rx) = mpsc::channel::<(PathBuf, bool)>();
    let work_rx = Mutex::new(work_rx);
    let (prog_tx, prog_rx) = mpsc::channel::<Progress>();
    for r in &roots {
        let _ = work_tx.send((r.clone(), true));
    }

    let workers = default_workers();
    std::thread::scope(|s| {
        for _ in 0..workers {
            let tx = work_tx.clone();
            let ptx = prog_tx.clone();
            let shared = &shared;
            let work_rx = &work_rx;
            let protected = &protected;
            let extensions = &extensions;
            let patterns = &patterns;
            s.spawn(move || {
                collect_worker(
                    tx, ptx, work_rx, shared, options, protected, extensions, patterns, cancel,
                );
            });
        }
        drop(work_tx);
        drop(prog_tx);
        // 진행 콜백은 메인 스레드에서만 부른다(&dyn Fn은 Sync가 아님).
        while let Ok(p) = prog_rx.recv() {
            progress(p);
        }
    });

    let mut collected = shared.entries.into_inner().unwrap_or_default();
    errors.extend(shared.errors.into_inner().unwrap_or_default());
    let mut empty_files = shared.empty_files.into_inner().unwrap_or_default();
    let mut empty_folders = shared.empty_folders.into_inner().unwrap_or_default();
    empty_files.sort();
    empty_files.dedup();
    empty_folders.sort();
    empty_folders.dedup();
    LAST_EMPTY.with(|c| *c.borrow_mut() = (empty_files, empty_folders));

    // 같은 경로 dedup(보호 표시된 쪽 우선)
    collected.sort_by(|a, b| {
        a.entry
            .path
            .cmp(&b.entry.path)
            .then(b.entry.protected.cmp(&a.entry.protected))
    });
    collected.dedup_by(|a, b| a.entry.path == b.entry.path);
    // 하드링크 dedup: 같은 (장치, inode)는 한 번만, 보호 폴더 쪽 우선
    collected.sort_by(|a, b| {
        b.entry
            .protected
            .cmp(&a.entry.protected)
            .then(a.entry.path.cmp(&b.entry.path))
    });
    let mut seen_inode: HashSet<(u64, u64)> = HashSet::new();
    collected.retain(|c| {
        if c.entry.inode == 0 {
            return true;
        }
        seen_inode.insert((c.dev, c.entry.inode))
    });
    let mut entries: Vec<FileEntry> = collected.into_iter().map(|c| c.entry).collect();
    entries.sort_by(|a, b| a.path.cmp(&b.path));

    progress(Progress {
        phase: "scan".into(),
        done: entries.len(),
        total: entries.len(),
        current: String::new(),
    });
    (entries, errors)
}

#[allow(clippy::too_many_arguments)]
fn collect_worker(
    tx: mpsc::Sender<(PathBuf, bool)>,
    ptx: mpsc::Sender<Progress>,
    work_rx: &Mutex<mpsc::Receiver<(PathBuf, bool)>>,
    shared: &CollectShared,
    options: &ScanOptions,
    protected: &[PathBuf],
    extensions: &HashSet<String>,
    patterns: &[String],
    cancel: &AtomicBool,
) {
    loop {
        if cancel.load(AtomicOrdering::Relaxed) {
            return;
        }
        // 수신 락을 오래 잡지 않도록 try_lock으로 경합을 피한다.
        let item = {
            let rx = match work_rx.try_lock() {
                Ok(r) => r,
                Err(std::sync::TryLockError::WouldBlock) => {
                    if shared.pending.load(AtomicOrdering::Relaxed) == 0 {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(std::sync::TryLockError::Poisoned(_)) => return,
            };
            rx.recv_timeout(Duration::from_millis(20))
        };
        match item {
            Ok((path, is_root)) => {
                collect_one(
                    &path, is_root, &tx, &ptx, shared, options, protected, extensions, patterns,
                    cancel,
                );
                shared.pending.fetch_sub(1, AtomicOrdering::Relaxed);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if shared.pending.load(AtomicOrdering::Relaxed) == 0 {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_one(
    path: &Path,
    is_root: bool,
    tx: &mpsc::Sender<(PathBuf, bool)>,
    ptx: &mpsc::Sender<Progress>,
    shared: &CollectShared,
    options: &ScanOptions,
    protected: &[PathBuf],
    extensions: &HashSet<String>,
    patterns: &[String],
    cancel: &AtomicBool,
) {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) => {
            if let Ok(mut errs) = shared.errors.lock() {
                errs.push(format!("{}: 읽을 수 없습니다 ({e})", path.display()));
            }
            return;
        }
    };
    if meta.file_type().is_symlink() {
        return; // 심볼릭 링크는 따라가지 않는다
    }
    if meta.is_file() {
        // 명시 지정한 루트 파일은 필터를 적용하지 않는다.
        push_file(path, &meta, shared, options, protected, extensions, patterns, is_root);
        return;
    }
    if !meta.is_dir() {
        if let Ok(mut errs) = shared.errors.lock() {
            errs.push(format!(
                "{}: 특수 파일(FIFO 등)이라 건너뜁니다",
                path.display()
            ));
        }
        return;
    }
    let rd = match std::fs::read_dir(path) {
        Ok(r) => r,
        Err(e) => {
            if let Ok(mut errs) = shared.errors.lock() {
                errs.push(format!("{}: 폴더를 읽을 수 없습니다 ({e})", path.display()));
            }
            return;
        }
    };
    let children: Vec<_> = rd.collect();
    if children.is_empty() {
        if let Ok(mut v) = shared.empty_folders.lock() {
            v.push(path.to_string_lossy().into_owned());
        }
    }
    for item in children {
        if cancel.load(AtomicOrdering::Relaxed) {
            return;
        }
        let item = match item {
            Ok(i) => i,
            Err(e) => {
                if let Ok(mut errs) = shared.errors.lock() {
                    errs.push(format!("{}: 항목을 읽을 수 없습니다 ({e})", path.display()));
                }
                continue;
            }
        };
        let child = item.path();
        let name = item.file_name().to_string_lossy().into_owned();
        let ftype = match item.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ftype.is_symlink() {
            continue;
        }
        if ftype.is_dir() {
            if !options.include_subfolders {
                continue;
            }
            if !options.include_hidden && is_hidden_name(&name) {
                continue;
            }
            if excluded(&child, &name, patterns) {
                continue;
            }
            shared.pending.fetch_add(1, AtomicOrdering::Relaxed);
            if tx.send((child, false)).is_err() {
                shared.pending.fetch_sub(1, AtomicOrdering::Relaxed);
            }
        } else if ftype.is_file() {
            if !options.include_hidden && is_hidden_name(&name) {
                continue;
            }
            match item.metadata() {
                Ok(md) => push_file(
                    &child, &md, shared, options, protected, extensions, patterns, false,
                ),
                Err(e) => {
                    if let Ok(mut errs) = shared.errors.lock() {
                        errs.push(format!("{}: 정보를 읽을 수 없습니다 ({e})", child.display()));
                    }
                }
            }
        } else {
            // FIFO/소켓/장치: 열면 멈출 수 있어 건너뛰고 알린다.
            if let Ok(mut errs) = shared.errors.lock() {
                errs.push(format!(
                    "{}: 특수 파일(FIFO 등)이라 건너뜁니다",
                    child.display()
                ));
            }
        }
    }
    let done = shared.entries.lock().map(|v| v.len()).unwrap_or(0);
    let _ = ptx.send(Progress {
        phase: "scan".into(),
        done,
        total: 0,
        current: path.to_string_lossy().into_owned(),
    });
}

#[allow(clippy::too_many_arguments)]
fn push_file(
    path: &Path,
    meta: &std::fs::Metadata,
    shared: &CollectShared,
    options: &ScanOptions,
    protected: &[PathBuf],
    extensions: &HashSet<String>,
    patterns: &[String],
    bypass_filters: bool,
) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size = meta.len();
    let modified = mtime_secs(meta);
    // 빈 파일 목록은 min_size와 무관하게 모은다(나머지 필터는 적용).
    if size == 0
        && (bypass_filters
            || passes_filters(path, &name, size, modified, options, extensions, patterns, true))
    {
        if let Ok(mut v) = shared.empty_files.lock() {
            v.push(path.to_string_lossy().into_owned());
        }
    }
    if !bypass_filters
        && !passes_filters(path, &name, size, modified, options, extensions, patterns, false)
    {
        return;
    }
    let (modified_nanos, ctime, ctime_nanos) = {
        let (_, nanos) = mtime_parts(meta);
        let (ct, ctn) = ctime_parts(meta);
        (nanos, ct, ctn)
    };
    let entry = FileEntry {
        path: path.to_string_lossy().into_owned(),
        name,
        size,
        modified,
        modified_nanos,
        ctime,
        ctime_nanos,
        inode: inode_of(meta),
        dev: dev_of(meta),
        protected: protected.iter().any(|p| path.starts_with(p)),
        width: None,
        height: None,
    };
    if let Ok(mut v) = shared.entries.lock() {
        v.push(Collected {
            entry,
            dev: dev_of(meta),
        });
    }
}

// ---------------------------------------------------------- 중복 찾기

/// FileEntry 목록에 병렬 맵을 돌리면서 진행 상황을 메인 스레드에서 보고.
fn parallel_entries<R, F>(
    items: &[FileEntry],
    phase: &str,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
    f: F,
) -> Vec<Option<R>>
where
    R: Send,
    F: Fn(&FileEntry) -> R + Sync,
{
    let total = items.len();
    let done = AtomicUsize::new(0);
    let current = Mutex::new(String::new());
    let results = std::thread::scope(|s| {
        let done_ref = &done;
        let current_ref = &current;
        let f_ref = &f;
        let handle = s.spawn(move || {
            parallel_map(items, default_workers(), cancel, |e| {
                if let Ok(mut c) = current_ref.lock() {
                    *c = e.path.clone();
                }
                let r = f_ref(e);
                done_ref.fetch_add(1, AtomicOrdering::Relaxed);
                r
            })
        });
        while !handle.is_finished() {
            progress(Progress {
                phase: phase.into(),
                done: done.load(AtomicOrdering::Relaxed),
                total,
                current: current.lock().map(|c| c.clone()).unwrap_or_default(),
            });
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.join().unwrap_or_default()
    });
    progress(Progress {
        phase: phase.into(),
        done: done.load(AtomicOrdering::Relaxed),
        total,
        current: String::new(),
    });
    results
}

pub fn find_duplicates(
    entries: Vec<FileEntry>,
    mode: ScanMode,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> ScanResult {
    let scanned_files = entries.len();
    let scanned_bytes: u64 = entries.iter().map(|e| e.size).sum();
    let (stash_empty_files, empty_folders) = take_last_empty();
    let mut empty_files: Vec<String> = entries
        .iter()
        .filter(|e| e.size == 0)
        .map(|e| e.path.clone())
        .collect();
    empty_files.extend(stash_empty_files);
    empty_files.sort();
    empty_files.dedup();

    let mut errors: Vec<String> = Vec::new();
    let mut groups: Vec<DupeGroup> = match mode {
        ScanMode::Hash => find_by_hash(entries, options, cancel, progress, &mut errors),
        ScanMode::Name => find_by_name(entries),
        ScanMode::SimilarPhoto => find_similar_photo(entries, options, cancel, progress, &mut errors),
    };

    for g in &mut groups {
        g.files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    groups.sort_by(|a, b| b.wasted.cmp(&a.wasted).then(a.key.cmp(&b.key)));
    for (i, g) in groups.iter_mut().enumerate() {
        g.id = i;
    }
    let duplicate_files: usize = groups.iter().map(|g| g.files.len().saturating_sub(1)).sum();
    let wasted_bytes: u64 = groups.iter().map(|g| g.wasted).sum();
    errors.sort();
    errors.dedup();
    ScanResult {
        groups,
        scanned_files,
        scanned_bytes,
        duplicate_files,
        wasted_bytes,
        cancelled: cancel.load(AtomicOrdering::Relaxed),
        errors,
        empty_files,
        empty_folders,
    }
}

fn find_by_hash(
    entries: Vec<FileEntry>,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
    errors: &mut Vec<String>,
) -> Vec<DupeGroup> {
    let mut groups: Vec<DupeGroup> = Vec::new();

    // 0바이트: include_empty일 때만 그룹으로 만든다.
    let (empty, rest): (Vec<FileEntry>, Vec<FileEntry>) =
        entries.into_iter().partition(|e| e.size == 0);
    if options.include_empty && empty.len() > 1 {
        groups.push(DupeGroup {
            id: 0,
            key: "empty".into(),
            size: 0,
            files: empty,
            wasted: 0,
            similarity: None,
        });
    }

    // 1단계: 크기 그룹
    let mut by_size: HashMap<u64, Vec<FileEntry>> = HashMap::new();
    for e in rest {
        by_size.entry(e.size).or_default().push(e);
    }
    let candidates: Vec<FileEntry> = by_size
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    if candidates.is_empty() {
        return groups;
    }

    // 2단계: 샘플 해시(병렬)
    let sampled = parallel_entries(&candidates, "sample", cancel, progress, |e| {
        sample_hash(Path::new(&e.path), e.size)
            .map_err(|err| format!("{}: 샘플 해시를 읽을 수 없습니다 ({err})", e.path))
    });
    let mut by_sample: HashMap<(u64, String), Vec<FileEntry>> = HashMap::new();
    for (entry, result) in candidates.into_iter().zip(sampled) {
        match result {
            Some(Ok(h)) => by_sample.entry((entry.size, h)).or_default().push(entry),
            Some(Err(msg)) => errors.push(msg),
            None => {} // 취소로 시작하지 않음
        }
    }
    let finalists: Vec<FileEntry> = by_sample
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    if finalists.is_empty() {
        return groups;
    }

    // 3단계: 전체 BLAKE3(병렬, 해시 캐시 사용/저장)
    let cache = Mutex::new(HashCache::load());
    let hashed = parallel_entries(&finalists, "hash", cancel, progress, |e| {
        let path = Path::new(&e.path);
        let stamp = FileStamp {
            size: e.size,
            mtime: e.modified,
            mtime_nanos: e.modified_nanos,
            ctime: e.ctime,
            ctime_nanos: e.ctime_nanos,
            inode: e.inode,
            dev: e.dev,
        };
        if let Ok(c) = cache.lock() {
            if let Some(h) = c.get(path, &stamp) {
                return Ok(h);
            }
        }
        match hash_file_blake3(path) {
            Ok(h) => {
                if let Ok(mut c) = cache.lock() {
                    c.put(path, &stamp, h.clone());
                }
                Ok(h)
            }
            Err(err) => Err(format!("{}: 해시를 읽을 수 없습니다 ({err})", e.path)),
        }
    });
    if let Ok(c) = cache.lock() {
        c.save();
    }

    let mut by_hash: HashMap<(u64, String), Vec<FileEntry>> = HashMap::new();
    for (entry, result) in finalists.into_iter().zip(hashed) {
        match result {
            Some(Ok(h)) => by_hash.entry((entry.size, h)).or_default().push(entry),
            Some(Err(msg)) => errors.push(msg),
            None => {}
        }
    }
    for ((size, key), files) in by_hash {
        if files.len() > 1 {
            let wasted = size.saturating_mul(files.len() as u64 - 1);
            groups.push(DupeGroup {
                id: 0,
                key,
                size,
                files,
                wasted,
                similarity: None,
            });
        }
    }
    groups
}

fn find_by_name(entries: Vec<FileEntry>) -> Vec<DupeGroup> {
    let mut by_name: HashMap<String, Vec<FileEntry>> = HashMap::new();
    for e in entries {
        by_name.entry(e.name.to_lowercase()).or_default().push(e);
    }
    let mut groups = Vec::new();
    for (key, files) in by_name {
        if files.len() > 1 {
            let size = files.iter().map(|f| f.size).max().unwrap_or(0);
            // 낭비 용량 = 합계 - 남길 1개(가장 큰 파일). 기존 코드는
            // 정렬 전 첫 파일 크기를 빼서 값이 틀렸다.
            let total: u64 = files.iter().map(|f| f.size).sum();
            let wasted = total.saturating_sub(size);
            groups.push(DupeGroup {
                id: 0,
                key,
                size,
                files,
                wasted,
                similarity: None,
            });
        }
    }
    groups
}

// ---------------------------------------------------------- 유사 사진

const IMAGE_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "bmp", "webp"];

struct PhotoInfo {
    entry: FileEntry,
    dhash: u64,
    ahash: u64,
    /// 평균 RGB. 단색 사진은 dHash/aHash가 색과 무관하게 같아지므로
    /// (검정=흰색=빨강) 평균 색 거리로 한 번 더 거른다.
    mean_rgb: [f64; 3],
}

fn mean_rgb(img: &image::DynamicImage) -> [f64; 3] {
    let small = img
        .resize_exact(16, 16, image::imageops::FilterType::Triangle)
        .to_rgb8();
    let mut sum = [0f64; 3];
    for p in small.pixels() {
        for c in 0..3 {
            sum[c] += p.0[c] as f64;
        }
    }
    let n = (16 * 16) as f64;
    [sum[0] / n, sum[1] / n, sum[2] / n]
}

fn dhash_of(img: &image::DynamicImage) -> u64 {
    let small = img
        .resize_exact(9, 8, image::imageops::FilterType::Triangle)
        .to_luma8();
    let mut bits = 0u64;
    for y in 0..8u32 {
        for x in 0..8u32 {
            bits <<= 1;
            if small.get_pixel(x, y).0[0] > small.get_pixel(x + 1, y).0[0] {
                bits |= 1;
            }
        }
    }
    bits
}

fn ahash_of(img: &image::DynamicImage) -> u64 {
    let small = img
        .resize_exact(8, 8, image::imageops::FilterType::Triangle)
        .to_luma8();
    let sum: u32 = small.pixels().map(|p| p.0[0] as u32).sum();
    let mean = sum / 64;
    let mut bits = 0u64;
    for p in small.pixels() {
        bits <<= 1;
        if p.0[0] as u32 >= mean {
            bits |= 1;
        }
    }
    bits
}

fn find_similar_photo(
    entries: Vec<FileEntry>,
    options: &ScanOptions,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
    errors: &mut Vec<String>,
) -> Vec<DupeGroup> {
    // 이미지 확장자만 디코딩 시도(그 외 파일은 오류로 치지 않는다).
    let images: Vec<FileEntry> = entries
        .into_iter()
        .filter(|e| {
            Path::new(&e.name)
                .extension()
                .map(|x| IMAGE_EXTS.contains(&x.to_string_lossy().to_lowercase().as_str()))
                .unwrap_or(false)
        })
        .collect();

    let decoded = parallel_entries(&images, "photo", cancel, progress, |e| {
        let img = read_regular_file(Path::new(&e.path))
            .map_err(|err| format!("{}: 이미지를 읽을 수 없습니다 ({err})", e.path))
            .and_then(|bytes| {
                image::ImageReader::new(Cursor::new(bytes))
                    .with_guessed_format()
                    .map_err(|err| format!("{}: 이미지를 디코딩할 수 없습니다 ({err})", e.path))
            })
            .and_then(|r| {
                r.decode()
                    .map_err(|err| format!("{}: 이미지를 디코딩할 수 없습니다 ({err})", e.path))
            })?;
        // 휴대전화 사진의 EXIF 방향을 적용하고 투명 영역을 흰 배경에
        // 합성한 뒤 해시해야 표시 모습이 같은 사진이 묶인다.
        let img = flatten_alpha_white(&orient_image(
            img,
            exif_orientation(Path::new(&e.path)),
        ));
        use image::GenericImageView;
        let (w, h) = img.dimensions();
        let mut entry = e.clone();
        entry.width = Some(w);
        entry.height = Some(h);
        // EXIF 촬영일이 있으면 modified에 반영해 화면에 표시되게 한다.
        if let Some(ts) = exif_datetime_epoch(Path::new(&e.path)) {
            entry.modified = ts;
        }
        Ok(PhotoInfo {
            dhash: dhash_of(&img),
            ahash: ahash_of(&img),
            mean_rgb: mean_rgb(&img),
            entry,
        })
    });

    let mut photos: Vec<PhotoInfo> = Vec::new();
    for result in decoded {
        match result {
            Some(Ok(p)) => photos.push(p),
            Some(Err(msg)) => errors.push(msg),
            None => {}
        }
    }
    let n = photos.len();
    if n < 2 {
        return Vec::new();
    }

    let similarity = if options.similarity == 0 {
        90
    } else {
        options.similarity.min(100)
    };
    // dHash 64비트 기준 허용 해밍 거리. aHash는 조금 느슨하게 본다.
    let max_d = ((100 - similarity) as f64 * 64.0 / 100.0).round() as u32;
    // 평균 색 허용 차이(채널 평균 절대차). 유사도 90이면 약 25,
    // 밝기만 살짝 바뀐 사진은 통과하고 단색끼리는 걸러진다.
    let max_color = ((100 - similarity) as f64 * 2.55).max(6.0);
    let similar = |a: &PhotoInfo, b: &PhotoInfo| -> bool {
        let color_diff = (0..3)
            .map(|c| (a.mean_rgb[c] - b.mean_rgb[c]).abs())
            .sum::<f64>()
            / 3.0;
        (a.dhash ^ b.dhash).count_ones() <= max_d
            && (a.ahash ^ b.ahash).count_ones() <= max_d + 8
            && color_diff <= max_color
    };

    // union-find
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let union = |parent: &mut Vec<usize>, a: usize, b: usize| {
        let (ra, rb) = (find(parent, a), find(parent, b));
        if ra != rb {
            parent[rb] = ra;
        }
    };

    if max_d < 32 {
        // 밴딩: 거리 max_d 이내인 두 해시는 max_d+1개 밴드 중
        // 최소 하나가 완전히 같다(비둘기집). 후보 쌍만 비교한다.
        let bands = (max_d + 1) as usize;
        let band_key = |hash: u64, b: usize| -> (usize, u64) {
            let start = b * 64 / bands;
            let end = (b + 1) * 64 / bands;
            let width = end - start;
            let mask = if width >= 64 { u64::MAX } else { (1u64 << width) - 1 };
            (b, (hash >> start) & mask)
        };
        let mut buckets: HashMap<(usize, u64), Vec<usize>> = HashMap::new();
        for (i, p) in photos.iter().enumerate() {
            for b in 0..bands {
                buckets.entry(band_key(p.dhash, b)).or_default().push(i);
            }
        }
        for i in 0..n {
            if cancel.load(AtomicOrdering::Relaxed) {
                break;
            }
            let mut candidates: HashSet<usize> = HashSet::new();
            for b in 0..bands {
                if let Some(js) = buckets.get(&band_key(photos[i].dhash, b)) {
                    for &j in js {
                        if j > i {
                            candidates.insert(j);
                        }
                    }
                }
            }
            for j in candidates {
                if similar(&photos[i], &photos[j]) {
                    union(&mut parent, i, j);
                }
            }
        }
    } else {
        // 임계값이 매우 느슨하면 밴딩이 무의미해 전 쌍 비교.
        'outer: for i in 0..n {
            for j in (i + 1)..n {
                if cancel.load(AtomicOrdering::Relaxed) {
                    break 'outer;
                }
                if similar(&photos[i], &photos[j]) {
                    union(&mut parent, i, j);
                }
            }
        }
    }

    let mut by_root: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        by_root.entry(r).or_default().push(i);
    }

    let mut groups = Vec::new();
    for idxs in by_root.into_values() {
        if idxs.len() < 2 {
            continue;
        }
        // 그룹 평균 유사도(큰 그룹은 첫 파일 기준으로만 계산)
        let mut score_sum = 0.0f64;
        let mut score_cnt = 0usize;
        let pair_score = |a: &PhotoInfo, b: &PhotoInfo| -> f64 {
            let d = (a.dhash ^ b.dhash).count_ones() + (a.ahash ^ b.ahash).count_ones();
            100.0 * (1.0 - d as f64 / 128.0)
        };
        if idxs.len() <= 200 {
            for a in 0..idxs.len() {
                for b in (a + 1)..idxs.len() {
                    score_sum += pair_score(&photos[idxs[a]], &photos[idxs[b]]);
                    score_cnt += 1;
                }
            }
        } else {
            for &j in idxs.iter().skip(1) {
                score_sum += pair_score(&photos[idxs[0]], &photos[j]);
                score_cnt += 1;
            }
        }
        let avg = if score_cnt > 0 {
            score_sum / score_cnt as f64
        } else {
            100.0
        };
        let files: Vec<FileEntry> = idxs.iter().map(|&i| photos[i].entry.clone()).collect();
        let size = files.iter().map(|f| f.size).max().unwrap_or(0);
        let total: u64 = files.iter().map(|f| f.size).sum();
        groups.push(DupeGroup {
            id: 0,
            key: format!("similar:{:016x}", photos[idxs[0]].dhash),
            size,
            wasted: total.saturating_sub(size),
            files,
            similarity: Some(avg),
        });
    }
    groups
}

/// JPEG EXIF에서 촬영일(DateTimeOriginal, 없으면 DateTime)을 epoch 초로.
/// 간단 파서라 실패하면 None. 시간대 정보가 없어 UTC로 해석한다.
fn exif_datetime_epoch(path: &Path) -> Option<i64> {
    use std::io::Read;
    let mut f = open_regular_file(path).ok()?;
    let mut buf = vec![0u8; 512 * 1024];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return None; // JPEG 아님
    }
    let mut pos = 2usize;
    while pos + 4 <= buf.len() {
        if buf[pos] != 0xFF {
            return None;
        }
        let marker = buf[pos + 1];
        if marker == 0xDA {
            return None; // SOS: 메타데이터 끝
        }
        let seg_len = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]) as usize;
        if seg_len < 2 || pos + 2 + seg_len > buf.len() + 2 {
            return None;
        }
        let data_start = pos + 4;
        let data_end = (pos + 2 + seg_len).min(buf.len());
        if marker == 0xE1 && buf.get(data_start..data_start + 6) == Some(b"Exif\0\0".as_slice()) {
            return parse_tiff_datetime(buf.get(data_start + 6..data_end)?);
        }
        pos += 2 + seg_len;
    }
    None
}

fn parse_tiff_datetime(tiff: &[u8]) -> Option<i64> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let b = tiff.get(off..off + 2)?;
        Some(if little {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let b = tiff.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    // IFD 항목: (태그, 타입, 개수, 값 필드 위치)
    let read_ifd = |off: usize| -> Option<Vec<(u16, u16, u32, usize)>> {
        let count = u16_at(off)? as usize;
        let mut out = Vec::new();
        for i in 0..count {
            let e = off + 2 + i * 12;
            out.push((u16_at(e)?, u16_at(e + 2)?, u32_at(e + 4)?, e + 8));
        }
        Some(out)
    };
    let ascii_at = |count: u32, value_pos: usize| -> Option<String> {
        let len = count as usize;
        let start = if len <= 4 {
            value_pos
        } else {
            u32_at(value_pos)? as usize
        };
        let bytes = tiff.get(start..start + len)?;
        Some(
            String::from_utf8_lossy(bytes)
                .trim_end_matches('\0')
                .trim()
                .to_string(),
        )
    };
    let ifd0 = read_ifd(u32_at(4)? as usize)?;
    // Exif IFD의 DateTimeOriginal(0x9003) 우선
    if let Some((_, _, _, vpos)) = ifd0.iter().find(|(tag, _, _, _)| *tag == 0x8769) {
        if let Some(exif_ifd) = u32_at(*vpos).and_then(|o| read_ifd(o as usize)) {
            if let Some((_, ty, count, vpos)) =
                exif_ifd.iter().find(|(tag, _, _, _)| *tag == 0x9003)
            {
                if *ty == 2 {
                    if let Some(s) = ascii_at(*count, *vpos) {
                        if let Some(ts) = parse_exif_date(&s) {
                            return Some(ts);
                        }
                    }
                }
            }
        }
    }
    // IFD0 DateTime(0x0132)
    if let Some((_, ty, count, vpos)) = ifd0.iter().find(|(tag, _, _, _)| *tag == 0x0132) {
        if *ty == 2 {
            if let Some(s) = ascii_at(*count, *vpos) {
                return parse_exif_date(&s);
            }
        }
    }
    None
}

fn parse_exif_date(s: &str) -> Option<i64> {
    // "YYYY:MM:DD HH:MM:SS"
    let parts: Vec<&str> = s.split(|c| c == ':' || c == ' ').collect();
    if parts.len() != 6 {
        return None;
    }
    let v: Vec<i64> = parts.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (y, mo, d, h, mi, sec) = (v[0], v[1], v[2], v[3], v[4], v[5]);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // days-from-civil (Howard Hinnant)
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + sec)
}

// ---------------------------------------------------------- 남길 규칙

struct PreparedKeep {
    regex: Option<regex::Regex>,
    priority: Vec<String>,
}

fn prepare_keep(rule: KeepRule, options: &ScanOptions) -> PreparedKeep {
    let regex = if rule == KeepRule::RegexMatch && !options.keep_regex.is_empty() {
        regex::Regex::new(&options.keep_regex).ok()
    } else {
        None
    };
    let priority = if rule == KeepRule::FolderPriority {
        options
            .keep_folder_priority
            .iter()
            .map(|p| {
                std::fs::canonicalize(p)
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| p.trim_end_matches('/').to_string())
            })
            .collect()
    } else {
        Vec::new()
    };
    PreparedKeep { regex, priority }
}

fn folder_rank(path: &str, priority: &[String]) -> usize {
    for (i, folder) in priority.iter().enumerate() {
        if path == folder
            || path
                .strip_prefix(folder.as_str())
                .map(|rest| rest.starts_with('/'))
                .unwrap_or(false)
        {
            return i;
        }
    }
    priority.len()
}

/// 복사본 이름 표시가 많을수록 큰 값. 원본 이름이 가장 작다.
fn original_penalty(name: &str) -> u32 {
    let lower = name.to_lowercase();
    let mut penalty = 0u32;
    if lower.contains("복사") || lower.contains("사본") {
        penalty += 2;
    }
    if lower.contains("copy") {
        penalty += 2;
    }
    // " (1)", " (12)" 형태
    let bytes: Vec<char> = lower.chars().collect();
    for i in 0..bytes.len() {
        if bytes[i] == '(' && i > 0 && bytes[i - 1] == ' ' {
            let mut j = i + 1;
            let mut digits = 0;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
                digits += 1;
            }
            if digits > 0 && j < bytes.len() && bytes[j] == ')' {
                penalty += 1;
                break;
            }
        }
    }
    penalty
}

/// a가 b보다 남기기에 좋으면 Less.
fn keep_order(a: &FileEntry, b: &FileEntry, rule: KeepRule, prep: &PreparedKeep) -> Ordering {
    // 보호 폴더 파일이 항상 우선한다.
    match b.protected.cmp(&a.protected) {
        Ordering::Equal => {}
        ord => return ord,
    }
    let ord = match rule {
        KeepRule::Oldest => a.modified.cmp(&b.modified),
        KeepRule::Newest => b.modified.cmp(&a.modified),
        KeepRule::ShortestPath => a.path.len().cmp(&b.path.len()),
        KeepRule::FolderPriority => folder_rank(&a.path, &prep.priority)
            .cmp(&folder_rank(&b.path, &prep.priority))
            .then(a.path.len().cmp(&b.path.len())),
        KeepRule::RegexMatch => {
            let ma = prep
                .regex
                .as_ref()
                .map(|r| r.is_match(&a.path))
                .unwrap_or(false);
            let mb = prep
                .regex
                .as_ref()
                .map(|r| r.is_match(&b.path))
                .unwrap_or(false);
            mb.cmp(&ma).then(a.path.len().cmp(&b.path.len()))
        }
        KeepRule::HighestResolution => {
            let pa = a.width.unwrap_or(0) as u64 * a.height.unwrap_or(0) as u64;
            let pb = b.width.unwrap_or(0) as u64 * b.height.unwrap_or(0) as u64;
            pb.cmp(&pa).then(b.size.cmp(&a.size))
        }
        KeepRule::OriginalName => original_penalty(&a.name)
            .cmp(&original_penalty(&b.name))
            .then(a.name.len().cmp(&b.name.len())),
    };
    ord.then(a.path.len().cmp(&b.path.len()))
        .then(a.path.cmp(&b.path))
}

fn keep_index_prepared(
    files: &[FileEntry],
    rule: KeepRule,
    prep: &PreparedKeep,
) -> usize {
    let mut best = 0usize;
    for i in 1..files.len() {
        if keep_order(&files[i], &files[best], rule, prep) == Ordering::Less {
            best = i;
        }
    }
    best
}

/// 그룹에서 남길 파일의 인덱스. 보호 폴더 파일이 있으면 그중에서 고른다.
pub fn keep_index(files: &[FileEntry], rule: KeepRule, options: &ScanOptions) -> usize {
    if files.is_empty() {
        return 0;
    }
    let prep = prepare_keep(rule, options);
    keep_index_prepared(files, rule, &prep)
}

/// 자동 선택: 그룹마다 남길 1개를 빼고 나머지를 고른다.
/// 보호 파일은 절대 선택하지 않으며, 그룹마다 최소 1개는 남는다.
pub fn auto_select(groups: &[DupeGroup], rule: KeepRule, options: &ScanOptions) -> Vec<String> {
    let prep = prepare_keep(rule, options);
    let mut out = Vec::new();
    for g in groups {
        if g.files.len() < 2 {
            continue;
        }
        let keep = keep_index_prepared(&g.files, rule, &prep);
        for (i, f) in g.files.iter().enumerate() {
            if i != keep && !f.protected {
                out.push(f.path.clone());
            }
        }
    }
    out
}

// ---------------------------------------------------------- 파일 작업

fn record_history(action: &str, detail: String, ok: bool, pairs: Vec<(String, String)>) {
    append_history(&HistoryEntry {
        ts: now_secs(),
        tool: "dupe".into(),
        action: action.into(),
        detail,
        ok,
        pairs,
    });
}

/// 휴지통으로 보낸다(영구 삭제 없음).
///
/// `expected`에 경로별 (크기, mtime, 해시)가 있으면 삭제 직전에 다시
/// 확인하고, 바뀌었으면 지우지 않고 실패로 기록한다. 해시는 BLAKE3를
/// 먼저 대조하고, 다르면 SHA-256도 대조한다(둘 다 64자리 hex라 구분 불가).
/// `expected`가 비어 있거나 해당 경로가 없으면 재확인을 생략한다.
pub fn trash_files(
    paths: &[String],
    expected: &HashMap<String, (u64, i64, String)>,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> OpResult {
    let mut r = OpResult::default();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if cancel.load(AtomicOrdering::Relaxed) {
            r.cancelled = true;
            break;
        }
        progress(Progress {
            phase: "trash".into(),
            done: i,
            total: paths.len(),
            current: p.clone(),
        });
        if let Some((want_size, want_mtime, want_hash)) = expected.get(p) {
            match verify_unchanged(Path::new(p), *want_size, *want_mtime, want_hash) {
                Ok(()) => {}
                Err(msg) => {
                    r.failed.push(format!("{p}: {msg}"));
                    continue;
                }
            }
        }
        match trash_one_dest(Path::new(p)) {
            Ok((size, dest)) => {
                r.done += 1;
                r.freed_bytes += size;
                r.done_paths.push(p.clone());
                // 되돌리기용으로 실제 휴지통 위치를 기록한다.
                // 위치를 못 찾으면 쌍을 남기지 않는다(엉뚱한 파일을
                // 되돌리는 사고 방지).
                if let Some(dest) = dest {
                    pairs.push((p.clone(), dest.to_string_lossy().into_owned()));
                }
            }
            Err(e) => r.failed.push(format!("{p}: 휴지통으로 보낼 수 없습니다 ({e})")),
        }
    }
    progress(Progress {
        phase: "trash".into(),
        done: r.done + r.failed.len(),
        total: paths.len(),
        current: String::new(),
    });
    if r.done > 0 || !r.failed.is_empty() {
        record_history(
            "trash",
            format!(
                "중복 파일 {}개를 휴지통으로 보냈습니다 (실패 {}개, 확보 {}바이트)",
                r.done,
                r.failed.len(),
                r.freed_bytes
            ),
            r.failed.is_empty() && !r.cancelled,
            pairs,
        );
    }
    r
}

fn verify_unchanged(
    path: &Path,
    want_size: u64,
    want_mtime: i64,
    want_hash: &str,
) -> Result<(), String> {
    let md = std::fs::metadata(path)
        .map_err(|e| format!("파일을 확인할 수 없어 지우지 않았습니다 ({e})"))?;
    if md.len() != want_size {
        return Err(format!(
            "스캔 뒤 크기가 바뀌어 지우지 않았습니다 ({} -> {}바이트)",
            want_size,
            md.len()
        ));
    }
    if want_mtime != 0 && mtime_secs(&md) != want_mtime {
        return Err("스캔 뒤 수정 시간이 바뀌어 지우지 않았습니다".into());
    }
    // 그룹 키가 해시가 아닌 모드(같은 이름/비슷한 사진/빈 파일)에서는
    // 키가 "similar:..." 같은 문자열이라 해시 대조를 하면 항상 실패한다.
    // 64자리 hex일 때만 해시로 본다.
    let want_hash = if want_hash.len() == 64
        && want_hash.chars().all(|c| c.is_ascii_hexdigit())
    {
        want_hash
    } else {
        ""
    };
    if !want_hash.is_empty() {
        let blake = hash_file_blake3(path)
            .map_err(|e| format!("해시를 확인할 수 없어 지우지 않았습니다 ({e})"))?;
        if blake != want_hash {
            // 옛 그룹 키(SHA-256)일 수 있어 한 번 더 대조한다.
            let sha = hash_file_sha256(path)
                .map_err(|e| format!("해시를 확인할 수 없어 지우지 않았습니다 ({e})"))?;
            if sha != want_hash {
                return Err("스캔 뒤 내용이 바뀌어 지우지 않았습니다 (해시 불일치)".into());
            }
        }
    }
    Ok(())
}

/// 목적지 폴더로 이동한다. 이름이 겹치면 `이름 (2).확장자` 식으로 번호를 붙인다.
pub fn move_files(
    paths: &[String],
    dest_dir: &str,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> OpResult {
    let mut r = OpResult::default();
    let dest = PathBuf::from(dest_dir);
    if let Err(e) = std::fs::create_dir_all(&dest) {
        r.failed
            .push(format!("{dest_dir}: 목적지 폴더를 만들 수 없습니다 ({e})"));
        return r;
    }
    let dest_canon = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
    let mut pairs: Vec<(String, String)> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        if cancel.load(AtomicOrdering::Relaxed) {
            r.cancelled = true;
            break;
        }
        progress(Progress {
            phase: "move".into(),
            done: i,
            total: paths.len(),
            current: p.clone(),
        });
        let src = Path::new(p);
        let size = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        // 이미 목적지 폴더에 있는 파일은 그대로 둔다(성공으로 처리).
        let src_canon = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
        if src_canon.parent() == Some(dest_canon.as_path())
            && src_canon.file_name().map(|n| n.to_string_lossy().into_owned())
                == Some(name.clone())
        {
            r.done += 1;
            r.done_paths.push(p.clone());
            continue;
        }
        let mut target = dest.join(&name);
        let mut n = 2;
        while target.symlink_metadata().is_ok() {
            let stem = Path::new(&name)
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone());
            let ext = Path::new(&name)
                .extension()
                .map(|s| format!(".{}", s.to_string_lossy()))
                .unwrap_or_default();
            target = dest.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        match crate::common::move_file(src, &target) {
            Ok(()) => {
                r.done += 1;
                r.freed_bytes += size;
                r.done_paths.push(p.clone());
                pairs.push((p.clone(), target.to_string_lossy().into_owned()));
            }
            Err(e) => r.failed.push(format!("{p}: 이동할 수 없습니다 ({e})")),
        }
    }
    progress(Progress {
        phase: "move".into(),
        done: r.done + r.failed.len(),
        total: paths.len(),
        current: String::new(),
    });
    if r.done > 0 || !r.failed.is_empty() {
        record_history(
            "move",
            format!(
                "중복 파일 {}개를 {}(으)로 이동했습니다 (실패 {}개)",
                r.done,
                dest_dir,
                r.failed.len()
            ),
            r.failed.is_empty() && !r.cancelled,
            pairs,
        );
    }
    r
}

/// 중복 파일을 지우는 대신 남길 파일의 하드링크로 교체한다.
/// 같은 파일시스템에서만 가능하고, 내용이 실제로 같은지 해시로 확인한 뒤
/// 임시 이름으로 링크를 만들고 rename으로 원자적으로 바꾼다.
/// 실패하면 원본 중복 파일을 그대로 둔다.
pub fn replace_with_hardlink(keep: &str, dupes: &[String]) -> OpResult {
    let mut r = OpResult::default();
    let keep_path = Path::new(keep);
    let keep_meta = match std::fs::metadata(keep_path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            r.failed.push(format!("{keep}: 남길 대상이 파일이 아닙니다"));
            return r;
        }
        Err(e) => {
            r.failed
                .push(format!("{keep}: 남길 파일을 읽을 수 없습니다 ({e})"));
            return r;
        }
    };
    let keep_hash = match hash_file_blake3(keep_path) {
        Ok(h) => h,
        Err(e) => {
            r.failed
                .push(format!("{keep}: 남길 파일 해시를 읽을 수 없습니다 ({e})"));
            return r;
        }
    };
    let keep_canon = std::fs::canonicalize(keep_path).unwrap_or_else(|_| keep_path.to_path_buf());
    let pairs: Vec<(String, String)> = Vec::new(); // 되돌리기 쌍 없음(위 주석 참고)

    for (i, dupe) in dupes.iter().enumerate() {
        let dupe_path = Path::new(dupe);
        let dupe_canon =
            std::fs::canonicalize(dupe_path).unwrap_or_else(|_| dupe_path.to_path_buf());
        if dupe_canon == keep_canon {
            r.failed.push(format!("{dupe}: 남길 파일과 같은 파일입니다"));
            continue;
        }
        let dupe_meta = match std::fs::metadata(dupe_path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                r.failed.push(format!("{dupe}: 파일이 아닙니다"));
                continue;
            }
            Err(e) => {
                r.failed.push(format!("{dupe}: 읽을 수 없습니다 ({e})"));
                continue;
            }
        };
        // 이미 같은 inode면 이미 하드링크다.
        if inode_of(&dupe_meta) != 0 && inode_of(&dupe_meta) == inode_of(&keep_meta) {
            r.done += 1;
            r.done_paths.push(dupe.clone());
            continue;
        }
        if dupe_meta.len() != keep_meta.len() {
            r.failed.push(format!(
                "{dupe}: 남길 파일과 크기가 달라 교체하지 않았습니다"
            ));
            continue;
        }
        match hash_file_blake3(dupe_path) {
            Ok(h) if h == keep_hash => {}
            Ok(_) => {
                r.failed.push(format!(
                    "{dupe}: 남길 파일과 내용이 달라 교체하지 않았습니다"
                ));
                continue;
            }
            Err(e) => {
                r.failed
                    .push(format!("{dupe}: 해시를 읽을 수 없습니다 ({e})"));
                continue;
            }
        }
        let parent = dupe_path.parent().unwrap_or_else(|| Path::new("."));
        let _ = i;
        // 예측 불가능한 임시 이름으로 링크를 먼저 만들고 rename으로
        // 바꾼다. 미리 심어 둔 심링크가 있어도 hard_link가 실패할 뿐
        // 따라가지 않으며, 다른 이름으로 다시 시도한다.
        // 어느 단계에서 실패해도 원본 중복 파일은 그대로 남는다.
        let mut tmp = parent.join(format!(
            ".oma-hardlink-tmp-{}-{}",
            std::process::id(),
            random_suffix()
        ));
        let mut link_result = std::fs::hard_link(keep_path, &tmp);
        for _ in 0..20 {
            match &link_result {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    tmp = parent.join(format!(
                        ".oma-hardlink-tmp-{}-{}",
                        std::process::id(),
                        random_suffix()
                    ));
                    link_result = std::fs::hard_link(keep_path, &tmp);
                }
                _ => break,
            }
        }
        match link_result {
            Ok(()) => match std::fs::rename(&tmp, dupe_path) {
                Ok(()) => {
                    r.done += 1;
                    r.freed_bytes += dupe_meta.len();
                    r.done_paths.push(dupe.clone());
                    // 하드링크 교체는 되돌리기 쌍을 남기지 않는다.
                    // (dupe, keep) 쌍을 되돌리면 남긴 파일이 이동해 버린다.
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp); // 방금 만든 임시 링크 정리
                    r.failed
                        .push(format!("{dupe}: 하드링크로 교체할 수 없습니다 ({e})"));
                }
            },
            Err(e) => {
                r.failed.push(format!(
                    "{dupe}: 하드링크를 만들 수 없습니다 (같은 파일시스템인지 확인하세요: {e})"
                ));
            }
        }
    }
    if r.done > 0 || !r.failed.is_empty() {
        record_history(
            "hardlink",
            format!(
                "중복 파일 {}개를 하드링크로 교체했습니다 (실패 {}개, 확보 {}바이트)",
                r.done,
                r.failed.len(),
                r.freed_bytes
            ),
            r.failed.is_empty(),
            pairs,
        );
    }
    r
}

// ---------------------------------------------------------- 삭제 가드

/// 삭제/이동 선택을 백엔드에서 강제 검사한다. 화면이 무엇을 보내든:
/// - 스캔 그룹에 없는 파일은 거부
/// - 보호 폴더(또는 보호 표시) 파일은 거부
/// - 그룹마다 최소 1개는 남긴다 (전부 선택했으면 1개를 남기고 거부로 알림)
/// 반환값은 (허용된 경로, 거부 사유 목록).
pub fn guard_dupe_selection(
    paths: &[String],
    groups: &[DupeGroup],
    protected_folders: &[String],
) -> (Vec<String>, Vec<String>) {
    let (protected_dirs, _) = normalize_protected_folders(protected_folders, &[]);
    let mut by_path: HashMap<&str, (usize, &FileEntry)> = HashMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for f in &g.files {
            by_path.insert(f.path.as_str(), (gi, f));
        }
    }
    let mut allowed: Vec<String> = Vec::new();
    let mut rejected: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for p in paths {
        if !seen.insert(p.as_str()) {
            rejected.push(format!("{p}: 중복 선택이라 한 번만 처리합니다"));
            continue;
        }
        let Some((_, entry)) = by_path.get(p.as_str()) else {
            rejected.push(format!(
                "{p}: 중복 스캔 결과에 없는 파일이라 처리하지 않습니다"
            ));
            continue;
        };
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
        if entry.protected || protected_dirs.iter().any(|d| canon.starts_with(d)) {
            rejected.push(format!("{p}: 보호 폴더 파일이라 처리하지 않습니다"));
            continue;
        }
        allowed.push(p.clone());
    }
    // 그룹마다 최소 1개 남기기: 선택 안 된 파일이 실제로 남아 있지
    // 않으면 선택 중 1개(보호 우선, 그다음 경로 순)를 남긴다.
    let allowed_set: HashSet<&str> = allowed.iter().map(|s| s.as_str()).collect();
    let mut keep_back: HashSet<String> = HashSet::new();
    for g in groups {
        let unselected_alive = g.files.iter().any(|f| {
            !allowed_set.contains(f.path.as_str())
                && Path::new(&f.path).symlink_metadata().is_ok()
        });
        if unselected_alive {
            continue;
        }
        let mut selected: Vec<&FileEntry> = g
            .files
            .iter()
            .filter(|f| allowed_set.contains(f.path.as_str()))
            .collect();
        if selected.is_empty() {
            continue;
        }
        selected.sort_by(|a, b| {
            b.protected.cmp(&a.protected).then(a.path.cmp(&b.path))
        });
        let keep = selected[0];
        keep_back.insert(keep.path.clone());
        rejected.push(format!(
            "{}: 그룹에서 최소 1개는 남아야 해서 남겼습니다",
            keep.path
        ));
    }
    allowed.retain(|p| !keep_back.contains(p));
    (allowed, rejected)
}

/// 가드를 거친 휴지통 이동. 거부된 항목은 failed에 사유와 함께 담긴다.
pub fn trash_files_guarded(
    paths: &[String],
    groups: &[DupeGroup],
    protected_folders: &[String],
    expected: &HashMap<String, (u64, i64, String)>,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> OpResult {
    let (allowed, rejected) = guard_dupe_selection(paths, groups, protected_folders);
    let mut r = trash_files(&allowed, expected, cancel, progress);
    r.failed.extend(rejected);
    r
}

/// 가드를 거친 폴더 이동.
pub fn move_files_guarded(
    paths: &[String],
    groups: &[DupeGroup],
    protected_folders: &[String],
    dest_dir: &str,
    cancel: &AtomicBool,
    progress: &dyn Fn(Progress),
) -> OpResult {
    let (allowed, rejected) = guard_dupe_selection(paths, groups, protected_folders);
    let mut r = move_files(&allowed, dest_dir, cancel, progress);
    r.failed.extend(rejected);
    r
}

/// 가드를 거친 하드링크 교체. 남길 파일과 교체 대상이 같은 그룹에
/// 있어야 하고, 보호 파일은 교체 대상이 될 수 없다.
pub fn replace_with_hardlink_guarded(
    jobs: &[(String, Vec<String>)],
    groups: &[DupeGroup],
    protected_folders: &[String],
) -> OpResult {
    let mut total = OpResult::default();
    for (keep, dupes) in jobs {
        let group = groups
            .iter()
            .find(|g| g.files.iter().any(|f| &f.path == keep));
        let Some(group) = group else {
            total.failed.push(format!(
                "{keep}: 중복 스캔 결과에 없는 파일이라 하드링크로 교체하지 않습니다"
            ));
            continue;
        };
        let in_group: Vec<String> = dupes
            .iter()
            .filter(|d| group.files.iter().any(|f| &f.path == *d))
            .cloned()
            .collect();
        for d in dupes {
            if !in_group.contains(d) {
                total.failed.push(format!(
                    "{d}: 남길 파일과 같은 중복 그룹이 아니라 교체하지 않습니다"
                ));
            }
        }
        // 남길 파일이 그룹에 남아 있으므로 최소 1개 규칙은 지켜진다.
        let (allowed, rejected) =
            guard_dupe_selection(&in_group, std::slice::from_ref(group), protected_folders);
        total.failed.extend(rejected);
        if allowed.is_empty() {
            continue;
        }
        let r = replace_with_hardlink(keep, &allowed);
        total.done += r.done;
        total.freed_bytes += r.freed_bytes;
        total.done_paths.extend(r.done_paths);
        total.failed.extend(r.failed);
        total.cancelled |= r.cancelled;
    }
    total
}

// ---------------------------------------------------------- 썸네일/보고서

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 이미지 썸네일을 PNG base64 data URL로 반환한다(확대하지 않음).
pub fn thumbnail(path: &str, max_px: u32) -> Result<String, String> {
    if max_px == 0 {
        return Err("썸네일 크기는 1픽셀 이상이어야 합니다".into());
    }
    let bytes = read_regular_file(Path::new(path))
        .map_err(|e| format!("{path}: 이미지를 읽을 수 없습니다 ({e})"))?;
    let img = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("{path}: 이미지를 디코딩할 수 없습니다 ({e})"))?
        .decode()
        .map_err(|e| format!("{path}: 이미지를 디코딩할 수 없습니다 ({e})"))?;
    let img = orient_image(img, exif_orientation(Path::new(path)));
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    let thumb = if w <= max_px && h <= max_px {
        img
    } else {
        img.thumbnail(max_px, max_px)
    };
    let mut png: Vec<u8> = Vec::new();
    thumb
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("{path}: 썸네일을 만들 수 없습니다 ({e})"))?;
    Ok(format!("data:image/png;base64,{}", base64_encode(&png)))
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// 스캔 결과 보고서. format은 "csv" | "json" | "html".
pub fn report(result: &ScanResult, format: &str) -> String {
    match format.to_lowercase().as_str() {
        "json" => serde_json::to_string_pretty(result).unwrap_or_else(|_| "{}".into()),
        "html" => {
            let mut out = String::new();
            out.push_str("<!DOCTYPE html>\n<html lang=\"ko\"><head><meta charset=\"utf-8\">");
            out.push_str("<title>중복 파일 보고서</title></head><body>\n");
            out.push_str("<h1>중복 파일 보고서</h1>\n");
            out.push_str(&format!(
                "<p>스캔한 파일 {}개 ({}바이트), 중복 그룹 {}개, 중복 파일 {}개, 낭비 용량 {}바이트</p>\n",
                result.scanned_files,
                result.scanned_bytes,
                result.groups.len(),
                result.duplicate_files,
                result.wasted_bytes
            ));
            out.push_str("<table border=\"1\" cellspacing=\"0\" cellpadding=\"4\">\n");
            out.push_str("<tr><th>그룹</th><th>키</th><th>파일</th><th>크기</th><th>낭비 용량</th><th>유사도</th><th>보호</th><th>해상도</th></tr>\n");
            for g in &result.groups {
                for f in &g.files {
                    let similarity = g
                        .similarity
                        .map(|s| format!("{s:.1}%"))
                        .unwrap_or_default();
                    let resolution = match (f.width, f.height) {
                        (Some(w), Some(h)) => format!("{w}x{h}"),
                        _ => String::new(),
                    };
                    out.push_str(&format!(
                        "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>\n",
                        g.id,
                        html_escape(&g.key),
                        html_escape(&f.path),
                        f.size,
                        g.wasted,
                        similarity,
                        if f.protected { "보호" } else { "" },
                        resolution
                    ));
                }
            }
            out.push_str("</table>\n");
            if !result.empty_files.is_empty() || !result.empty_folders.is_empty() {
                out.push_str(&format!(
                    "<p>빈 파일 {}개, 빈 폴더 {}개</p>\n",
                    result.empty_files.len(),
                    result.empty_folders.len()
                ));
            }
            if !result.errors.is_empty() {
                out.push_str("<h2>오류</h2><ul>\n");
                for e in &result.errors {
                    out.push_str(&format!("<li>{}</li>\n", html_escape(e)));
                }
                out.push_str("</ul>\n");
            }
            out.push_str("</body></html>\n");
            out
        }
        "csv" | "" => {
            let mut out = String::from(
                "group_id,key,group_size,wasted,similarity,path,name,file_size,modified,protected,width,height\n",
            );
            for g in &result.groups {
                for f in &g.files {
                    out.push_str(&format!(
                        "{},{},{},{},{},{},{},{},{},{},{},{}\n",
                        g.id,
                        csv_escape(&g.key),
                        g.size,
                        g.wasted,
                        g.similarity.map(|s| format!("{s:.1}")).unwrap_or_default(),
                        csv_escape(&f.path),
                        csv_escape(&f.name),
                        f.size,
                        f.modified,
                        f.protected,
                        f.width.map(|w| w.to_string()).unwrap_or_default(),
                        f.height.map(|h| h.to_string()).unwrap_or_default(),
                    ));
                }
            }
            out
        }
        other => format!("지원하지 않는 보고서 형식입니다: {other} (csv, json, html 중 하나를 쓰세요)"),
    }
}

// ------------------------------------------------------------------ 테스트

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "oma-dupe-test-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("임시 폴더 생성");
        dir
    }

    fn entry(path: &str, size: u64, modified: i64) -> FileEntry {
        FileEntry {
            path: path.into(),
            name: Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            size,
            modified,
            modified_nanos: 0,
            ctime: 0,
            ctime_nanos: 0,
            inode: 0,
            dev: 0,
            protected: false,
            width: None,
            height: None,
        }
    }

    #[test]
    fn scan_options_serde_default() {
        let o: ScanOptions = serde_json::from_str("{}").expect("기본값 파싱");
        assert!(o.include_subfolders);
        assert_eq!(o.similarity, 90);
        assert_eq!(o.max_size, 0);
        let o: ScanOptions =
            serde_json::from_str(r#"{"similarity":95,"extensions":[".JPG"]}"#).expect("부분 파싱");
        assert_eq!(o.similarity, 95);
        assert!(o.include_subfolders);
    }

    #[test]
    fn hash_and_name_duplicates() {
        let dir = tmpdir("hash");
        let a = dir.join("a.bin");
        let b = dir.join("sub_b.bin");
        let c = dir.join("c.bin");
        std::fs::write(&a, b"same-content").unwrap();
        std::fs::write(&b, b"same-content").unwrap();
        std::fs::write(&c, b"different!!").unwrap();
        let cancel = AtomicBool::new(false);
        let options = ScanOptions::default();
        let (entries, errors) = collect(
            &[dir.to_string_lossy().into_owned()],
            &options,
            &cancel,
            &|_| {},
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(entries.len(), 3);
        let result = find_duplicates(entries, ScanMode::Hash, &options, &cancel, &|_| {});
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].files.len(), 2);
        assert_eq!(result.wasted_bytes, 12);
        assert_eq!(result.duplicate_files, 1);

        // 이름 모드 낭비 용량: 합계 - 가장 큰 파일
        let entries = vec![
            entry("/x/a.txt", 4, 1),
            entry("/y/a.txt", 10, 2),
            entry("/z/a.txt", 7, 3),
        ];
        let result = find_duplicates(entries, ScanMode::Name, &options, &cancel, &|_| {});
        assert_eq!(result.groups.len(), 1);
        assert_eq!(result.groups[0].size, 10);
        assert_eq!(result.groups[0].wasted, 11); // 4+10+7-10
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_filters_empty_and_hardlink() {
        let dir = tmpdir("collect");
        std::fs::write(dir.join("keep.txt"), b"hello").unwrap();
        std::fs::write(dir.join("skip.tmp"), b"hello").unwrap();
        std::fs::write(dir.join("empty.txt"), b"").unwrap();
        std::fs::write(dir.join(".hidden.txt"), b"hello").unwrap();
        std::fs::create_dir_all(dir.join("emptydir")).unwrap();
        #[cfg(unix)]
        std::fs::hard_link(dir.join("keep.txt"), dir.join("link.txt")).unwrap();

        let options = ScanOptions {
            extensions: vec!["txt".into()],
            ..ScanOptions::default()
        };
        let cancel = AtomicBool::new(false);
        let (entries, _) = collect(
            &[dir.to_string_lossy().into_owned()],
            &options,
            &cancel,
            &|_| {},
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"keep.txt"), "{names:?}");
        assert!(!names.contains(&"skip.tmp"), "{names:?}");
        assert!(!names.contains(&".hidden.txt"), "{names:?}");
        #[cfg(unix)]
        assert!(!names.contains(&"link.txt"), "하드링크는 한 번만: {names:?}");

        let result = find_duplicates(entries, ScanMode::Hash, &options, &cancel, &|_| {});
        assert_eq!(result.empty_files.len(), 1);
        assert_eq!(result.empty_folders.len(), 1);
        assert!(result.groups.is_empty(), "0바이트는 include_empty 없으면 그룹 없음");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_rules_and_protected() {
        let options = ScanOptions {
            keep_folder_priority: vec!["/keep".into(), "/other".into()],
            keep_regex: "original".into(),
            ..ScanOptions::default()
        };
        let files = vec![
            entry("/other/photo (1).jpg", 10, 100),
            entry("/keep/photo.jpg", 10, 200),
        ];
        assert_eq!(keep_index(&files, KeepRule::Oldest, &options), 0);
        assert_eq!(keep_index(&files, KeepRule::Newest, &options), 1);
        assert_eq!(keep_index(&files, KeepRule::FolderPriority, &options), 1);
        assert_eq!(keep_index(&files, KeepRule::OriginalName, &options), 1);

        let files = vec![
            entry("/a/copy of photo.jpg", 10, 100),
            entry("/a/original_photo.jpg", 10, 100),
        ];
        assert_eq!(keep_index(&files, KeepRule::RegexMatch, &options), 1);
        assert_eq!(keep_index(&files, KeepRule::OriginalName, &options), 1);

        let mut hi = entry("/a/big.jpg", 10, 100);
        hi.width = Some(4000);
        hi.height = Some(3000);
        let mut lo = entry("/a/small.jpg", 10, 100);
        lo.width = Some(800);
        lo.height = Some(600);
        assert_eq!(
            keep_index(&[lo, hi], KeepRule::HighestResolution, &options),
            1
        );

        // 보호 파일은 자동 선택에서 절대 고르지 않는다.
        let mut protected = entry("/keep/a.bin", 10, 100);
        protected.protected = true;
        let group = DupeGroup {
            id: 0,
            key: "k".into(),
            size: 10,
            files: vec![entry("/x/a.bin", 10, 50), protected],
            wasted: 10,
            similarity: None,
        };
        let selected = auto_select(&[group], KeepRule::Oldest, &options);
        assert_eq!(selected, vec!["/x/a.bin".to_string()]);
    }

    #[test]
    fn trash_recheck_and_move() {
        let dir = tmpdir("ops");
        let f = dir.join("changed.bin");
        std::fs::write(&f, b"12345").unwrap();
        let path = f.to_string_lossy().into_owned();
        let mut expected = HashMap::new();
        expected.insert(path.clone(), (999u64, 0i64, String::new()));
        let cancel = AtomicBool::new(false);
        let r = trash_files(&[path.clone()], &expected, &cancel, &|_| {});
        assert_eq!(r.done, 0);
        assert_eq!(r.failed.len(), 1);
        assert!(r.done_paths.is_empty());
        assert!(f.exists(), "바뀐 파일은 지우지 않는다");

        // 이동 + 이름 충돌 번호 + done_paths
        let dest = dir.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("changed.bin"), b"old").unwrap();
        let r = move_files(
            &[path.clone()],
            &dest.to_string_lossy(),
            &cancel,
            &|_| {},
        );
        assert_eq!(r.done, 1);
        assert_eq!(r.done_paths, vec![path]);
        assert!(dest.join("changed (2).bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn hardlink_replace() {
        let dir = tmpdir("hardlink");
        let keep = dir.join("keep.bin");
        let dupe = dir.join("dupe.bin");
        let other = dir.join("other.bin");
        std::fs::write(&keep, b"identical").unwrap();
        std::fs::write(&dupe, b"identical").unwrap();
        std::fs::write(&other, b"different").unwrap();
        let r = replace_with_hardlink(
            &keep.to_string_lossy(),
            &[
                dupe.to_string_lossy().into_owned(),
                other.to_string_lossy().into_owned(),
            ],
        );
        assert_eq!(r.done, 1);
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.done_paths.len(), 1);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::metadata(&keep).unwrap().ino(),
            std::fs::metadata(&dupe).unwrap().ino()
        );
        assert_eq!(std::fs::read(&other).unwrap(), b"different");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn similar_photo_and_thumbnail_and_report() {
        let dir = tmpdir("photo");
        let img = image::ImageBuffer::from_fn(64, 64, |x, y| {
            image::Rgb([(x * 4) as u8, (y * 4) as u8, 128u8])
        });
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        img.save(&a).unwrap();
        img.save(&b).unwrap();

        let options = ScanOptions::default();
        let cancel = AtomicBool::new(false);
        let (entries, _) = collect(
            &[dir.to_string_lossy().into_owned()],
            &options,
            &cancel,
            &|_| {},
        );
        let result = find_duplicates(entries, ScanMode::SimilarPhoto, &options, &cancel, &|_| {});
        assert_eq!(result.groups.len(), 1, "{:?}", result.errors);
        assert_eq!(result.groups[0].files.len(), 2);
        assert_eq!(result.groups[0].files[0].width, Some(64));
        assert!(result.groups[0].similarity.unwrap_or(0.0) > 99.0);

        let thumb = thumbnail(&a.to_string_lossy(), 16).expect("썸네일");
        assert!(thumb.starts_with("data:image/png;base64,"));

        let html = report(&result, "html");
        assert!(html.contains("중복 파일 보고서"));
        let csv = report(&result, "csv");
        assert!(csv.starts_with("group_id,"));
        let json = report(&result, "json");
        assert!(json.contains("\"groups\""));
        // HTML 이스케이프
        let evil = ScanResult {
            groups: vec![DupeGroup {
                id: 0,
                key: "<script>".into(),
                size: 1,
                files: vec![entry("/x/<b>.bin", 1, 0)],
                wasted: 0,
                similarity: None,
            }],
            ..ScanResult::default()
        };
        let html = report(&evil, "html");
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_known_values() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }
}
