//! OMA-Compare 모듈: 폴더 비교, 텍스트/바이너리/이미지/아카이브 diff,
//! 3-way 비교·병합, 한 방향 동기화(미러 삭제는 휴지통), 보고서 내보내기.
//! Tauri 의존성이 없어 헤드리스 단위 테스트가 가능하다.
//!
//! 삭제는 어디서도 직접 하지 않는다. 미러 동기화의 목적지 전용 파일은
//! `common::trash_one`으로 휴지통에 보낸다.

use crate::common::{
    append_history, blake3_hex, check_no_symlink_escape, copy_atomic_with_backup, ctime_parts,
    default_workers, dev_of, exif_orientation, hash_file_blake3, inode_of, mtime_parts, now_secs,
    open_regular_file, orient_image, parallel_map, read_regular_file, sample_hash, trash_one_dest,
    wildcard_match, FileStamp, HashCache, HistoryEntry,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

pub const DEFAULT_EXCLUDES: &[&str] = &["node_modules", "target", ".git"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Criterion {
    /// 크기와 수정시간(2초 이내)이 같으면 동일.
    SizeDate,
    /// 크기만 같으면 동일.
    Size,
    /// 내용 해시(BLAKE3)가 같으면 동일. 크기가 같으면 수정시간이
    /// 같아도(cp -p, 아카이브 해제 등) 반드시 해시로 확인한다.
    Hash,
}

impl Default for Criterion {
    fn default() -> Self {
        Criterion::SizeDate
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Same,
    Different,
    LeftOnly,
    RightOnly,
    /// 반대쪽에 같은 내용(크기+BLAKE3)이 다른 이름으로 있음.
    Renamed,
    /// 대소문자만 다른 이름이 반대쪽에 있음.
    CaseOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// 비교 루트 기준 상대 경로(`/` 구분). 비UTF-8 파일명은 lossy 표시.
    pub rel: String,
    pub is_dir: bool,
    pub status: Status,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    /// Unix 초.
    pub left_mtime: Option<i64>,
    pub right_mtime: Option<i64>,
    /// Unix 권한 비트(0o7777 마스크). 비Unix에서는 None.
    #[serde(default)]
    pub left_mode: Option<u32>,
    #[serde(default)]
    pub right_mode: Option<u32>,
    /// xattr 이름 목록(값은 비교하지 않음).
    #[serde(default)]
    pub left_xattrs: Vec<String>,
    #[serde(default)]
    pub right_xattrs: Vec<String>,
    /// Renamed/CaseOnly일 때 반대쪽 상대 경로.
    #[serde(default)]
    pub renamed_to: Option<String>,
    /// 권한/xattr 차이, 해시 오류 등 부가 설명. 상태는 내용 기준 유지.
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Summary {
    pub same: usize,
    pub different: usize,
    pub left_only: usize,
    pub right_only: usize,
    #[serde(default)]
    pub renamed: usize,
    #[serde(default)]
    pub case_only: usize,
    pub files: usize,
    pub dirs: usize,
    /// 읽을 수 없는 폴더 등 부분 오류. 전체 비교는 계속 진행된다.
    #[serde(default)]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareResult {
    pub entries: Vec<Entry>,
    pub summary: Summary,
}

// ---------------------------------------------------------------- 스캔

#[derive(Debug, Clone)]
struct Node {
    /// 표시용 상대 경로(lossy, `/` 구분).
    rel: String,
    /// 실제 상대 경로. 비UTF-8 이름도 그대로 보존한다.
    rel_path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    /// FIFO/소켓/장치 등 일반 파일이 아닌 항목 (심링크 대상 포함).
    /// 열면 멈출 수 있어 해시·동기화에서 제외한다.
    is_special: bool,
    size: u64,
    mtime: i64,
    mtime_nanos: i64,
    ctime: i64,
    ctime_nanos: i64,
    inode: u64,
    dev: u64,
    mode: Option<u32>,
    xattrs: Vec<String>,
    hash: Option<String>,
    /// 심볼릭 링크일 때 가리키는 대상(원본 표기 그대로).
    link_target: Option<PathBuf>,
}

impl Node {
    fn stamp(&self) -> FileStamp {
        FileStamp {
            size: self.size,
            mtime: self.mtime,
            mtime_nanos: self.mtime_nanos,
            ctime: self.ctime,
            ctime_nanos: self.ctime_nanos,
            inode: self.inode,
            dev: self.dev,
        }
    }
}

/// 비교 키는 표시 문자열이 아니라 상대 경로의 원본 바이트다.
/// 비UTF-8 이름 두 개가 lossy 변환 후 같은 문자열이 되어도 키가 겹치지
/// 않으므로 서로 다른 파일이 하나로 합쳐지는 충돌이 없다.
/// (표시용 `rel`은 lossy라 화면에서는 같아 보일 수 있다.)
#[cfg(unix)]
fn rel_key(rel_path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    rel_path.as_os_str().as_bytes().to_vec()
}
#[cfg(not(unix))]
fn rel_key(rel_path: &Path) -> Vec<u8> {
    rel_path.to_string_lossy().replace('\\', "/").into_bytes()
}

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    Some(md.mode() & 0o7777)
}
#[cfg(not(unix))]
fn mode_of(_md: &fs::Metadata) -> Option<u32> {
    None
}

/// xattr 이름 목록. 지원하지 않는 파일시스템이면 빈 목록.
#[cfg(unix)]
fn xattr_names(path: &Path) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return Vec::new();
    };
    let size = unsafe { libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; size as usize];
    let n = unsafe {
        libc::listxattr(
            cpath.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
        )
    };
    if n <= 0 {
        return Vec::new();
    }
    buf.truncate(n as usize);
    let mut names: Vec<String> = buf
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    names.sort();
    names
}
#[cfg(not(unix))]
fn xattr_names(_path: &Path) -> Vec<String> {
    Vec::new()
}

/// 제외 패턴: 이름 일치, `*`/`?` 와일드카드, 또는 `build/out` 같은 상대 경로.
fn is_excluded(rel: &str, name: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pat| {
        let pat = pat.trim().trim_matches('/');
        if pat.is_empty() {
            return false;
        }
        if pat.contains('/') {
            rel == pat || rel.starts_with(&format!("{pat}/")) || wildcard_match(pat, rel)
        } else if pat.contains('*') || pat.contains('?') {
            wildcard_match(pat, name)
        } else {
            name == pat
        }
    })
}

struct ScanOut {
    map: BTreeMap<Vec<u8>, Node>,
    errors: Vec<String>,
}

/// 한쪽 폴더를 재귀 스캔한다. 읽을 수 없는 하위 폴더는 전체 실패가 아니라
/// 부분 오류로 기록하고 나머지를 계속 스캔한다. 심볼릭 링크 폴더는
/// 따라가지 않고 파일로 취급한다(루프 방지).
fn scan(root: &Path, excludes: &[String]) -> Result<ScanOut, String> {
    if !root.is_dir() {
        return Err(format!("폴더가 아닙니다: {}", root.display()));
    }
    let mut out = ScanOut {
        map: BTreeMap::new(),
        errors: Vec::new(),
    };
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) => {
                out.errors.push(format!("읽을 수 없는 폴더 {}: {e}", dir.display()));
                continue;
            }
        };
        let mut items: Vec<PathBuf> = Vec::new();
        for item in rd {
            match item {
                Ok(e) => items.push(e.path()),
                Err(e) => out.errors.push(format!("{}: {e}", dir.display())),
            }
        }
        items.sort();
        for path in items {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel_path = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
            let rel = rel_path.to_string_lossy().replace('\\', "/");
            if is_excluded(&rel, &name, excludes) {
                continue;
            }
            let md = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) => {
                    out.errors.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            let is_symlink = md.file_type().is_symlink();
            let is_dir = !is_symlink && md.is_dir();
            // 심볼릭 링크는 대상 파일의 크기·스탬프를 쓴다(해시도 대상을
            // 읽는다). 링크 자체 메타데이터를 쓰면 대상 내용이 바뀌어도
            // 스탬프가 그대로라 낡은 해시 캐시가 나온다.
            let target_md = if is_symlink {
                fs::metadata(&path).ok()
            } else {
                None
            };
            let is_special = if is_symlink {
                // 깨진 링크, 폴더·특수 파일을 가리키는 링크는 내용을
                // 읽을 수 없어 해시·동기화에서 제외한다.
                target_md.as_ref().map(|m| !m.is_file()).unwrap_or(true)
            } else {
                !md.is_file() && !md.is_dir()
            };
            let stamp_md = match &target_md {
                Some(m) if m.is_file() => m,
                _ => &md,
            };
            let (mtime, mtime_nanos) = mtime_parts(stamp_md);
            let (ctime, ctime_nanos) = ctime_parts(stamp_md);
            let node = Node {
                rel,
                rel_path: rel_path.clone(),
                is_dir,
                is_symlink,
                is_special,
                size: if is_dir {
                    0
                } else if is_symlink {
                    target_md
                        .as_ref()
                        .map(|m| if m.is_file() { m.len() } else { 0 })
                        .unwrap_or_else(|| md.len())
                } else if md.is_file() {
                    md.len()
                } else {
                    0
                },
                mtime,
                mtime_nanos,
                ctime,
                ctime_nanos,
                inode: inode_of(stamp_md),
                dev: dev_of(stamp_md),
                mode: mode_of(&md),
                xattrs: xattr_names(&path),
                hash: None,
                link_target: if is_symlink {
                    fs::read_link(&path).ok()
                } else {
                    None
                },
            };
            out.map.insert(rel_key(&rel_path), node);
            if is_dir {
                stack.push(path);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- 해시 병렬

struct FileRef {
    path: PathBuf,
    size: u64,
    stamp: FileStamp,
}

fn lock_cache(cache: &Mutex<HashCache>) -> MutexGuard<'_, HashCache> {
    match cache.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// 파일 목록을 병렬 해시한다. `sample`이면 샘플 해시, 아니면 전체 BLAKE3
/// (디스크 캐시 사용). 청크 단위로 나눠 진행 상황을 보고한다.
/// 취소되면 남은 슬롯은 None으로 남는다.
#[allow(clippy::too_many_arguments)]
fn hash_refs(
    refs: &[FileRef],
    sample: bool,
    cache: &Mutex<HashCache>,
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize, &str),
    done_offset: usize,
    total: usize,
    label: &str,
) -> Vec<Option<Result<String, String>>> {
    let workers = default_workers();
    let batch = (workers * 8).max(16);
    let mut out: Vec<Option<Result<String, String>>> = Vec::with_capacity(refs.len());
    let mut done = 0usize;
    for chunk in refs.chunks(batch) {
        if cancel.load(Ordering::Relaxed) {
            out.resize_with(refs.len(), || None);
            return out;
        }
        let results = parallel_map(chunk, workers, cancel, |r| {
            if sample {
                return sample_hash(&r.path, r.size)
                    .map_err(|e| format!("{}: {e}", r.path.display()));
            }
            if let Some(h) = lock_cache(cache).get(&r.path, &r.stamp) {
                return Ok(h);
            }
            match hash_file_blake3(&r.path) {
                Ok(h) => {
                    lock_cache(cache).put(&r.path, &r.stamp, h.clone());
                    Ok(h)
                }
                Err(e) => Err(format!("{}: {e}", r.path.display())),
            }
        });
        done += chunk.len();
        out.extend(results);
        progress(done_offset + done, total, label);
    }
    out
}

fn file_ref(root: &Path, node: &Node) -> FileRef {
    FileRef {
        path: root.join(&node.rel_path),
        size: node.size,
        stamp: node.stamp(),
    }
}

// ---------------------------------------------------------------- 폴더 비교

struct CompareInternal {
    result: CompareResult,
    /// 표시 경로 -> 실제 상대 경로 (동기화용). lossy 충돌 시 ambiguous에 기록.
    rel_paths: HashMap<String, PathBuf>,
    ambiguous: HashSet<String>,
    /// 동기화 계획의 스탬프를 만들기 위한 원본 노드들.
    lmap: BTreeMap<Vec<u8>, Node>,
    rmap: BTreeMap<Vec<u8>, Node>,
    entry_keys: Vec<Vec<u8>>,
}

fn note_push(entry: &mut Entry, msg: String) {
    if entry.note.is_empty() {
        entry.note = msg;
    } else {
        entry.note.push_str("; ");
        entry.note.push_str(&msg);
    }
}

fn compare_internal(
    left: &Path,
    right: &Path,
    criterion: Criterion,
    excludes: &[String],
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize, &str),
) -> Result<CompareInternal, String> {
    progress(0, 0, "폴더 스캔 중");
    // 양쪽 스캔을 스레드 2개로 병렬 실행.
    let (lscan, rscan) = std::thread::scope(|s| {
        let lh = s.spawn(|| scan(left, excludes));
        let rh = s.spawn(|| scan(right, excludes));
        let l = lh
            .join()
            .map_err(|_| "왼쪽 스캔 스레드가 비정상 종료했습니다".to_string())?;
        let r = rh
            .join()
            .map_err(|_| "오른쪽 스캔 스레드가 비정상 종료했습니다".to_string())?;
        Ok::<_, String>((l?, r?))
    })?;
    if cancel.load(Ordering::Relaxed) {
        return Err("비교가 취소되었습니다".to_string());
    }
    let lmap = lscan.map;
    let rmap = rscan.map;
    let mut errors = lscan.errors;
    errors.extend(rscan.errors);

    let mut keys: Vec<&Vec<u8>> = lmap.keys().chain(rmap.keys()).collect();
    keys.sort();
    keys.dedup();
    let total = keys.len();

    let mut entries: Vec<Entry> = Vec::with_capacity(total);
    let mut rel_paths: HashMap<String, PathBuf> = HashMap::new();
    let mut ambiguous: HashSet<String> = HashSet::new();
    // 해시 비교가 필요한 항목 인덱스.
    let mut hash_jobs: Vec<usize> = Vec::new();
    // entries와 나란한 원본 키. 비UTF-8 이름이 lossy 표시에서 겹쳐도
    // 해시/이름변경 대상 파일을 정확히 찾는다.
    let mut entry_keys: Vec<Vec<u8>> = Vec::with_capacity(total);

    for key in &keys {
        let l = lmap.get(*key);
        let r = rmap.get(*key);
        let any = l.or(r);
        let Some(any) = any else { continue };
        let rel = any.rel.clone();
        match rel_paths.get(&rel) {
            Some(prev) if *prev != any.rel_path => {
                ambiguous.insert(rel.clone());
            }
            _ => {
                rel_paths.insert(rel.clone(), any.rel_path.clone());
            }
        }
        let is_dir = l.map(|n| n.is_dir).unwrap_or_else(|| any.is_dir);
        let mut entry = Entry {
            rel,
            is_dir,
            status: Status::Same,
            left_size: l.filter(|n| !n.is_dir).map(|n| n.size),
            right_size: r.filter(|n| !n.is_dir).map(|n| n.size),
            left_mtime: l.map(|n| n.mtime),
            right_mtime: r.map(|n| n.mtime),
            left_mode: l.and_then(|n| n.mode),
            right_mode: r.and_then(|n| n.mode),
            left_xattrs: l.map(|n| n.xattrs.clone()).unwrap_or_default(),
            right_xattrs: r.map(|n| n.xattrs.clone()).unwrap_or_default(),
            renamed_to: None,
            note: String::new(),
        };
        match (l, r) {
            (Some(_), None) => entry.status = Status::LeftOnly,
            (None, Some(_)) => entry.status = Status::RightOnly,
            (Some(ln), Some(rn)) => {
                if ln.is_dir && rn.is_dir {
                    entry.status = Status::Same;
                } else if ln.is_symlink && rn.is_symlink {
                    // 양쪽 다 링크면 대상 표기가 같은지로 판정한다
                    // (깨진 링크끼리도 정확히 비교된다).
                    entry.status = if ln.link_target == rn.link_target {
                        Status::Same
                    } else {
                        Status::Different
                    };
                    if ln.link_target != rn.link_target {
                        note_push(&mut entry, "심볼릭 링크 대상 다름".to_string());
                    }
                } else if ln.is_dir != rn.is_dir {
                    entry.status = Status::Different;
                    note_push(&mut entry, "한쪽은 폴더, 다른 쪽은 파일".to_string());
                } else if ln.is_special || rn.is_special {
                    // FIFO 등은 열면 멈출 수 있어 해시하지 않는다.
                    entry.status = Status::Different;
                    note_push(
                        &mut entry,
                        "특수 파일(FIFO 등)이라 내용 비교·동기화에서 제외".to_string(),
                    );
                } else {
                    entry.status = match criterion {
                        Criterion::Size => {
                            if ln.size == rn.size {
                                Status::Same
                            } else {
                                Status::Different
                            }
                        }
                        Criterion::SizeDate => {
                            if ln.size == rn.size && (ln.mtime - rn.mtime).abs() <= 2 {
                                Status::Same
                            } else {
                                Status::Different
                            }
                        }
                        Criterion::Hash => {
                            if ln.size != rn.size {
                                Status::Different
                            } else {
                                // 수정시간이 같아도 해시로 확인한다.
                                // cp -p/아카이브 해제는 mtime을 보존한 채
                                // 내용만 다를 수 있다. 샘플 해시+캐시가
                                // 비용을 줄인다.
                                hash_jobs.push(entries.len());
                                Status::Different // 해시 결과로 확정
                            }
                        }
                    };
                }
                // 권한·xattr 차이는 상태(내용 기준)를 바꾸지 않고 note에만 표시.
                if let (Some(a), Some(b)) = (ln.mode, rn.mode) {
                    if a != b {
                        note_push(&mut entry, format!("권한 다름 ({a:o} ≠ {b:o})"));
                    }
                }
                if ln.xattrs != rn.xattrs {
                    note_push(&mut entry, "xattr 다름".to_string());
                }
                if ln.is_symlink != rn.is_symlink {
                    note_push(&mut entry, "한쪽만 심볼릭 링크".to_string());
                }
            }
            (None, None) => continue,
        }
        if (l.map(|n| n.is_special).unwrap_or(false)
            || r.map(|n| n.is_special).unwrap_or(false))
            && !entry.note.contains("특수 파일")
        {
            note_push(
                &mut entry,
                "특수 파일(FIFO 등)이라 내용 비교·동기화에서 제외".to_string(),
            );
        }
        entry_keys.push((*key).clone());
        entries.push(entry);
    }
    progress(total, total, "스캔 완료");

    let cache = Mutex::new(HashCache::load());

    // ---- 해시 비교: 샘플 해시 먼저, 다르면 확정, 같으면 전체 BLAKE3.
    if !hash_jobs.is_empty() {
        let mut refs: Vec<FileRef> = Vec::with_capacity(hash_jobs.len() * 2);
        for &idx in &hash_jobs {
            // 표시 경로가 아니라 원본 키로 찾는다(비UTF-8 이름 충돌 방지).
            let key = &entry_keys[idx];
            let ln = lmap.get(key).expect("hash job has left node");
            let rn = rmap.get(key).expect("hash job has right node");
            refs.push(file_ref(left, ln));
            refs.push(file_ref(right, rn));
        }
        let job_total = hash_jobs.len();
        let samples = hash_refs(
            &refs,
            true,
            &cache,
            cancel,
            progress,
            0,
            job_total * 2,
            "샘플 해시 비교 중",
        );
        if samples.iter().any(|s| s.is_none()) {
            return Err("비교가 취소되었습니다".to_string());
        }
        let mut full_jobs: Vec<usize> = Vec::new(); // hash_jobs 안의 위치
        for (pos, &idx) in hash_jobs.iter().enumerate() {
            let (a, b) = (&samples[pos * 2], &samples[pos * 2 + 1]);
            match (a, b) {
                (Some(Ok(x)), Some(Ok(y))) => {
                    if x == y {
                        full_jobs.push(pos);
                    } else {
                        entries[idx].status = Status::Different;
                    }
                }
                _ => {
                    entries[idx].status = Status::Different;
                    let msg = [a, b]
                        .iter()
                        .filter_map(|s| match s {
                            Some(Err(e)) => Some(e.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    note_push(&mut entries[idx], format!("해시 오류: {msg}"));
                    errors.push(format!("{}: {msg}", entries[idx].rel));
                }
            }
        }
        if !full_jobs.is_empty() {
            let full_refs: Vec<FileRef> = full_jobs
                .iter()
                .flat_map(|&pos| {
                    [
                        FileRef {
                            path: refs[pos * 2].path.clone(),
                            size: refs[pos * 2].size,
                            stamp: refs[pos * 2].stamp,
                        },
                        FileRef {
                            path: refs[pos * 2 + 1].path.clone(),
                            size: refs[pos * 2 + 1].size,
                            stamp: refs[pos * 2 + 1].stamp,
                        },
                    ]
                })
                .collect();
            let fulls = hash_refs(
                &full_refs,
                false,
                &cache,
                cancel,
                progress,
                0,
                full_refs.len(),
                "전체 해시 비교 중",
            );
            if fulls.iter().any(|s| s.is_none()) {
                return Err("비교가 취소되었습니다".to_string());
            }
            for (i, &pos) in full_jobs.iter().enumerate() {
                let idx = hash_jobs[pos];
                match (&fulls[i * 2], &fulls[i * 2 + 1]) {
                    (Some(Ok(x)), Some(Ok(y))) => {
                        entries[idx].status = if x == y {
                            Status::Same
                        } else {
                            Status::Different
                        };
                    }
                    _ => {
                        entries[idx].status = Status::Different;
                        let msg = [&fulls[i * 2], &fulls[i * 2 + 1]]
                            .iter()
                            .filter_map(|s| match s {
                                Some(Err(e)) => Some(e.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        note_push(&mut entries[idx], format!("해시 오류: {msg}"));
                        errors.push(format!("{}: {msg}", entries[idx].rel));
                    }
                }
            }
        }
    }

    // ---- 대소문자만 다른 쌍 (CaseOnly). 이름변경보다 먼저 판정한다.
    // 단, 내용까지 같을 때만 CaseOnly다. 내용이 다르면 LeftOnly/
    // RightOnly로 남겨 동기화가 복사/미러 삭제를 할 수 있게 한다
    // (CaseOnly는 동기화에서 건너뛰므로, 내용 다른 쌍을 CaseOnly로
    // 표시하면 영원히 동기화되지 않는다).
    {
        let mut right_by_lower: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, e) in entries.iter().enumerate() {
            if e.status == Status::RightOnly {
                right_by_lower
                    .entry(e.rel.to_lowercase())
                    .or_default()
                    .push(i);
            }
        }
        // 후보 쌍 수집 (아직 짝짓지 않음)
        let mut cand_pairs: Vec<(usize, usize)> = Vec::new();
        for i in 0..entries.len() {
            if entries[i].status != Status::LeftOnly {
                continue;
            }
            if let Some(cands) = right_by_lower.get(&entries[i].rel.to_lowercase()) {
                for &j in cands {
                    if entries[j].rel != entries[i].rel {
                        cand_pairs.push((i, j));
                    }
                }
            }
        }
        // Hash 기준이면 후보 파일들을 전체 해시로 확인한다.
        let mut hash_of: HashMap<usize, String> = HashMap::new();
        if criterion == Criterion::Hash && !cand_pairs.is_empty() {
            let mut idxs: Vec<usize> = cand_pairs.iter().flat_map(|&(i, j)| [i, j]).collect();
            idxs.sort_unstable();
            idxs.dedup();
            let refs: Vec<FileRef> = idxs
                .iter()
                .filter_map(|&i| {
                    let key = &entry_keys[i];
                    if entries[i].status == Status::LeftOnly {
                        lmap.get(key).filter(|n| !n.is_dir).map(|n| file_ref(left, n))
                    } else {
                        rmap.get(key).filter(|n| !n.is_dir).map(|n| file_ref(right, n))
                    }
                })
                .collect();
            let ref_idxs: Vec<usize> = idxs
                .iter()
                .copied()
                .filter(|&i| {
                    let key = &entry_keys[i];
                    if entries[i].status == Status::LeftOnly {
                        lmap.get(key).map(|n| !n.is_dir).unwrap_or(false)
                    } else {
                        rmap.get(key).map(|n| !n.is_dir).unwrap_or(false)
                    }
                })
                .collect();
            let hashes = hash_refs(
                &refs,
                false,
                &cache,
                cancel,
                progress,
                0,
                refs.len(),
                "대소문자 쌍 해시 중",
            );
            if hashes.iter().any(|h| h.is_none()) {
                return Err("비교가 취소되었습니다".to_string());
            }
            for (k, res) in hashes.iter().enumerate() {
                match res {
                    Some(Ok(h)) => {
                        hash_of.insert(ref_idxs[k], h.clone());
                    }
                    Some(Err(e)) => errors.push(format!("{}: {e}", entries[ref_idxs[k]].rel)),
                    None => {}
                }
            }
        }
        let pair_equal = |i: usize, j: usize| -> bool {
            let (Some(ln), Some(rn)) = (lmap.get(&entry_keys[i]), rmap.get(&entry_keys[j]))
            else {
                return false;
            };
            if ln.is_special || rn.is_special {
                return false;
            }
            if ln.is_dir || rn.is_dir {
                return ln.is_dir && rn.is_dir;
            }
            if ln.is_symlink && rn.is_symlink {
                return ln.link_target == rn.link_target;
            }
            match criterion {
                Criterion::Size => ln.size == rn.size,
                Criterion::SizeDate => {
                    ln.size == rn.size && (ln.mtime - rn.mtime).abs() <= 2
                }
                Criterion::Hash => {
                    ln.size == rn.size
                        && hash_of.get(&i).is_some()
                        && hash_of.get(&i) == hash_of.get(&j)
                }
            }
        };
        let mut paired: HashSet<usize> = HashSet::new();
        let mut noted: HashSet<usize> = HashSet::new();
        for (i, j) in cand_pairs {
            if paired.contains(&i) || paired.contains(&j) {
                continue;
            }
            if pair_equal(i, j) {
                paired.insert(i);
                paired.insert(j);
                let (lrel, rrel) = (entries[i].rel.clone(), entries[j].rel.clone());
                entries[i].status = Status::CaseOnly;
                entries[i].renamed_to = Some(rrel);
                note_push(&mut entries[i], "대소문자만 다름".to_string());
                entries[j].status = Status::CaseOnly;
                entries[j].renamed_to = Some(lrel);
                note_push(&mut entries[j], "대소문자만 다름".to_string());
            } else if noted.insert(i) {
                let other = entries[j].rel.clone();
                note_push(
                    &mut entries[i],
                    format!(
                        "대소문자만 다른 이름이 반대쪽에 있지만 내용이 다름 ({other})"
                    ),
                );
            }
        }
    }

    // ---- 이름변경 감지: 크기+BLAKE3가 같은 left-only/right-only 파일 쌍.
    detect_renames(
        &mut entries,
        &entry_keys,
        &lmap,
        &rmap,
        left,
        right,
        &cache,
        cancel,
        progress,
        &mut errors,
    )?;
    lock_cache(&cache).save();

    let mut summary = Summary {
        errors,
        ..Summary::default()
    };
    for e in &entries {
        match e.status {
            Status::Same => summary.same += 1,
            Status::Different => summary.different += 1,
            Status::LeftOnly => summary.left_only += 1,
            Status::RightOnly => summary.right_only += 1,
            Status::Renamed => summary.renamed += 1,
            Status::CaseOnly => summary.case_only += 1,
        }
        if e.is_dir {
            summary.dirs += 1;
        } else {
            summary.files += 1;
        }
    }
    progress(total, total, "완료");
    Ok(CompareInternal {
        result: CompareResult { entries, summary },
        rel_paths,
        ambiguous,
        lmap,
        rmap,
        entry_keys,
    })
}

/// left-only/right-only 파일 중 크기+내용이 같은 쌍을 Renamed로 표시한다.
/// 같은 크기 후보만 샘플 해시로 거른 뒤 전체 BLAKE3로 확정한다.
#[allow(clippy::too_many_arguments)]
fn detect_renames(
    entries: &mut [Entry],
    entry_keys: &[Vec<u8>],
    lmap: &BTreeMap<Vec<u8>, Node>,
    rmap: &BTreeMap<Vec<u8>, Node>,
    left: &Path,
    right: &Path,
    cache: &Mutex<HashCache>,
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize, &str),
    errors: &mut Vec<String>,
) -> Result<(), String> {
    let left_only: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.status == Status::LeftOnly && !e.is_dir)
        .map(|(i, _)| i)
        .collect();
    let right_only: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.status == Status::RightOnly && !e.is_dir)
        .map(|(i, _)| i)
        .collect();
    if left_only.is_empty() || right_only.is_empty() {
        return Ok(());
    }
    let right_sizes: HashSet<u64> = right_only
        .iter()
        .filter_map(|&i| entries[i].right_size)
        .collect();
    let left_sizes: HashSet<u64> = left_only
        .iter()
        .filter_map(|&i| entries[i].left_size)
        .collect();
    // 반대쪽에 같은 크기가 있는 후보만 해시한다.
    let lcands: Vec<usize> = left_only
        .into_iter()
        .filter(|&i| {
            entries[i].left_size.map(|s| right_sizes.contains(&s)).unwrap_or(false)
                && lmap.get(&entry_keys[i]).map(|n| !n.is_special).unwrap_or(false)
        })
        .collect();
    let rcands: Vec<usize> = right_only
        .into_iter()
        .filter(|&i| {
            entries[i].right_size.map(|s| left_sizes.contains(&s)).unwrap_or(false)
                && rmap.get(&entry_keys[i]).map(|n| !n.is_special).unwrap_or(false)
        })
        .collect();
    if lcands.is_empty() || rcands.is_empty() {
        return Ok(());
    }
    // 원본 키로 노드를 찾는다(비UTF-8 이름이 lossy 표시에서 겹쳐도 정확).
    let node_of = |is_left: bool, idx: usize| -> Option<Node> {
        let key = entry_keys.get(idx)?;
        if is_left {
            lmap.get(key).cloned()
        } else {
            rmap.get(key).cloned()
        }
    };
    let mut refs: Vec<FileRef> = Vec::new();
    let mut ref_owner: Vec<(bool, usize)> = Vec::new(); // (왼쪽인가, entry 인덱스)
    for &i in &lcands {
        if let Some(n) = node_of(true, i) {
            refs.push(file_ref(left, &n));
            ref_owner.push((true, i));
        }
    }
    for &i in &rcands {
        if let Some(n) = node_of(false, i) {
            refs.push(file_ref(right, &n));
            ref_owner.push((false, i));
        }
    }
    let total = refs.len();
    let samples = hash_refs(refs.as_slice(), true, cache, cancel, progress, 0, total, "이름변경 후보 해시 중");
    if samples.iter().any(|s| s.is_none()) {
        return Err("비교가 취소되었습니다".to_string());
    }
    // (크기, 샘플해시) -> 오른쪽 후보들
    let mut right_groups: HashMap<(u64, String), Vec<usize>> = HashMap::new();
    let mut sample_of: HashMap<usize, String> = HashMap::new();
    for (k, res) in samples.iter().enumerate() {
        let (is_left, idx) = ref_owner[k];
        match res {
            Some(Ok(h)) => {
                sample_of.insert(idx, h.clone());
                if !is_left {
                    if let Some(size) = entries[idx].right_size {
                        right_groups.entry((size, h.clone())).or_default().push(idx);
                    }
                }
            }
            Some(Err(e)) => errors.push(format!("{}: {e}", entries[idx].rel)),
            None => {}
        }
    }
    // 샘플이 맞는 쌍만 전체 해시로 확정.
    let mut involved: Vec<usize> = Vec::new();
    for &i in &lcands {
        if let (Some(size), Some(h)) = (entries[i].left_size, sample_of.get(&i)) {
            if let Some(group) = right_groups.get(&(size, h.clone())) {
                involved.push(i);
                involved.extend(group.iter().copied());
            }
        }
    }
    involved.sort_unstable();
    involved.dedup();
    if involved.is_empty() {
        return Ok(());
    }
    let mut full_refs: Vec<FileRef> = Vec::new();
    let mut full_owner: Vec<usize> = Vec::new();
    for &i in &involved {
        let is_left = entries[i].status == Status::LeftOnly;
        let root = if is_left { left } else { right };
        if let Some(n) = node_of(is_left, i) {
            full_refs.push(file_ref(root, &n));
            full_owner.push(i);
        }
    }
    let fulls = hash_refs(
        &full_refs,
        false,
        cache,
        cancel,
        progress,
        0,
        full_refs.len(),
        "이름변경 확정 해시 중",
    );
    if fulls.iter().any(|s| s.is_none()) {
        return Err("비교가 취소되었습니다".to_string());
    }
    let mut full_of: HashMap<usize, String> = HashMap::new();
    for (k, res) in fulls.iter().enumerate() {
        match res {
            Some(Ok(h)) => {
                full_of.insert(full_owner[k], h.clone());
            }
            Some(Err(e)) => errors.push(format!("{}: {e}", entries[full_owner[k]].rel)),
            None => {}
        }
    }
    let mut right_full: HashMap<(u64, String), Vec<usize>> = HashMap::new();
    for &i in &rcands {
        if let (Some(size), Some(h)) = (entries[i].right_size, full_of.get(&i)) {
            right_full.entry((size, h.clone())).or_default().push(i);
        }
    }
    let mut used_right: HashSet<usize> = HashSet::new();
    for &i in &lcands {
        let (Some(size), Some(h)) = (entries[i].left_size, full_of.get(&i)) else {
            continue;
        };
        let Some(group) = right_full.get(&(size, h.clone())) else {
            continue;
        };
        let Some(&j) = group.iter().find(|&&j| !used_right.contains(&j)) else {
            continue;
        };
        used_right.insert(j);
        let (lrel, rrel) = (entries[i].rel.clone(), entries[j].rel.clone());
        entries[i].status = Status::Renamed;
        entries[i].renamed_to = Some(rrel);
        note_push(&mut entries[i], "이름 변경 감지 (내용 동일)".to_string());
        entries[j].status = Status::Renamed;
        entries[j].renamed_to = Some(lrel);
        note_push(&mut entries[j], "이름 변경 감지 (내용 동일)".to_string());
    }
    Ok(())
}

/// 두 폴더를 비교한다. 진행 상황은 (완료, 전체, 설명)으로 보고한다.
pub fn compare_folders(
    left: &Path,
    right: &Path,
    criterion: Criterion,
    excludes: &[String],
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize, &str),
) -> Result<CompareResult, String> {
    Ok(compare_internal(left, right, criterion, excludes, cancel, progress)?.result)
}

// ---------------------------------------------------------------- 텍스트 diff

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Same,
    /// 왼쪽에만 있는 줄(삭제).
    Left,
    /// 오른쪽에만 있는 줄(추가).
    Right,
    /// 짝지어진 서로 다른 줄(변경).
    Changed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffKind,
    pub left_no: Option<usize>,
    pub right_no: Option<usize>,
    pub left_text: String,
    pub right_text: String,
    /// Changed 행의 단어 단위 강조용 토큰 (토큰, 바뀜 여부).
    /// 그 외 행에서는 빈 목록.
    #[serde(default)]
    pub left_words: Vec<(String, bool)>,
    #[serde(default)]
    pub right_words: Vec<(String, bool)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextDiff {
    pub lines: Vec<DiffLine>,
    pub same: usize,
    pub changed: usize,
    pub left_only: usize,
    pub right_only: usize,
    /// 5000줄 제한으로 잘렸는지 여부.
    #[serde(default)]
    pub truncated: bool,
}

const MAX_DIFF_LINES: usize = 5000;
/// LCS DP 셀 수 상한. 넘으면 가운데 구간은 매칭 없이 통째로 변경 처리한다.
const MAX_LCS_CELLS: usize = 9_000_000;

/// LCS 매칭 쌍 목록. 공통 앞/뒤를 먼저 잘라내 DP 크기를 줄인다.
fn lcs_matches(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let mut out: Vec<(usize, usize)> = (0..prefix).map(|i| (i, i)).collect();
    let am = &a[prefix..a.len() - suffix];
    let bm = &b[prefix..b.len() - suffix];
    let (n, m) = (am.len(), bm.len());
    if n > 0 && m > 0 && (n + 1) * (m + 1) <= MAX_LCS_CELLS {
        // dp[i][j] = am[i..], bm[j..]의 LCS 길이 (평탄 배열)
        let w = m + 1;
        let mut dp = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * w + j] = if am[i] == bm[j] {
                    dp[(i + 1) * w + j + 1] + 1
                } else {
                    dp[(i + 1) * w + j].max(dp[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < n && j < m {
            if am[i] == bm[j] {
                out.push((prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    for k in 0..suffix {
        out.push((a.len() - suffix + k, b.len() - suffix + k));
    }
    out
}

fn read_text_lines(path: &Path, cap: bool) -> Result<(Vec<String>, bool), String> {
    let bytes = read_regular_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Err(format!(
            "바이너리 파일이라 텍스트 diff를 할 수 없습니다: {}",
            path.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    let truncated = cap && lines.len() > MAX_DIFF_LINES;
    if truncated {
        lines.truncate(MAX_DIFF_LINES);
    }
    Ok((lines, truncated))
}

/// 공백/비공백 런 단위 토큰화 (원문 복원이 가능하도록 공백도 토큰으로 유지).
fn tokenize(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_ws: Option<bool> = None;
    for ch in s.chars() {
        let ws = ch.is_whitespace();
        if cur_ws == Some(ws) {
            cur.push(ch);
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(ch);
            cur_ws = Some(ws);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Changed 행의 단어 단위 강조 토큰을 만든다.
fn word_marks(left: &str, right: &str) -> (Vec<(String, bool)>, Vec<(String, bool)>) {
    let lt = tokenize(left);
    let rt = tokenize(right);
    if (lt.len() + 1) * (rt.len() + 1) > MAX_LCS_CELLS {
        return (
            lt.into_iter().map(|t| (t, true)).collect(),
            rt.into_iter().map(|t| (t, true)).collect(),
        );
    }
    let matches = lcs_matches(&lt, &rt);
    let l_same: HashSet<usize> = matches.iter().map(|&(i, _)| i).collect();
    let r_same: HashSet<usize> = matches.iter().map(|&(_, j)| j).collect();
    (
        lt.into_iter()
            .enumerate()
            .map(|(i, t)| (t, !l_same.contains(&i)))
            .collect(),
        rt.into_iter()
            .enumerate()
            .map(|(j, t)| (t, !r_same.contains(&j)))
            .collect(),
    )
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 줄 단위 diff(LCS). 연속된 삭제/추가 블록은 Changed 행으로 짝짓는다.
/// `ignore_whitespace`면 공백 차이를 무시하고 비교한다(표시는 원문).
pub fn diff_lines(left: &[String], right: &[String], ignore_whitespace: bool) -> TextDiff {
    let (ln, rn);
    let (la, ra): (&[String], &[String]) = if ignore_whitespace {
        ln = left.iter().map(|s| normalize_ws(s)).collect::<Vec<_>>();
        rn = right.iter().map(|s| normalize_ws(s)).collect::<Vec<_>>();
        (&ln, &rn)
    } else {
        (left, right)
    };
    let matches = lcs_matches(la, ra);
    let mut lines: Vec<DiffLine> = Vec::new();
    let (mut pi, mut pj) = (0usize, 0usize);
    // 매칭 사이 구간(삭제/추가 블록)을 Changed/Left/Right 행으로 펼친다.
    let emit_block = |lines: &mut Vec<DiffLine>, li: usize, lj: usize, ri: usize, rj: usize| {
        let pairs = (lj - li).min(rj - ri);
        for k in 0..pairs {
            let (lw, rw) = word_marks(&left[li + k], &right[ri + k]);
            lines.push(DiffLine {
                kind: DiffKind::Changed,
                left_no: Some(li + k + 1),
                right_no: Some(ri + k + 1),
                left_text: left[li + k].clone(),
                right_text: right[ri + k].clone(),
                left_words: lw,
                right_words: rw,
            });
        }
        for i in li + pairs..lj {
            lines.push(DiffLine {
                kind: DiffKind::Left,
                left_no: Some(i + 1),
                right_no: None,
                left_text: left[i].clone(),
                right_text: String::new(),
                left_words: Vec::new(),
                right_words: Vec::new(),
            });
        }
        for j in ri + pairs..rj {
            lines.push(DiffLine {
                kind: DiffKind::Right,
                left_no: None,
                right_no: Some(j + 1),
                left_text: String::new(),
                right_text: right[j].clone(),
                left_words: Vec::new(),
                right_words: Vec::new(),
            });
        }
    };
    for &(i, j) in &matches {
        emit_block(&mut lines, pi, i, pj, j);
        lines.push(DiffLine {
            kind: DiffKind::Same,
            left_no: Some(i + 1),
            right_no: Some(j + 1),
            left_text: left[i].clone(),
            right_text: right[j].clone(),
            left_words: Vec::new(),
            right_words: Vec::new(),
        });
        pi = i + 1;
        pj = j + 1;
    }
    emit_block(&mut lines, pi, left.len(), pj, right.len());

    let mut diff = TextDiff {
        lines,
        same: 0,
        changed: 0,
        left_only: 0,
        right_only: 0,
        truncated: false,
    };
    for l in &diff.lines {
        match l.kind {
            DiffKind::Same => diff.same += 1,
            DiffKind::Changed => diff.changed += 1,
            DiffKind::Left => diff.left_only += 1,
            DiffKind::Right => diff.right_only += 1,
        }
    }
    diff
}

pub fn diff_text_files(
    left: &Path,
    right: &Path,
    ignore_whitespace: bool,
) -> Result<TextDiff, String> {
    let (l, lt) = read_text_lines(left, true)?;
    let (r, rt) = read_text_lines(right, true)?;
    let mut diff = diff_lines(&l, &r, ignore_whitespace);
    diff.truncated = lt || rt;
    Ok(diff)
}

// ---------------------------------------------------------------- 바이너리(hex) diff

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexRow {
    pub offset: u64,
    /// 16바이트 hex + ASCII. 파일이 짧으면 빈칸으로 채운다.
    pub left: String,
    pub right: String,
    pub same: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexDiff {
    pub rows: Vec<HexRow>,
    /// 전체 파일 기준 같은 바이트 수.
    pub same_bytes: u64,
    /// 전체 파일 기준 다른 바이트 수(한쪽에만 있는 바이트 포함).
    pub diff_bytes: u64,
    /// 4096행 제한으로 잘렸는지 여부.
    pub truncated: bool,
}

const MAX_HEX_ROWS: usize = 4096;

fn hex_row_text(bytes: &[u8]) -> String {
    let mut hex_part = String::new();
    for i in 0..16 {
        if i > 0 {
            hex_part.push(' ');
        }
        if i < bytes.len() {
            hex_part.push_str(&format!("{:02x}", bytes[i]));
        } else {
            hex_part.push_str("  ");
        }
    }
    let ascii: String = (0..16)
        .map(|i| {
            if i < bytes.len() && (0x20..0x7f).contains(&bytes[i]) {
                bytes[i] as char
            } else if i < bytes.len() {
                '.'
            } else {
                ' '
            }
        })
        .collect();
    format!("{hex_part}  |{ascii}|")
}

/// 바이너리 hex diff. 앞 4096행(64KiB)만 행으로 만들고,
/// same/diff 바이트 수는 전체 파일을 스트리밍으로 센다.
pub fn hex_diff(left: &Path, right: &Path) -> Result<HexDiff, String> {
    let mut lf = open_regular_file(left).map_err(|e| format!("{}: {e}", left.display()))?;
    let mut rf = open_regular_file(right).map_err(|e| format!("{}: {e}", right.display()))?;
    let mut rows: Vec<HexRow> = Vec::new();
    let (mut same_bytes, mut diff_bytes) = (0u64, 0u64);
    let mut offset: u64 = 0;
    let mut truncated = false;
    loop {
        let mut lb = vec![0u8; 64 * 1024];
        let mut rb = vec![0u8; 64 * 1024];
        let ln = read_full(&mut lf, &mut lb)?;
        let rn = read_full(&mut rf, &mut rb)?;
        if ln == 0 && rn == 0 {
            break;
        }
        lb.truncate(ln);
        rb.truncate(rn);
        let max = ln.max(rn);
        for i in 0..max {
            if i < ln && i < rn && lb[i] == rb[i] {
                same_bytes += 1;
            } else {
                diff_bytes += 1;
            }
        }
        if rows.len() < MAX_HEX_ROWS {
            let mut pos = 0;
            while pos < max && rows.len() < MAX_HEX_ROWS {
                let lend = (pos + 16).min(ln);
                let rend = (pos + 16).min(rn);
                let lchunk = if pos < ln { &lb[pos..lend] } else { &[] };
                let rchunk = if pos < rn { &rb[pos..rend] } else { &[] };
                rows.push(HexRow {
                    offset: offset + pos as u64,
                    left: hex_row_text(lchunk),
                    right: hex_row_text(rchunk),
                    same: lchunk == rchunk,
                });
                pos += 16;
            }
            if pos < max {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        offset += max as u64;
        if ln == 0 || rn == 0 {
            // 한쪽이 끝났으면 나머지는 전부 diff로 세며 행만 채운다.
            // (위 루프가 이미 이번 청크를 처리했고, 다음 반복에서 계속된다.)
            if ln == 0 && rn == 0 {
                break;
            }
        }
    }
    Ok(HexDiff {
        rows,
        same_bytes,
        diff_bytes,
        truncated,
    })
}

fn read_full(f: &mut fs::File, buf: &mut [u8]) -> Result<usize, String> {
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(filled)
}

// ---------------------------------------------------------------- 이미지 비교

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageCompare {
    pub left_w: u32,
    pub left_h: u32,
    pub right_w: u32,
    pub right_h: u32,
    /// 파일 바이트 해시(BLAKE3)가 같은지.
    pub same_hash: bool,
    /// 크기가 같을 때 픽셀이 다른 비율(0.0~1.0). 크기가 다르면 None.
    pub pixel_diff_ratio: Option<f64>,
    pub note: String,
}

/// 이미지 비교. 디코딩 실패는 오류가 아니라 note에 담는다.
pub fn image_compare(left: &Path, right: &Path) -> ImageCompare {
    let lh = hash_file_blake3(left).ok();
    let rh = hash_file_blake3(right).ok();
    let same_hash = lh.is_some() && lh == rh;
    let mut notes: Vec<String> = Vec::new();
    let decode = |path: &Path, side: &str, notes: &mut Vec<String>| {
        match read_regular_file(path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                image::ImageReader::new(std::io::Cursor::new(bytes))
                    .with_guessed_format()
                    .map_err(|e| e.to_string())
            })
            .and_then(|r| r.decode().map_err(|e| e.to_string()))
        {
            Ok(img) => Some(img),
            Err(e) => {
                notes.push(format!("{side} 이미지 디코딩 실패: {e}"));
                None
            }
        }
    };
    // EXIF 방향을 적용한 표시 크기·픽셀로 비교한다(휴대전화 사진).
    let li = decode(left, "왼쪽", &mut notes)
        .map(|img| orient_image(img, exif_orientation(left)));
    let ri = decode(right, "오른쪽", &mut notes)
        .map(|img| orient_image(img, exif_orientation(right)));
    use image::GenericImageView;
    let (lw, lhgt) = li.as_ref().map(|i| i.dimensions()).unwrap_or((0, 0));
    let (rw, rhgt) = ri.as_ref().map(|i| i.dimensions()).unwrap_or((0, 0));
    let mut ratio = None;
    if let (Some(a), Some(b)) = (&li, &ri) {
        if a.dimensions() == b.dimensions() {
            let (pa, pb) = (a.to_rgba8(), b.to_rgba8());
            let total = (lw as u64) * (lhgt as u64);
            if total > 0 {
                let diff = pa
                    .as_raw()
                    .chunks_exact(4)
                    .zip(pb.as_raw().chunks_exact(4))
                    .filter(|(x, y)| x != y)
                    .count() as u64;
                ratio = Some(diff as f64 / total as f64);
            } else {
                ratio = Some(0.0);
            }
        } else {
            notes.push(format!("이미지 크기가 다릅니다 ({lw}x{lhgt} ≠ {rw}x{rhgt})"));
        }
    }
    ImageCompare {
        left_w: lw,
        left_h: lhgt,
        right_w: rw,
        right_h: rhgt,
        same_hash,
        pixel_diff_ratio: ratio,
        note: notes.join("; "),
    }
}

// ---------------------------------------------------------------- 아카이브 비교

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub name: String,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    /// 같은 이름 항목이 아카이브 안에 몇 개 있는지(중복 이름 감지).
    #[serde(default)]
    pub left_count: usize,
    #[serde(default)]
    pub right_count: usize,
    /// 크기 기준 상태 (Same/Different/LeftOnly/RightOnly).
    pub status: Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveCompare {
    pub entries: Vec<ArchiveEntry>,
    pub note: String,
}

fn le_u16(b: &[u8], off: usize) -> Option<u16> {
    b.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}
fn le_u32(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn le_u64(b: &[u8], off: usize) -> Option<u64> {
    b.get(off..off + 8).map(|s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

fn normalize_archive_name(name: &str) -> String {
    let n = name.replace('\\', "/");
    let n = n.strip_prefix("./").unwrap_or(&n);
    n.trim_end_matches('/').to_string()
}

/// ZIP 중앙 디렉터리를 직접 파싱해 (이름, 압축 해제 크기) 목록을 얻는다.
fn zip_entries(path: &Path) -> Result<Vec<(String, u64)>, String> {
    let mut f = open_regular_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    if len < 22 {
        return Err(format!("ZIP 파일이 너무 작습니다: {}", path.display()));
    }
    // EOCD는 파일 끝 최대 64KiB 주석 앞에 있다.
    let tail_len = len.min(22 + 65535);
    f.seek(SeekFrom::Start(len - tail_len))
        .map_err(|e| e.to_string())?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;
    // EOCD 후보는 주석 길이가 파일 끝과 정확히 맞아야 진짜다.
    // 주석 안에 우연히(또는 악의적으로) 든 EOCD 시그니처를 잡으면
    // 중앙 디렉터리를 엉뚱하게 읽는다.
    let mut eocd: Option<usize> = None;
    if tail_len >= 22 {
        for i in (0..=tail.len() - 22).rev() {
            if le_u32(&tail, i) == Some(0x0605_4b50) {
                let comment_len = le_u16(&tail, i + 20).unwrap_or(0) as usize;
                if i + 22 + comment_len == tail.len() {
                    eocd = Some(i);
                    break;
                }
            }
        }
    }
    let eocd = eocd.ok_or_else(|| format!("ZIP 중앙 디렉터리를 찾을 수 없습니다: {}", path.display()))?;
    let mut count = le_u16(&tail, eocd + 10).unwrap_or(0) as u64;
    let mut cd_size = le_u32(&tail, eocd + 12).unwrap_or(0) as u64;
    let mut cd_offset = le_u32(&tail, eocd + 16).unwrap_or(0) as u64;
    if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        // ZIP64: EOCD 바로 앞의 locator(PK\x06\x07)가 ZIP64 EOCD
        // 레코드(PK\x06\x06) 위치를 가리킨다.
        let eocd_abs = len - tail_len + eocd as u64;
        if eocd_abs < 20 {
            return Err(format!("ZIP64 locator가 없습니다: {}", path.display()));
        }
        let mut loc = [0u8; 20];
        f.seek(SeekFrom::Start(eocd_abs - 20))
            .map_err(|e| e.to_string())?;
        f.read_exact(&mut loc).map_err(|e| e.to_string())?;
        if le_u32(&loc, 0) != Some(0x0706_4b50) {
            return Err(format!("ZIP64 locator를 찾을 수 없습니다: {}", path.display()));
        }
        let rec_offset = le_u64(&loc, 8).unwrap_or(0);
        let mut rec = [0u8; 56];
        f.seek(SeekFrom::Start(rec_offset))
            .map_err(|e| e.to_string())?;
        f.read_exact(&mut rec)
            .map_err(|_| format!("ZIP64 EOCD 레코드를 읽을 수 없습니다: {}", path.display()))?;
        if le_u32(&rec, 0) != Some(0x0606_4b50) {
            return Err(format!("ZIP64 EOCD 레코드가 잘못됐습니다: {}", path.display()));
        }
        count = le_u64(&rec, 32).unwrap_or(0);
        cd_size = le_u64(&rec, 40).unwrap_or(0);
        cd_offset = le_u64(&rec, 48).unwrap_or(0);
    }
    if cd_offset + cd_size > len {
        return Err(format!("ZIP 중앙 디렉터리 범위가 잘못됐습니다: {}", path.display()));
    }
    f.seek(SeekFrom::Start(cd_offset))
        .map_err(|e| e.to_string())?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= cd.len() {
        if le_u32(&cd, pos) != Some(0x0201_4b50) {
            return Err(format!(
                "ZIP 중앙 디렉터리가 손상됐습니다: {}",
                path.display()
            ));
        }
        let mut size = le_u32(&cd, pos + 24).unwrap_or(0) as u64;
        let name_len = le_u16(&cd, pos + 28).unwrap_or(0) as usize;
        let extra_len = le_u16(&cd, pos + 30).unwrap_or(0) as usize;
        let comment_len = le_u16(&cd, pos + 32).unwrap_or(0) as usize;
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end > cd.len() || name_end + extra_len + comment_len > cd.len() {
            return Err(format!(
                "ZIP 중앙 디렉터리가 잘렸습니다: {}",
                path.display()
            ));
        }
        // ZIP64 extra 필드(0x0001): 크기가 0xFFFFFFFF면 첫 u64가 실제 크기.
        if size == 0xFFFF_FFFF {
            let mut epos = name_end;
            let eend = (name_end + extra_len).min(cd.len());
            while epos + 4 <= eend {
                let tag = le_u16(&cd, epos).unwrap_or(0);
                let elen = le_u16(&cd, epos + 2).unwrap_or(0) as usize;
                if tag == 0x0001 {
                    if let Some(v) = le_u64(&cd, epos + 4) {
                        size = v;
                    }
                    break;
                }
                epos += 4 + elen;
            }
        }
        let name = String::from_utf8_lossy(&cd[name_start..name_end]).into_owned();
        let name = normalize_archive_name(&name);
        if !name.is_empty() {
            out.push((name, size));
        }
        pos = name_end + extra_len + comment_len;
    }
    if pos != cd.len() {
        return Err(format!(
            "ZIP 중앙 디렉터리가 잘렸습니다: {}",
            path.display()
        ));
    }
    let _ = count; // 항목 수는 CD 파싱 결과로 확정한다
    Ok(out)
}

fn tar_octal(field: &[u8]) -> u64 {
    if !field.is_empty() && field[0] & 0x80 != 0 {
        // GNU base-256
        let mut v: u64 = (field[0] & 0x7f) as u64;
        for &b in &field[1..] {
            v = (v << 8) | b as u64;
        }
        return v;
    }
    let s: String = field
        .iter()
        .take_while(|&&b| b != 0)
        .map(|&b| b as char)
        .collect();
    u64::from_str_radix(s.trim(), 8).unwrap_or(0)
}

fn tar_checksum_ok(block: &[u8]) -> bool {
    if block.len() < 512 {
        return false;
    }
    let stored = tar_octal(&block[148..156]);
    let sum: u64 = block[..512]
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                b' ' as u64
            } else {
                b as u64
            }
        })
        .sum();
    stored == sum
}

fn tar_string(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

/// TAR 헤더를 직접 파싱해 (이름, 크기) 목록을 얻는다.
/// ustar prefix, GNU 긴 이름('L'), pax 확장 헤더('x'의 path=)를 처리한다.
fn tar_entries(path: &Path) -> Result<Vec<(String, u64)>, String> {
    let mut f = open_regular_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut out = Vec::new();
    let mut long_name: Option<String> = None;
    let mut pax_name: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    loop {
        let pos = f.stream_position().map_err(|e| e.to_string())?;
        if pos >= file_len {
            break; // 블록 경계에서 정확히 끝남
        }
        if file_len - pos < 512 {
            return Err(format!("TAR 파일이 잘렸습니다: {}", path.display()));
        }
        let mut block = [0u8; 512];
        f.read_exact(&mut block)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if block.iter().all(|&b| b == 0) {
            break; // 종료 블록
        }
        let header_size = tar_octal(&block[124..136]);
        let typeflag = block[156];
        // pax size= 가 있으면 헤더 크기(8GiB 제한)를 덮는다.
        let size = if matches!(typeflag, b'x' | b'g' | b'L') {
            header_size
        } else {
            pax_size.take().unwrap_or(header_size)
        };
        let data_blocks = size.div_ceil(512);
        let data_start = f.stream_position().map_err(|e| e.to_string())?;
        if data_start + data_blocks * 512 > file_len {
            return Err(format!(
                "TAR 파일이 잘렸습니다 (항목 데이터 부족): {}",
                path.display()
            ));
        }
        let read_data = |f: &mut fs::File, size: u64| -> Result<Vec<u8>, String> {
            let cap = size.min(1024 * 1024) as usize;
            let mut buf = vec![0u8; cap];
            f.read_exact(&mut buf).map_err(|e| e.to_string())?;
            let rest = data_blocks * 512 - cap as u64;
            if rest > 0 {
                f.seek(SeekFrom::Current(rest as i64))
                    .map_err(|e| e.to_string())?;
            }
            Ok(buf)
        };
        match typeflag {
            b'L' => {
                // GNU 긴 이름: 데이터가 다음 항목 이름.
                let data = read_data(&mut f, size)?;
                long_name = Some(tar_string(&data));
            }
            b'x' | b'g' => {
                // pax 확장 헤더: "길이 키=값\n" 레코드에서 path를 찾는다.
                let data = read_data(&mut f, size)?;
                if typeflag == b'x' {
                    let text = String::from_utf8_lossy(&data);
                    for rec in text.lines() {
                        if let Some(eq) = rec.find('=') {
                            let key = rec[..eq].split_whitespace().last().unwrap_or("");
                            if key == "path" {
                                pax_name = Some(rec[eq + 1..].to_string());
                            } else if key == "size" {
                                pax_size = rec[eq + 1..].trim().parse::<u64>().ok();
                            }
                        }
                    }
                }
            }
            _ => {
                let name = if let Some(n) = pax_name.take() {
                    n
                } else if let Some(n) = long_name.take() {
                    n
                } else {
                    let base = tar_string(&block[0..100]);
                    let prefix = tar_string(&block[345..500]);
                    if prefix.is_empty() {
                        base
                    } else {
                        format!("{prefix}/{base}")
                    }
                };
                let name = normalize_archive_name(&name);
                if !name.is_empty() {
                    out.push((name, if typeflag == b'5' { 0 } else { size }));
                }
                if data_blocks > 0 {
                    f.seek(SeekFrom::Current((data_blocks * 512) as i64))
                        .map_err(|e| e.to_string())?;
                }
            }
        }
    }
    Ok(out)
}

/// 파일 내용으로 형식을 판별해 내부 목록을 읽는다. zip/tar만 지원.
fn archive_entries(path: &Path) -> Result<(Vec<(String, u64)>, &'static str), String> {
    let mut f = open_regular_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut head = [0u8; 512];
    let n = read_full(&mut f, &mut head)?;
    let is_zip = n >= 4
        && head[0] == b'P'
        && head[1] == b'K'
        && matches!((head[2], head[3]), (3, 4) | (5, 6) | (7, 8));
    if is_zip {
        return Ok((zip_entries(path)?, "zip"));
    }
    let is_tar = n >= 512
        && (tar_checksum_ok(&head)
            || head[257..].starts_with(b"ustar"));
    if is_tar {
        return Ok((tar_entries(path)?, "tar"));
    }
    Err(format!(
        "지원하지 않는 아카이브 형식입니다 (zip/tar만 가능, 압축 tar 미지원): {}",
        path.display()
    ))
}

/// 두 아카이브(zip/tar)의 내부 목록을 이름+크기 기준으로 비교한다.
pub fn archive_compare(left: &Path, right: &Path) -> Result<ArchiveCompare, String> {
    let (l, lfmt) = archive_entries(left)?;
    let (r, rfmt) = archive_entries(right)?;
    // 같은 이름이 여러 번 들어 있으면 개수와 크기 목록까지 비교한다
    // (마지막 것만 남기면 중복 항목 차이가 사라진다).
    let group = |items: Vec<(String, u64)>| -> BTreeMap<String, Vec<u64>> {
        let mut map: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (name, size) in items {
            map.entry(name).or_default().push(size);
        }
        for sizes in map.values_mut() {
            sizes.sort_unstable();
        }
        map
    };
    let lmap = group(l);
    let rmap = group(r);
    let mut names: Vec<&String> = lmap.keys().chain(rmap.keys()).collect();
    names.sort();
    names.dedup();
    let mut dup_note = String::new();
    let entries: Vec<ArchiveEntry> = names
        .into_iter()
        .map(|name| {
            let ls = lmap.get(name);
            let rs = rmap.get(name);
            if ls.map(|v| v.len()).unwrap_or(0) > 1 || rs.map(|v| v.len()).unwrap_or(0) > 1 {
                dup_note = ", 중복 이름 항목 있음".to_string();
            }
            let status = match (ls, rs) {
                (Some(a), Some(b)) if a == b => Status::Same,
                (Some(_), Some(_)) => Status::Different,
                (Some(_), None) => Status::LeftOnly,
                (None, Some(_)) => Status::RightOnly,
                (None, None) => Status::Same,
            };
            ArchiveEntry {
                name: name.clone(),
                left_size: ls.and_then(|v| v.last().copied()),
                right_size: rs.and_then(|v| v.last().copied()),
                left_count: ls.map(|v| v.len()).unwrap_or(0),
                right_count: rs.map(|v| v.len()).unwrap_or(0),
                status,
            }
        })
        .collect();
    Ok(ArchiveCompare {
        entries,
        note: format!(
            "{lfmt} ↔ {rfmt}, 이름+크기 기준 비교 (내용 해시는 비교하지 않음){dup_note}"
        ),
    })
}

// ---------------------------------------------------------------- 3-way 비교·병합

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreeEntry {
    pub rel: String,
    pub is_dir: bool,
    /// 한국어 상태: base와 같음/왼쪽 변경/오른쪽 변경/양쪽 변경(같음)/
    /// 충돌/왼쪽 추가/오른쪽 추가/양쪽 추가(같음)/왼쪽 삭제/오른쪽 삭제/양쪽 삭제
    pub status: String,
    pub base_size: Option<u64>,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    pub base_mtime: Option<i64>,
    pub left_mtime: Option<i64>,
    pub right_mtime: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreeResult {
    pub entries: Vec<ThreeEntry>,
    /// 상태 문자열별 개수.
    pub summary: HashMap<String, usize>,
}

fn nodes_equal(a: Option<&Node>, b: Option<&Node>, criterion: Criterion) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            if x.is_dir && y.is_dir {
                return true;
            }
            if x.is_dir != y.is_dir {
                return false;
            }
            if x.is_symlink && y.is_symlink {
                return x.link_target == y.link_target;
            }
            if x.is_special || y.is_special {
                return false;
            }
            match criterion {
                Criterion::Size => x.size == y.size,
                Criterion::SizeDate => x.size == y.size && (x.mtime - y.mtime).abs() <= 2,
                // 수정시간이 같아도 해시가 같아야 동일하다.
                Criterion::Hash => {
                    x.size == y.size && x.hash.is_some() && x.hash == y.hash
                }
            }
        }
        _ => false,
    }
}

/// base/왼쪽/오른쪽 3-way 비교. 어느 쪽이 바뀌었는지 판정한다.
pub fn compare_three(
    base: &Path,
    left: &Path,
    right: &Path,
    criterion: Criterion,
    excludes: &[String],
) -> Result<ThreeResult, String> {
    let (bscan, lscan, rscan) = std::thread::scope(|s| {
        let bh = s.spawn(|| scan(base, excludes));
        let lh = s.spawn(|| scan(left, excludes));
        let rh = s.spawn(|| scan(right, excludes));
        let b = bh.join().map_err(|_| "base 스캔 스레드 오류".to_string())?;
        let l = lh.join().map_err(|_| "왼쪽 스캔 스레드 오류".to_string())?;
        let r = rh.join().map_err(|_| "오른쪽 스캔 스레드 오류".to_string())?;
        Ok::<_, String>((b?, l?, r?))
    })?;
    let mut maps = [bscan.map, lscan.map, rscan.map];
    let roots = [base, left, right];

    if criterion == Criterion::Hash {
        // 다른 쪽과 크기가 같은 파일은 수정시간과 무관하게 전체 해시(캐시 사용).
        let mut refs: Vec<FileRef> = Vec::new();
        let mut owners: Vec<(usize, Vec<u8>)> = Vec::new();
        let mut keys: Vec<Vec<u8>> = maps
            .iter()
            .flat_map(|m| m.keys().cloned())
            .collect();
        keys.sort();
        keys.dedup();
        for key in &keys {
            for side in 0..3 {
                let Some(node) = maps[side].get(key) else {
                    continue;
                };
                if node.is_dir || node.is_special {
                    continue;
                }
                let needs = (0..3).any(|other| {
                    other != side
                        && maps[other]
                            .get(key)
                            .map(|o| !o.is_dir && o.size == node.size)
                            == Some(true)
                });
                if needs {
                    refs.push(file_ref(roots[side], node));
                    owners.push((side, key.clone()));
                }
            }
        }
        let cache = Mutex::new(HashCache::load());
        let cancel = AtomicBool::new(false);
        let noop = |_: usize, _: usize, _: &str| {};
        let hashes = hash_refs(&refs, false, &cache, &cancel, &noop, 0, refs.len(), "");
        lock_cache(&cache).save();
        for (k, res) in hashes.iter().enumerate() {
            if let Some(Ok(h)) = res {
                let (side, key) = &owners[k];
                if let Some(node) = maps[*side].get_mut(key) {
                    node.hash = Some(h.clone());
                }
            }
        }
    }

    let mut keys: Vec<&Vec<u8>> = maps.iter().flat_map(|m| m.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut entries = Vec::new();
    let mut summary: HashMap<String, usize> = HashMap::new();
    for key in keys {
        let b = maps[0].get(key);
        let l = maps[1].get(key);
        let r = maps[2].get(key);
        let Some(any) = b.or(l).or(r) else { continue };
        let l_same = nodes_equal(b, l, criterion);
        let r_same = nodes_equal(b, r, criterion);
        let lr_same = nodes_equal(l, r, criterion);
        let status = if b.is_some() {
            match (l_same, r_same) {
                (true, true) => "base와 같음",
                (false, true) => {
                    if l.is_none() {
                        "왼쪽 삭제"
                    } else {
                        "왼쪽 변경"
                    }
                }
                (true, false) => {
                    if r.is_none() {
                        "오른쪽 삭제"
                    } else {
                        "오른쪽 변경"
                    }
                }
                (false, false) => {
                    if l.is_none() && r.is_none() {
                        "양쪽 삭제"
                    } else if lr_same {
                        "양쪽 변경(같음)"
                    } else {
                        "충돌"
                    }
                }
            }
        } else {
            match (l.is_some(), r.is_some()) {
                (true, false) => "왼쪽 추가",
                (false, true) => "오른쪽 추가",
                (true, true) => {
                    if lr_same {
                        "양쪽 추가(같음)"
                    } else {
                        "충돌"
                    }
                }
                (false, false) => "base와 같음",
            }
        };
        *summary.entry(status.to_string()).or_insert(0) += 1;
        entries.push(ThreeEntry {
            rel: any.rel.clone(),
            is_dir: any.is_dir,
            status: status.to_string(),
            base_size: b.filter(|n| !n.is_dir).map(|n| n.size),
            left_size: l.filter(|n| !n.is_dir).map(|n| n.size),
            right_size: r.filter(|n| !n.is_dir).map(|n| n.size),
            base_mtime: b.map(|n| n.mtime),
            left_mtime: l.map(|n| n.mtime),
            right_mtime: r.map(|n| n.mtime),
        });
    }
    Ok(ThreeResult { entries, summary })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeResult {
    pub text: String,
    pub conflicts: usize,
}

/// diff3 방식 3-way 텍스트 병합. 한쪽만 바꾼 구간은 자동 병합하고,
/// 양쪽이 다르게 바꾼 구간은 충돌 마커로 표시한다.
pub fn merge_text(base: &Path, left: &Path, right: &Path) -> Result<MergeResult, String> {
    let (b, _) = read_text_lines(base, false)?;
    let (l, _) = read_text_lines(left, false)?;
    let (r, _) = read_text_lines(right, false)?;
    Ok(merge_lines(&b, &l, &r))
}

fn merge_lines(base: &[String], left: &[String], right: &[String]) -> MergeResult {
    let bl: HashMap<usize, usize> = lcs_matches(base, left).into_iter().collect();
    let br: HashMap<usize, usize> = lcs_matches(base, right).into_iter().collect();
    // 양쪽 모두와 매칭된 base 줄이 안정 앵커다.
    let mut anchors: Vec<(usize, usize, usize)> = bl
        .iter()
        .filter_map(|(&bi, &li)| br.get(&bi).map(|&ri| (bi, li, ri)))
        .collect();
    anchors.sort();
    anchors.push((base.len(), left.len(), right.len())); // 센티넬

    let mut out: Vec<String> = Vec::new();
    let mut conflicts = 0usize;
    let (mut pb, mut pl, mut pr) = (0usize, 0usize, 0usize);
    for &(bi, li, ri) in &anchors {
        let bchunk = &base[pb..bi];
        let lchunk = &left[pl..li];
        let rchunk = &right[pr..ri];
        if lchunk == bchunk {
            out.extend(rchunk.iter().cloned());
        } else if rchunk == bchunk {
            out.extend(lchunk.iter().cloned());
        } else if lchunk == rchunk {
            out.extend(lchunk.iter().cloned());
        } else if bchunk.len() == lchunk.len()
            && bchunk.len() == rchunk.len()
            && (0..bchunk.len()).all(|i| lchunk[i] == bchunk[i] || rchunk[i] == bchunk[i] || lchunk[i] == rchunk[i])
        {
            // 인접 줄을 각자 바꾼 경우: 줄 단위로 자동 병합.
            for i in 0..bchunk.len() {
                if lchunk[i] == bchunk[i] {
                    out.push(rchunk[i].clone());
                } else {
                    out.push(lchunk[i].clone());
                }
            }
        } else {
            conflicts += 1;
            out.push("<<<<<<< 왼쪽".to_string());
            out.extend(lchunk.iter().cloned());
            out.push("=======".to_string());
            out.extend(rchunk.iter().cloned());
            out.push(">>>>>>> 오른쪽".to_string());
        }
        if bi < base.len() {
            out.push(base[bi].clone());
            pb = bi + 1;
            pl = li + 1;
            pr = ri + 1;
        }
    }
    let mut text = out.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    MergeResult { text, conflicts }
}

// ---------------------------------------------------------------- 동기화

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    LeftToRight,
    RightToLeft,
}

/// 동기화 계획 시점의 파일 스탬프. 실행 직전 재스캔 결과와 비교해
/// 미리보기 이후 변경(새 파일·수정·삭제)을 감지한다.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStamp {
    pub size: u64,
    pub mtime: i64,
    pub mtime_nanos: i64,
    pub ctime: i64,
    pub ctime_nanos: i64,
    pub inode: u64,
    pub dev: u64,
    pub is_symlink: bool,
    #[serde(default)]
    pub link_target: Option<String>,
}

impl SyncStamp {
    fn of_node(n: &Node) -> Self {
        SyncStamp {
            size: n.size,
            mtime: n.mtime,
            mtime_nanos: n.mtime_nanos,
            ctime: n.ctime,
            ctime_nanos: n.ctime_nanos,
            inode: n.inode,
            dev: n.dev,
            is_symlink: n.is_symlink,
            link_target: n
                .link_target
                .as_ref()
                .map(|t| t.to_string_lossy().into_owned()),
        }
    }
    /// 현재 경로의 스탬프 (심링크면 대상 기준). 없으면 None.
    fn of_path(path: &Path) -> Option<Self> {
        let link_md = fs::symlink_metadata(path).ok()?;
        let is_symlink = link_md.file_type().is_symlink();
        let stamp_md = if is_symlink {
            fs::metadata(path).ok().filter(|m| m.is_file())?
        } else if link_md.is_file() {
            link_md.clone()
        } else {
            return None;
        };
        let (mtime, mtime_nanos) = mtime_parts(&stamp_md);
        let (ctime, ctime_nanos) = ctime_parts(&stamp_md);
        Some(SyncStamp {
            size: stamp_md.len(),
            mtime,
            mtime_nanos,
            ctime,
            ctime_nanos,
            inode: inode_of(&stamp_md),
            dev: dev_of(&stamp_md),
            is_symlink,
            link_target: if is_symlink {
                fs::read_link(path)
                    .ok()
                    .map(|t| t.to_string_lossy().into_owned())
            } else {
                None
            },
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncAction {
    Copy,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncItem {
    pub rel: String,
    pub action: SyncAction,
    pub bytes: u64,
    /// 복사 원본 스탬프 (삭제 항목은 None).
    #[serde(default)]
    pub src: Option<SyncStamp>,
    /// 목적지 스탬프. 복사 항목에서 None이면 새로 생기는 파일이다.
    #[serde(default)]
    pub dst: Option<SyncStamp>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncPlan {
    /// 복사할 상대 경로.
    pub copy: Vec<String>,
    /// 미러 모드에서 휴지통으로 보낼 목적지 전용 상대 경로.
    pub delete: Vec<String>,
    /// 복사 총 바이트.
    pub bytes: u64,
    /// 스탬프까지 포함한 실행 목록. 실행은 이 목록 그대로만 한다.
    #[serde(default)]
    pub items: Vec<SyncItem>,
    /// 특수 파일·이름 충돌 등으로 제외된 항목 설명.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// items의 해시 (미리보기와 실행이 같은 계획인지 확인용).
    #[serde(default)]
    pub fingerprint: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub copied: usize,
    pub deleted: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
    /// 복사/삭제가 끝난 상대 경로.
    pub done_paths: Vec<String>,
    /// 덮어쓰기 전에 휴지통/백업으로 비켜 둔 옛 버전 개수.
    #[serde(default)]
    pub backed_up: usize,
    /// 미리보기 이후 변경이 감지돼 아무것도 실행하지 않았으면 true.
    /// 다시 미리보기부터 해야 한다.
    #[serde(default)]
    pub needs_repreview: bool,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn plan_from_internal(
    internal: &CompareInternal,
    direction: Direction,
    selected: Option<&[String]>,
    mirror_delete: bool,
) -> SyncPlan {
    let selected_set: Option<HashSet<&str>> =
        selected.map(|s| s.iter().map(|x| x.as_str()).collect());
    let mut plan = SyncPlan::default();
    for (idx, e) in internal.result.entries.iter().enumerate() {
        if e.is_dir {
            continue;
        }
        if let Some(set) = &selected_set {
            if !set.contains(e.rel.as_str()) {
                continue;
            }
        }
        // Renamed/CaseOnly는 반대쪽에 같은 내용이 이미 있어 복사/삭제하지 않는다.
        let (need_copy, dest_only) = match direction {
            Direction::LeftToRight => (
                matches!(e.status, Status::Different | Status::LeftOnly),
                e.status == Status::RightOnly,
            ),
            Direction::RightToLeft => (
                matches!(e.status, Status::Different | Status::RightOnly),
                e.status == Status::LeftOnly,
            ),
        };
        if !need_copy && !(mirror_delete && dest_only) {
            continue;
        }
        let key = &internal.entry_keys[idx];
        let (src_node, dst_node) = match direction {
            Direction::LeftToRight => (internal.lmap.get(key), internal.rmap.get(key)),
            Direction::RightToLeft => (internal.rmap.get(key), internal.lmap.get(key)),
        };
        if internal.ambiguous.contains(&e.rel) {
            plan.warnings.push(format!(
                "{}: 비UTF-8 파일명 표시가 겹쳐 안전하게 동기화할 수 없어 제외했습니다",
                e.rel
            ));
            continue;
        }
        if need_copy {
            let Some(src) = src_node else { continue };
            if src.is_special {
                plan.warnings.push(format!(
                    "{}: 특수 파일(FIFO 등)이라 복사에서 제외했습니다",
                    e.rel
                ));
                continue;
            }
            if let Some(dst) = dst_node {
                if dst.is_dir {
                    plan.warnings.push(format!(
                        "{}: 목적지가 폴더라 복사에서 제외했습니다",
                        e.rel
                    ));
                    continue;
                }
                if dst.is_special {
                    plan.warnings.push(format!(
                        "{}: 목적지가 특수 파일이라 복사에서 제외했습니다",
                        e.rel
                    ));
                    continue;
                }
            }
            plan.bytes += src.size;
            plan.copy.push(e.rel.clone());
            plan.items.push(SyncItem {
                rel: e.rel.clone(),
                action: SyncAction::Copy,
                bytes: src.size,
                src: Some(SyncStamp::of_node(src)),
                dst: dst_node.map(SyncStamp::of_node),
            });
        } else {
            let Some(dst) = dst_node else { continue };
            if dst.is_special {
                plan.warnings.push(format!(
                    "{}: 특수 파일(FIFO 등)이라 미러 삭제에서 제외했습니다",
                    e.rel
                ));
                continue;
            }
            plan.delete.push(e.rel.clone());
            plan.items.push(SyncItem {
                rel: e.rel.clone(),
                action: SyncAction::Delete,
                bytes: 0,
                src: None,
                dst: Some(SyncStamp::of_node(dst)),
            });
        }
    }
    plan.fingerprint = blake3_hex(
        serde_json::to_string(&plan.items)
            .unwrap_or_default()
            .as_bytes(),
    );
    plan
}

/// 동기화 미리보기 계획. `mirror_delete`면 목적지 전용 파일이
/// delete 목록에 포함된다(실행 시 휴지통으로 이동).
/// 계획에는 파일별 스탬프가 들어 있어, 실행 때 미리보기 이후
/// 변경이 있으면 아무것도 하지 않고 다시 미리보기를 요구한다.
pub fn sync_plan(
    left: &Path,
    right: &Path,
    direction: Direction,
    criterion: Criterion,
    excludes: &[String],
    selected: Option<&[String]>,
    mirror_delete: bool,
) -> Result<SyncPlan, String> {
    let cancel = AtomicBool::new(false);
    let noop = |_: usize, _: usize, _: &str| {};
    let internal = compare_internal(left, right, criterion, excludes, &cancel, &noop)?;
    Ok(plan_from_internal(&internal, direction, selected, mirror_delete))
}

/// 승인된 미리보기 계획 그대로만 동기화를 실행한다.
///
/// - 실행 직전 재스캔해 계획이 미리보기와 다르면(미리보기 뒤 생긴
///   파일, 수정·삭제된 파일) 아무것도 복사·삭제하지 않고
///   `needs_repreview`로 중단한다.
/// - 복사는 copy_atomic_with_backup(안전한 임시파일+검증+rename,
///   심볼릭 탈출 방지). 덮어쓰는 옛 버전은 휴지통으로 보내 작업
///   이력에서 되돌릴 수 있게 쌍을 기록한다.
/// - 미러 삭제도 휴지통 이동만 한다.
#[allow(clippy::too_many_arguments)]
pub fn sync_run(
    left: &Path,
    right: &Path,
    direction: Direction,
    criterion: Criterion,
    excludes: &[String],
    selected: Option<&[String]>,
    mirror_delete: bool,
    approved: &SyncPlan,
    cancel: &AtomicBool,
    progress: &dyn Fn(usize, usize, &str),
) -> Result<SyncReport, String> {
    let noop = |_: usize, _: usize, _: &str| {};
    let internal = compare_internal(left, right, criterion, excludes, cancel, &noop)?;
    let fresh = plan_from_internal(&internal, direction, selected, mirror_delete);
    let (src_root, dst_root) = match direction {
        Direction::LeftToRight => (left, right),
        Direction::RightToLeft => (right, left),
    };
    let mut report = SyncReport {
        warnings: approved.warnings.clone(),
        ..SyncReport::default()
    };

    if fresh.items != approved.items {
        // 미리보기 이후 변경: 무엇이 달라졌는지 알려 주고 중단한다.
        let approved_set: HashMap<&str, &SyncItem> =
            approved.items.iter().map(|i| (i.rel.as_str(), i)).collect();
        let fresh_set: HashMap<&str, &SyncItem> =
            fresh.items.iter().map(|i| (i.rel.as_str(), i)).collect();
        let mut changed: Vec<String> = Vec::new();
        for item in &fresh.items {
            match approved_set.get(item.rel.as_str()) {
                None => changed.push(format!("{}: 미리보기 뒤 새로 생김", item.rel)),
                Some(old) if *old != item => {
                    changed.push(format!("{}: 미리보기 뒤 변경됨", item.rel))
                }
                _ => {}
            }
        }
        for item in &approved.items {
            if !fresh_set.contains_key(item.rel.as_str()) {
                changed.push(format!("{}: 미리보기 뒤 사라짐/같아짐", item.rel));
            }
        }
        report.needs_repreview = true;
        report.errors.push(format!(
            "미리보기 이후 파일이 바뀌어 동기화를 중단했습니다. 다시 미리보기를 확인하세요. ({})",
            changed
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
        append_history(&HistoryEntry {
            ts: now_secs(),
            tool: "compare".to_string(),
            action: "sync".to_string(),
            detail: format!(
                "{} → {}: 미리보기 이후 변경 감지로 중단 ({}건)",
                src_root.display(),
                dst_root.display(),
                changed.len()
            ),
            ok: false,
            pairs: Vec::new(),
        });
        return Ok(report);
    }

    let total = approved.items.len();
    let mut done = 0usize;
    // 되돌리기 쌍: (원래 목적지 경로, 백업/휴지통 위치)
    let mut pairs: Vec<(String, String)> = Vec::new();

    for item in approved
        .items
        .iter()
        .filter(|i| i.action == SyncAction::Copy)
    {
        progress(done, total, &item.rel);
        done += 1;
        if cancel.load(Ordering::Relaxed) {
            report.errors.push("사용자가 취소했습니다".to_string());
            break;
        }
        let Some(rel_path) = internal.rel_paths.get(&item.rel) else {
            report.errors.push(format!("{}: 경로를 찾을 수 없습니다", item.rel));
            continue;
        };
        let src = src_root.join(rel_path);
        let dst = dst_root.join(rel_path);
        // 재스캔과 실행 사이의 경합까지 스탬프로 다시 확인한다.
        if SyncStamp::of_path(&src).as_ref() != item.src.as_ref()
            || SyncStamp::of_path(&dst).as_ref() != item.dst.as_ref()
        {
            report.errors.push(format!(
                "{}: 실행 직전 파일이 변경되어 건너뜁니다 (다시 미리보기 필요)",
                item.rel
            ));
            continue;
        }
        match copy_atomic_with_backup(&src, &dst, dst_root) {
            Ok((n, backup)) => {
                report.copied += 1;
                report.bytes += n;
                report.done_paths.push(item.rel.clone());
                if let Some(backup) = backup {
                    report.backed_up += 1;
                    let dst_abs = fs::canonicalize(&dst)
                        .unwrap_or_else(|_| dst.clone())
                        .to_string_lossy()
                        .into_owned();
                    match trash_one_dest(&backup) {
                        Ok((_, Some(trash_dest))) => {
                            pairs.push((dst_abs, trash_dest.to_string_lossy().into_owned()));
                        }
                        Ok((_, None)) => {
                            report.warnings.push(format!(
                                "{}: 옛 버전을 휴지통으로 보냈지만 위치를 찾지 못해 이력 되돌리기는 안 됩니다",
                                item.rel
                            ));
                        }
                        Err(e) => {
                            // 백업 파일을 그대로 두고 되돌리기 쌍으로 남긴다.
                            report.warnings.push(format!(
                                "{}: 옛 버전을 휴지통으로 보내지 못해 백업 파일로 남겼습니다: {} ({e})",
                                item.rel,
                                backup.display()
                            ));
                            pairs.push((dst_abs, backup.to_string_lossy().into_owned()));
                        }
                    }
                }
            }
            Err(e) => report.errors.push(format!("{}: {e}", item.rel)),
        }
    }

    if !cancel.load(Ordering::Relaxed) {
        for item in approved
            .items
            .iter()
            .filter(|i| i.action == SyncAction::Delete)
        {
            progress(done, total, &item.rel);
            done += 1;
            if cancel.load(Ordering::Relaxed) {
                report.errors.push("사용자가 취소했습니다".to_string());
                break;
            }
            let Some(rel_path) = internal.rel_paths.get(&item.rel) else {
                report
                    .errors
                    .push(format!("{}: 경로를 찾을 수 없습니다", item.rel));
                continue;
            };
            let dst = dst_root.join(rel_path);
            if SyncStamp::of_path(&dst).as_ref() != item.dst.as_ref() {
                report.errors.push(format!(
                    "{}: 실행 직전 파일이 변경되어 건너뜁니다 (다시 미리보기 필요)",
                    item.rel
                ));
                continue;
            }
            if let Err(e) = check_no_symlink_escape(&dst, dst_root) {
                report.errors.push(format!("{}: {e}", item.rel));
                continue;
            }
            let dst_abs = fs::canonicalize(&dst)
                .unwrap_or_else(|_| dst.clone())
                .to_string_lossy()
                .into_owned();
            match trash_one_dest(&dst) {
                Ok((_, dest)) => {
                    report.deleted += 1;
                    report.done_paths.push(item.rel.clone());
                    if let Some(dest) = dest {
                        pairs.push((dst_abs, dest.to_string_lossy().into_owned()));
                    }
                }
                Err(e) => report.errors.push(format!("{}: {e}", item.rel)),
            }
        }
    }
    progress(total, total, "");

    append_history(&HistoryEntry {
        ts: now_secs(),
        tool: "compare".to_string(),
        action: "sync".to_string(),
        detail: format!(
            "{} → {}: 복사 {}개({}바이트), 옛 버전 백업 {}개, 휴지통 {}개, 오류 {}개",
            src_root.display(),
            dst_root.display(),
            report.copied,
            report.bytes,
            report.backed_up,
            report.deleted,
            report.errors.len()
        ),
        ok: report.errors.is_empty(),
        pairs,
    });
    Ok(report)
}

// ---------------------------------------------------------------- 보고서

fn status_str(s: Status) -> &'static str {
    match s {
        Status::Same => "same",
        Status::Different => "different",
        Status::LeftOnly => "left_only",
        Status::RightOnly => "right_only",
        Status::Renamed => "renamed",
        Status::CaseOnly => "case_only",
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn opt_num<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

/// 비교 결과를 csv/json/html 문자열로 내보낸다.
pub fn compare_report(result: &CompareResult, format: &str) -> String {
    match format.to_ascii_lowercase().as_str() {
        "json" => serde_json::to_string_pretty(result)
            .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}")),
        "csv" => {
            let mut out = String::from(
                "rel,is_dir,status,left_size,right_size,left_mtime,right_mtime,left_mode,right_mode,renamed_to,note\n",
            );
            for e in &result.entries {
                let row = [
                    csv_escape(&e.rel),
                    e.is_dir.to_string(),
                    status_str(e.status).to_string(),
                    opt_num(e.left_size),
                    opt_num(e.right_size),
                    opt_num(e.left_mtime),
                    opt_num(e.right_mtime),
                    e.left_mode.map(|m| format!("{m:o}")).unwrap_or_default(),
                    e.right_mode.map(|m| format!("{m:o}")).unwrap_or_default(),
                    csv_escape(e.renamed_to.as_deref().unwrap_or("")),
                    csv_escape(&e.note),
                ];
                out.push_str(&row.join(","));
                out.push('\n');
            }
            out
        }
        "html" => {
            let s = &result.summary;
            let mut out = String::new();
            out.push_str("<!DOCTYPE html>\n<html lang=\"ko\"><head><meta charset=\"utf-8\">");
            out.push_str("<title>OMA-FileTools 비교 보고서</title>");
            out.push_str("<style>body{font-family:sans-serif}table{border-collapse:collapse}td,th{border:1px solid #ccc;padding:4px 8px;text-align:left}</style>");
            out.push_str("</head><body><h1>비교 보고서</h1>");
            out.push_str(&format!(
                "<p>같음 {} · 다름 {} · 왼쪽만 {} · 오른쪽만 {} · 이름변경 {} · 대소문자 {} · 파일 {} · 폴더 {}</p>",
                s.same, s.different, s.left_only, s.right_only, s.renamed, s.case_only, s.files,
                s.dirs
            ));
            if !s.errors.is_empty() {
                out.push_str("<ul>");
                for e in &s.errors {
                    out.push_str(&format!("<li>{}</li>", html_escape(e)));
                }
                out.push_str("</ul>");
            }
            out.push_str("<table><tr><th>경로</th><th>종류</th><th>상태</th><th>왼쪽 크기</th><th>오른쪽 크기</th><th>왼쪽 수정</th><th>오른쪽 수정</th><th>이름변경 대상</th><th>비고</th></tr>");
            for e in &result.entries {
                out.push_str(&format!(
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    html_escape(&e.rel),
                    if e.is_dir { "폴더" } else { "파일" },
                    status_str(e.status),
                    opt_num(e.left_size),
                    opt_num(e.right_size),
                    opt_num(e.left_mtime),
                    opt_num(e.right_mtime),
                    html_escape(e.renamed_to.as_deref().unwrap_or("")),
                    html_escape(&e.note),
                ));
            }
            out.push_str("</table></body></html>\n");
            out
        }
        other => format!("지원하지 않는 보고서 형식입니다: {other} (csv/json/html 중 하나)"),
    }
}

// ---------------------------------------------------------------- 테스트

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "omafiletools-compare-test-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn compare(l: &Path, r: &Path, c: Criterion) -> CompareResult {
        let cancel = AtomicBool::new(false);
        let noop = |_: usize, _: usize, _: &str| {};
        compare_folders(l, r, c, &[], &cancel, &noop).unwrap()
    }

    fn set_mtime(path: &Path, secs: i64) {
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let times = [
            libc::timespec { tv_sec: secs, tv_nsec: 0 },
            libc::timespec { tv_sec: secs, tv_nsec: 0 },
        ];
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(rc, 0);
    }

    fn status_of<'a>(res: &'a CompareResult, rel: &str) -> &'a Entry {
        res.entries.iter().find(|e| e.rel == rel).unwrap()
    }

    #[test]
    fn compare_basic_rename_case() {
        let base = temp_dir("basic");
        let (l, r) = (base.join("l"), base.join("r"));
        write(&l.join("same.txt"), "hello");
        write(&r.join("same.txt"), "hello");
        write(&l.join("diff.txt"), "aaaa");
        write(&r.join("diff.txt"), "bbbb");
        // 크기+mtime이 같으면 해시를 생략하므로 mtime을 벌려 해시 비교를 강제한다.
        set_mtime(&r.join("diff.txt"), 1_000_000_000);
        write(&l.join("only-l.txt"), "x");
        write(&r.join("only-r.txt"), "y");
        write(&l.join("old-name.txt"), "renamed-content");
        write(&r.join("new-name.txt"), "renamed-content");
        write(&l.join("Case.txt"), "case");
        write(&r.join("case.txt"), "case");
        let res = compare(&l, &r, Criterion::Hash);
        assert_eq!(status_of(&res, "same.txt").status, Status::Same);
        assert_eq!(status_of(&res, "diff.txt").status, Status::Different);
        assert_eq!(status_of(&res, "only-l.txt").status, Status::LeftOnly);
        assert_eq!(status_of(&res, "only-r.txt").status, Status::RightOnly);
        let ren = status_of(&res, "old-name.txt");
        assert_eq!(ren.status, Status::Renamed);
        assert_eq!(ren.renamed_to.as_deref(), Some("new-name.txt"));
        assert_eq!(status_of(&res, "Case.txt").status, Status::CaseOnly);
        assert_eq!(res.summary.renamed, 2);
        assert_eq!(res.summary.case_only, 2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compare_excludes_and_partial_error() {
        let base = temp_dir("excl");
        let (l, r) = (base.join("l"), base.join("r"));
        write(&l.join("a.log"), "1");
        write(&r.join("a.log"), "2");
        write(&l.join("keep.txt"), "k");
        write(&r.join("keep.txt"), "k");
        let cancel = AtomicBool::new(false);
        let noop = |_: usize, _: usize, _: &str| {};
        let res = compare_folders(
            &l,
            &r,
            Criterion::Size,
            &["*.log".to_string()],
            &cancel,
            &noop,
        )
        .unwrap();
        assert!(res.entries.iter().all(|e| e.rel != "a.log"));
        assert_eq!(res.summary.same, 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn diff_words_and_ignore_ws() {
        let l = vec!["hello world".to_string(), "  spaced".to_string()];
        let r = vec!["hello there".to_string(), "spaced".to_string()];
        let d = diff_lines(&l, &r, false);
        assert_eq!(d.changed, 2);
        let row = &d.lines[0];
        assert!(row.left_words.iter().any(|(t, ch)| t == "world" && *ch));
        assert!(row.left_words.iter().any(|(t, ch)| t == "hello" && !*ch));
        let d2 = diff_lines(&l, &r, true);
        assert_eq!(d2.same, 1);
        assert_eq!(d2.changed, 1);
    }

    #[test]
    fn merge_conflict_and_clean() {
        let base = vec!["a".into(), "b".into(), "c".into()];
        let left = vec!["a".into(), "B-left".into(), "c".into()];
        let right = vec!["a".into(), "b".into(), "C-right".into()];
        let m = merge_lines(&base, &left, &right);
        assert_eq!(m.conflicts, 0);
        assert_eq!(m.text, "a\nB-left\nC-right\n");
        let right2 = vec!["a".into(), "B-right".into(), "c".into()];
        let m2 = merge_lines(&base, &left, &right2);
        assert_eq!(m2.conflicts, 1);
        assert!(m2.text.contains("<<<<<<< 왼쪽"));
        assert!(m2.text.contains(">>>>>>> 오른쪽"));
    }

    #[test]
    fn three_way_statuses() {
        let base = temp_dir("three");
        let (b, l, r) = (base.join("b"), base.join("l"), base.join("r"));
        write(&b.join("same.txt"), "s");
        write(&l.join("same.txt"), "s");
        write(&r.join("same.txt"), "s");
        write(&b.join("lchange.txt"), "1");
        write(&l.join("lchange.txt"), "22");
        write(&r.join("lchange.txt"), "1");
        write(&b.join("conflict.txt"), "1");
        write(&l.join("conflict.txt"), "22");
        write(&r.join("conflict.txt"), "333");
        write(&l.join("added.txt"), "new");
        let res = compare_three(&b, &l, &r, Criterion::Size, &[]).unwrap();
        let st = |rel: &str| {
            res.entries
                .iter()
                .find(|e| e.rel == rel)
                .unwrap()
                .status
                .clone()
        };
        assert_eq!(st("same.txt"), "base와 같음");
        assert_eq!(st("lchange.txt"), "왼쪽 변경");
        assert_eq!(st("conflict.txt"), "충돌");
        assert_eq!(st("added.txt"), "왼쪽 추가");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hex_and_image() {
        let base = temp_dir("heximg");
        let a = base.join("a.bin");
        let b = base.join("b.bin");
        fs::write(&a, [1u8, 2, 3, 4]).unwrap();
        fs::write(&b, [1u8, 9, 3]).unwrap();
        let h = hex_diff(&a, &b).unwrap();
        assert_eq!(h.same_bytes, 2);
        assert_eq!(h.diff_bytes, 2);
        assert_eq!(h.rows.len(), 1);
        assert!(!h.rows[0].same);

        let img_a = base.join("a.png");
        let img_b = base.join("b.png");
        let mut img = image::RgbaImage::new(4, 4);
        for p in img.pixels_mut() {
            *p = image::Rgba([255, 0, 0, 255]);
        }
        img.save(&img_a).unwrap();
        img.put_pixel(0, 0, image::Rgba([0, 0, 255, 255]));
        img.save(&img_b).unwrap();
        let ic = image_compare(&img_a, &img_b);
        assert_eq!((ic.left_w, ic.left_h), (4, 4));
        assert!(!ic.same_hash);
        let ratio = ic.pixel_diff_ratio.unwrap();
        assert!((ratio - 1.0 / 16.0).abs() < 1e-9);
        let _ = fs::remove_dir_all(&base);
    }

    fn make_zip(path: &Path, files: &[(&str, &[u8])]) {
        // 저장(무압축) 방식 최소 ZIP을 직접 만든다.
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method=store
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc (파서는 안 봄)
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk
            central.extend_from_slice(&0u16.to_le_bytes()); // int attr
            central.extend_from_slice(&0u32.to_le_bytes()); // ext attr
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        fs::write(path, out).unwrap();
    }

    fn make_tar(path: &Path, files: &[(&str, &[u8])]) {
        let mut out: Vec<u8> = Vec::new();
        for (name, data) in files {
            let mut block = [0u8; 512];
            block[..name.len()].copy_from_slice(name.as_bytes());
            let size_field = format!("{:011o}\0", data.len());
            block[124..124 + size_field.len()].copy_from_slice(size_field.as_bytes());
            block[156] = b'0';
            block[257..263].copy_from_slice(b"ustar\0");
            for b in &mut block[148..156] {
                *b = b' ';
            }
            let sum: u64 = block.iter().map(|&b| b as u64).sum();
            let chk = format!("{:06o}\0 ", sum);
            block[148..148 + chk.len()].copy_from_slice(chk.as_bytes());
            out.extend_from_slice(&block);
            out.extend_from_slice(data);
            let pad = (512 - data.len() % 512) % 512;
            out.extend(std::iter::repeat(0u8).take(pad));
        }
        out.extend(std::iter::repeat(0u8).take(1024));
        fs::write(path, out).unwrap();
    }

    #[test]
    fn archive_zip_tar() {
        let base = temp_dir("archive");
        let z = base.join("a.zip");
        let t = base.join("b.tar");
        make_zip(&z, &[("x.txt", b"12345"), ("only-z.txt", b"z")]);
        make_tar(&t, &[("x.txt", b"123"), ("only-t.txt", b"t")]);
        let res = archive_compare(&z, &t).unwrap();
        let st = |name: &str| {
            res.entries
                .iter()
                .find(|e| e.name == name)
                .unwrap()
                .status
        };
        assert_eq!(st("x.txt"), Status::Different);
        assert_eq!(st("only-z.txt"), Status::LeftOnly);
        assert_eq!(st("only-t.txt"), Status::RightOnly);
        let bad = base.join("bad.bin");
        fs::write(&bad, b"not an archive").unwrap();
        assert!(archive_compare(&bad, &t).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sync_plan_and_run() {
        let base = temp_dir("sync");
        let (l, r) = (base.join("l"), base.join("r"));
        write(&l.join("new.txt"), "new-content");
        write(&l.join("sub/deep.txt"), "deep");
        write(&r.join("extra.txt"), "extra");
        let plan = sync_plan(
            &l,
            &r,
            Direction::LeftToRight,
            Criterion::SizeDate,
            &[],
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.copy.len(), 2);
        assert_eq!(plan.delete, vec!["extra.txt".to_string()]);
        // mirror_delete 없이 실행하면 extra.txt는 남아야 한다.
        // 실행은 미리보기 계획 그대로만 하므로 같은 조건으로 다시 계획한다.
        let plan = sync_plan(
            &l,
            &r,
            Direction::LeftToRight,
            Criterion::SizeDate,
            &[],
            None,
            false,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let noop = |_: usize, _: usize, _: &str| {};
        let report = sync_run(
            &l,
            &r,
            Direction::LeftToRight,
            Criterion::SizeDate,
            &[],
            None,
            false,
            &plan,
            &cancel,
            &noop,
        )
        .unwrap();
        assert_eq!(report.copied, 2);
        assert_eq!(report.deleted, 0);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(fs::read_to_string(r.join("new.txt")).unwrap(), "new-content");
        assert_eq!(fs::read_to_string(r.join("sub/deep.txt")).unwrap(), "deep");
        assert!(r.join("extra.txt").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn report_formats() {
        let base = temp_dir("report");
        let (l, r) = (base.join("l"), base.join("r"));
        write(&l.join("a,b.txt"), "1");
        write(&r.join("a,b.txt"), "22");
        let res = compare(&l, &r, Criterion::Size);
        let csv = compare_report(&res, "csv");
        assert!(csv.contains("\"a,b.txt\""));
        assert!(csv.contains("different"));
        let json = compare_report(&res, "json");
        assert!(json.contains("\"status\": \"different\""));
        let html = compare_report(&res, "html");
        assert!(html.contains("<table>"));
        let _ = fs::remove_dir_all(&base);
    }
}
