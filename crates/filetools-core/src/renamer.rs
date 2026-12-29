//! OMA-FileTools 이름 변경 모듈: 파일/폴더 수집(메타데이터 캐시 포함),
//! 규칙·규칙 목록·템플릿 기반 미리보기(순수 계산, 파일 쓰기 없음),
//! 충돌 검사, 2단계 임시 이름 적용(맞바꾸기·연쇄·폴더 중첩 가능),
//! 마지막 작업 되돌리기, 프리셋, 미완료 작업 저널.
//!
//! 미리보기는 파일 내용을 다시 읽지 않는다. EXIF/음악 태그/이미지 크기는
//! collect() 시점에 한 번만 읽어 Entry에 캐시한다. 미리보기에서 하는
//! 파일시스템 접근은 대상 존재 여부와 심볼릭 링크 여부 확인(stat)뿐이다.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::common::{
    append_history, data_dir, default_workers, jpeg_exif_orientation, now_secs,
    open_regular_file, parallel_map, random_suffix, trash_one_dest, write_file_atomic,
    HistoryEntry,
};

// ------------------------------------------------------------------ 규칙

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    pub prefix: String,
    pub suffix: String,
    pub find: String,
    pub replace: String,
    /// find를 정규식으로 해석한다. replace에서 $1, ${이름}, $$ 사용 가능.
    pub regex_find: bool,
    pub numbering: bool,
    pub number_digits: u32,
    pub number_start: i64,
    pub number_step: i64,
    /// "prefix" | "suffix" (suffix = 확장자 앞)
    pub number_position: String,
    pub number_separator: String,
    /// 폴더가 다르면 번호를 처음부터 다시 센다.
    pub number_per_folder: bool,
    /// 확장자가 다르면 번호를 처음부터 다시 센다.
    pub number_per_ext: bool,
    /// "decimal" | "roman" | "alpha"
    pub number_style: String,
    pub date: bool,
    /// 예: "%Y-%m-%d" — 토큰 %Y %m %d %H %M %S, 파일 수정 시각 기준
    pub date_format: String,
    /// "prefix" | "suffix"
    pub date_position: String,
    pub date_separator: String,
    /// "none" | "lower" | "upper" | "title"
    pub case_mode: String,
    /// 점 없는 새 확장자. 비어 있으면 원래 확장자 유지
    pub extension: String,
    /// 이름 템플릿. 비어 있으면 기존 방식. 변수:
    /// {name}(확장자 제외 이름) {ext}(최종 확장자) {date}(EXIF 촬영일,
    /// 없으면 수정일) {size}(바이트) {width} {height} {camera}
    /// {title} {artist} {album} {track} {counter}(번호 설정 사용).
    /// {ext}가 들어 있으면 전체 이름으로 보고 확장자를 또 붙이지 않는다.
    /// 템플릿이 있으면 단일 규칙/steps의 찾기·바꾸기·앞뒤 붙이기·
    /// 대소문자는 적용하지 않고, 정리 규칙·날짜·번호·확장자만 적용한다.
    pub template: String,
    /// 연속 공백을 한 칸으로 줄인다(앞뒤 공백은 trim_name 담당).
    pub cleanup_spaces: bool,
    /// 특수문자 제거: 경로에 위험한 / \ : * ? " < > | 는 '_'로 바꾸고
    /// 그 밖의 특수문자는 지운다. 글자·숫자·공백·'-'·'_'·'.'는 유지.
    pub cleanup_special: bool,
    /// 이름 앞뒤의 공백과 점을 제거한다.
    pub trim_name: bool,
    /// 간단한 유니코드 NFC 정규화(한글 자모 결합 + 일부 라틴 결합 문자).
    /// 완전한 NFC는 아니다.
    pub unicode_nfc: bool,
    /// 순서대로 적용할 규칙 목록. 비어 있으면 위 단일 규칙을 쓴다.
    pub steps: Vec<RuleStep>,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            prefix: String::new(),
            suffix: String::new(),
            find: String::new(),
            replace: String::new(),
            regex_find: false,
            numbering: false,
            number_digits: 3,
            number_start: 1,
            number_step: 1,
            number_position: "suffix".into(),
            number_separator: "_".into(),
            number_per_folder: false,
            number_per_ext: false,
            number_style: "decimal".into(),
            date: false,
            date_format: "%Y-%m-%d".into(),
            date_position: "prefix".into(),
            date_separator: "_".into(),
            case_mode: "none".into(),
            extension: String::new(),
            template: String::new(),
            cleanup_spaces: false,
            cleanup_special: false,
            trim_name: false,
            unicode_nfc: false,
            steps: Vec::new(),
        }
    }
}

/// 규칙 목록의 한 단계. kind:
/// "find_replace"(regex=true면 정규식, $1 캡처 그룹 지원),
/// "prefix", "suffix", "case"(case_mode 사용),
/// "cleanup_spaces", "cleanup_special", "trim", "unicode_nfc".
/// 알 수 없는 kind는 찾기·바꾸기 → 앞/뒤 붙이기 → 대소문자 순으로
/// 채워진 필드를 모두 적용한다.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleStep {
    pub kind: String,
    pub enabled: bool,
    pub find: String,
    pub replace: String,
    pub regex: bool,
    pub prefix: String,
    pub suffix: String,
    pub case_mode: String,
}

impl Default for RuleStep {
    fn default() -> Self {
        RuleStep {
            kind: "find_replace".into(),
            enabled: true,
            find: String::new(),
            replace: String::new(),
            regex: false,
            prefix: String::new(),
            suffix: String::new(),
            case_mode: "none".into(),
        }
    }
}

// ------------------------------------------------------------------ 항목

/// 수집된 파일/폴더 하나. 메타데이터(size 이하)는 collect() 시점에
/// 한 번 읽어 캐시한 값이며, 미리보기는 이 값만 쓴다.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub folder: String,
    pub is_dir: bool,
    /// 파일 크기(바이트). 폴더와 깨진 링크는 0.
    pub size: u64,
    /// 수정 시각(unix 초). 알 수 없으면 0.
    pub modified: i64,
    /// 생성 시각(unix 초). 알 수 없으면 0.
    pub created: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// EXIF 카메라 모델(JPEG). 없으면 빈 문자열.
    pub camera: String,
    /// EXIF 촬영 시각(unix 초, UTC로 해석). 없으면 0.
    pub exif_date: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 트랙 번호 문자열(예: "3"). 없으면 빈 문자열.
    pub track: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PreviewRow {
    pub old_path: String,
    pub new_path: String,
    pub old_name: String,
    pub new_name: String,
    pub folder: String,
    pub is_dir: bool,
    pub changed: bool,
    pub conflict: bool,
    /// 오류 메시지(한국어). "경고:"로 시작하면 적용을 막지 않는 경고다
    /// (예: 심볼릭 링크 이름 변경). 그 밖의 오류는 적용에서 제외된다.
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ApplyResult {
    pub done: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    /// 실제로 바뀐 (옛 경로, 새 경로) 쌍 — undo()에 그대로 넣는다.
    /// 부모 폴더까지 함께 바뀐 경우 새 경로는 최종 위치로 보정된다.
    pub pairs: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    pub rules: Rules,
}

// ------------------------------------------------------------------ 수집

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn systemtime_to_unix(t: Option<std::time::SystemTime>) -> i64 {
    match t {
        Some(t) => match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        },
        None => 0,
    }
}

/// 추가한 경로들을 항목으로 펼친다. 폴더 자체도 포함하고,
/// include_subfolders면 그 내용(파일·하위 폴더)까지 재귀 수집한다.
/// 중복은 버리고 순서는 유지한다(폴더 내용은 이름순).
/// 심볼릭 링크 폴더는 따라 들어가지 않는다(링크 자체는 목록에 포함,
/// 깨진 링크도 포함). 메타데이터는 병렬로 한 번씩만 읽는다.
pub fn collect(paths: &[String], include_subfolders: bool) -> Vec<Entry> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for p in paths {
        let path = PathBuf::from(p.trim());
        if path.as_os_str().is_empty() || std::fs::symlink_metadata(&path).is_err() {
            continue;
        }
        push_path(&mut found, &mut seen, &path);
        if path.is_dir() && !is_symlink(&path) {
            // 폴더를 추가하면 바로 안의 항목은 항상 수집한다.
            // include_subfolders는 그 아래 하위 폴더까지 재귀할지 여부다.
            // (끄면 폴더 자체만 들어와 아무것도 못 바꾸는 함정이 있었다.)
            collect_dir(&path, &mut found, &mut seen, include_subfolders);
        }
    }
    let cancel = AtomicBool::new(false);
    let entries = parallel_map(&found, default_workers(), &cancel, |p| entry_from_path(p));
    entries
        .into_iter()
        .zip(found.iter())
        .map(|(e, p)| e.unwrap_or_else(|| entry_from_path(p)))
        .collect()
}

fn push_path(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, path: &Path) {
    let key = path.to_string_lossy().to_string();
    if seen.insert(key) {
        out.push(path.to_path_buf());
    }
}

fn collect_dir(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<String>,
    recurse: bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    items.sort();
    for item in items {
        push_path(out, seen, &item);
        // 심볼릭 링크 폴더는 따라가지 않는다(순환 방지). 링크 자체는 포함.
        if recurse && item.is_dir() && !is_symlink(&item) {
            collect_dir(&item, out, seen, recurse);
        }
    }
}

fn entry_from_path(path: &Path) -> Entry {
    let key = path.to_string_lossy().to_string();
    let link = is_symlink(path);
    let (size, modified, created, is_dir, is_file) = match std::fs::metadata(path) {
        Ok(md) => (
            if md.is_dir() { 0 } else { md.len() },
            systemtime_to_unix(md.modified().ok()),
            systemtime_to_unix(md.created().ok()),
            md.is_dir(),
            md.is_file(),
        ),
        Err(_) => match std::fs::symlink_metadata(path) {
            // 깨진 링크 등: 링크 자체의 정보만 쓴다.
            Ok(md) => (
                0,
                systemtime_to_unix(md.modified().ok()),
                systemtime_to_unix(md.created().ok()),
                false,
                false,
            ),
            Err(_) => (0, 0, 0, false, false),
        },
    };
    let mut entry = Entry {
        name: path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| key.clone()),
        folder: path
            .parent()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        is_dir,
        path: key,
        size,
        modified,
        created,
        ..Entry::default()
    };
    // 링크 대상 내용은 읽지 않는다(링크 이름만 바꾸는 작업이므로).
    if is_file && !link {
        enrich_metadata(&mut entry, path);
    }
    entry
}

/// 파일 앞부분을 한 번만 읽어 이미지 크기·EXIF·음악 태그를 채운다.
fn enrich_metadata(entry: &mut Entry, path: &Path) {
    const HEAD_BYTES: u64 = 1024 * 1024;
    let ext = split_name(&entry.name, false).1.to_lowercase();
    let relevant = matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "mp3" | "flac"
    );
    if !relevant {
        return;
    }
    // FIFO 등으로 바뀌어 있어도 열기에서 멈추지 않는다.
    let Ok(file) = open_regular_file(path) else {
        return;
    };
    let mut buf: Vec<u8> = Vec::new();
    if file.take(HEAD_BYTES).read_to_end(&mut buf).is_err() || buf.is_empty() {
        return;
    }
    match ext.as_str() {
        "jpg" | "jpeg" => {
            if let Some((w, h)) = image_dimensions(&buf) {
                // EXIF 방향 5~8은 표시 가로·세로가 바뀐다.
                let (w, h) = if (5..=8).contains(&jpeg_exif_orientation(&buf)) {
                    (h, w)
                } else {
                    (w, h)
                };
                entry.width = Some(w);
                entry.height = Some(h);
            }
            let (camera, exif_date) = parse_jpeg_exif(&buf);
            entry.camera = camera;
            entry.exif_date = exif_date;
        }
        "png" | "gif" | "bmp" | "webp" => {
            if let Some((w, h)) = image_dimensions(&buf) {
                // EXIF 방향 5~8은 표시 가로·세로가 바뀐다.
                let (w, h) = if (5..=8).contains(&jpeg_exif_orientation(&buf)) {
                    (h, w)
                } else {
                    (w, h)
                };
                entry.width = Some(w);
                entry.height = Some(h);
            }
        }
        "mp3" => parse_id3v2(&buf, entry),
        "flac" => parse_flac(&buf, entry),
        _ => {}
    }
}

/// image 크레이트로 헤더만 읽어 크기를 얻는다(전체 디코딩 없음).
fn image_dimensions(buf: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(buf))
        .with_guessed_format()
        .ok()?;
    reader.into_dimensions().ok()
}

// ---------------------------------------------------------- EXIF (JPEG)

fn be_u16(buf: &[u8], off: usize) -> Option<u16> {
    let b = buf.get(off..off + 2)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

fn le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// JPEG APP1/Exif 세그먼트에서 (카메라 모델, 촬영 시각 unix초)를 읽는다.
fn parse_jpeg_exif(buf: &[u8]) -> (String, i64) {
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return (String::new(), 0);
    }
    let mut pos = 2usize;
    while pos + 4 <= buf.len() {
        if buf[pos] != 0xFF {
            break;
        }
        if buf[pos + 1] == 0xFF {
            pos += 1; // 패딩 바이트
            continue;
        }
        let marker = buf[pos + 1];
        if marker == 0xD9 || marker == 0xDA {
            break; // EOI / SOS 이후는 이미지 데이터
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            pos += 2;
            continue;
        }
        let Some(len) = be_u16(buf, pos + 2).map(|v| v as usize) else {
            break;
        };
        if len < 2 {
            break;
        }
        let data_start = pos + 4;
        let data_end = (pos + 2 + len).min(buf.len());
        if marker == 0xE1 {
            if let Some(data) = buf.get(data_start..data_end) {
                if data.starts_with(b"Exif\0\0") {
                    return parse_tiff(&data[6..]);
                }
            }
        }
        pos += 2 + len;
    }
    (String::new(), 0)
}

fn tiff_u16(data: &[u8], off: usize, little: bool) -> Option<u16> {
    let b = data.get(off..off + 2)?;
    Some(if little {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    })
}

fn tiff_u32(data: &[u8], off: usize, little: bool) -> Option<u32> {
    let b = data.get(off..off + 4)?;
    Some(if little {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    })
}

fn tiff_type_size(ty: u16) -> usize {
    match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 => 4,
        5 | 10 | 12 => 8,
        _ => 1,
    }
}

/// IFD 하나를 (태그, 값 바이트) 목록으로 읽는다. 범위를 벗어나면 버린다.
fn tiff_ifd(data: &[u8], off: usize, little: bool) -> Vec<(u16, Vec<u8>)> {
    let mut out = Vec::new();
    let Some(count) = tiff_u16(data, off, little).map(|v| v as usize) else {
        return out;
    };
    for i in 0..count {
        let e = off + 2 + i * 12;
        let (Some(tag), Some(ty), Some(n)) = (
            tiff_u16(data, e, little),
            tiff_u16(data, e + 2, little),
            tiff_u32(data, e + 4, little),
        ) else {
            break;
        };
        let total = tiff_type_size(ty).saturating_mul(n as usize);
        let value: Option<Vec<u8>> = if total <= 4 {
            data.get(e + 8..e + 8 + total).map(|s| s.to_vec())
        } else {
            tiff_u32(data, e + 8, little)
                .and_then(|o| data.get(o as usize..o as usize + total))
                .map(|s| s.to_vec())
        };
        if let Some(v) = value {
            out.push((tag, v));
        }
    }
    out
}

fn tiff_ascii(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches('\0')
        .trim()
        .to_string()
}

fn parse_tiff(data: &[u8]) -> (String, i64) {
    let little = match data.get(0..2) {
        Some(b"II") => true,
        Some(b"MM") => false,
        _ => return (String::new(), 0),
    };
    if tiff_u16(data, 2, little) != Some(42) {
        return (String::new(), 0);
    }
    let Some(ifd0_off) = tiff_u32(data, 4, little).map(|v| v as usize) else {
        return (String::new(), 0);
    };
    let mut camera = String::new();
    let mut date_str = String::new();
    let mut exif_off: Option<usize> = None;
    for (tag, value) in tiff_ifd(data, ifd0_off, little) {
        match tag {
            0x0110 => camera = tiff_ascii(&value), // Model
            0x0132 => date_str = tiff_ascii(&value), // DateTime (대체용)
            0x8769 => {
                exif_off = value
                    .get(0..4)
                    .map(|b| {
                        if little {
                            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
                        } else {
                            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                        }
                    })
                    .map(|v| v as usize)
            }
            _ => {}
        }
    }
    if let Some(off) = exif_off {
        for (tag, value) in tiff_ifd(data, off, little) {
            match tag {
                // DateTimeOriginal 우선, 없으면 CreateDate
                0x9003 => date_str = tiff_ascii(&value),
                0x9004 => {
                    if date_str.is_empty() {
                        date_str = tiff_ascii(&value);
                    }
                }
                _ => {}
            }
        }
    }
    (camera, parse_exif_datetime(&date_str))
}

/// "YYYY:MM:DD HH:MM:SS"를 unix 초(UTC)로. 형식이 틀리면 0.
fn parse_exif_datetime(s: &str) -> i64 {
    let num = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(sec)) = (
        num(0, 4),
        num(5, 7),
        num(8, 10),
        num(11, 13),
        num(14, 16),
        num(17, 19),
    ) else {
        return 0;
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return 0;
    }
    days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ---------------------------------------------------------- 음악 태그

fn set_tag(entry: &mut Entry, key: &str, value: &str) {
    let value = value.trim();
    if value.is_empty() {
        return;
    }
    let slot = match key {
        "title" => &mut entry.title,
        "artist" => &mut entry.artist,
        "album" => &mut entry.album,
        "track" => &mut entry.track,
        _ => return,
    };
    if slot.is_empty() {
        *slot = if key == "track" {
            value.split('/').next().unwrap_or(value).trim().to_string()
        } else {
            value.to_string()
        };
    }
}

fn decode_id3_text(payload: &[u8]) -> String {
    let Some((&enc, rest)) = payload.split_first() else {
        return String::new();
    };
    let text = match enc {
        1 => {
            // UTF-16 with BOM
            let (little, bytes) = if rest.starts_with(&[0xFF, 0xFE]) {
                (true, &rest[2..])
            } else if rest.starts_with(&[0xFE, 0xFF]) {
                (false, &rest[2..])
            } else {
                (false, rest)
            };
            decode_utf16(bytes, little)
        }
        2 => decode_utf16(rest, false),
        3 => String::from_utf8_lossy(rest).to_string(),
        _ => rest.iter().map(|&b| b as char).collect(), // Latin-1
    };
    text.split('\0')
        .find(|s| !s.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn decode_utf16(bytes: &[u8], little: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if little {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// ID3v2.2/2.3/2.4 최소 파싱: TIT2/TPE1/TALB/TRCK만 읽는다.
fn parse_id3v2(buf: &[u8], entry: &mut Entry) {
    if buf.len() < 10 || &buf[0..3] != b"ID3" {
        return;
    }
    let major = buf[3];
    let flags = buf[5];
    let tag_size = ((buf[6] as usize & 0x7F) << 21)
        | ((buf[7] as usize & 0x7F) << 14)
        | ((buf[8] as usize & 0x7F) << 7)
        | (buf[9] as usize & 0x7F);
    let end = (10 + tag_size).min(buf.len());
    let mut data: Vec<u8> = buf[10..end].to_vec();
    if flags & 0x80 != 0 {
        // unsynchronisation 해제: FF 00 -> FF
        let mut out = Vec::with_capacity(data.len());
        let mut i = 0;
        while i < data.len() {
            out.push(data[i]);
            if data[i] == 0xFF && data.get(i + 1) == Some(&0x00) {
                i += 1;
            }
            i += 1;
        }
        data = out;
    }
    let mut pos = 0usize;
    if flags & 0x40 != 0 {
        // 확장 헤더 건너뛰기
        pos = match major {
            3 => data
                .get(0..4)
                .map(|b| 4 + u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
                .unwrap_or(data.len()),
            4 => data
                .get(0..4)
                .map(|b| {
                    ((b[0] as usize & 0x7F) << 21)
                        | ((b[1] as usize & 0x7F) << 14)
                        | ((b[2] as usize & 0x7F) << 7)
                        | (b[3] as usize & 0x7F)
                })
                .unwrap_or(data.len()),
            _ => 0,
        };
    }
    loop {
        if major == 2 {
            let Some(head) = data.get(pos..pos + 6) else { break };
            if head[0] == 0 {
                break;
            }
            let id = String::from_utf8_lossy(&head[0..3]).to_string();
            let size =
                ((head[3] as usize) << 16) | ((head[4] as usize) << 8) | head[5] as usize;
            let Some(payload) = data.get(pos + 6..pos + 6 + size) else {
                break;
            };
            let key = match id.as_str() {
                "TT2" => "title",
                "TP1" => "artist",
                "TAL" => "album",
                "TRK" => "track",
                _ => "",
            };
            if !key.is_empty() {
                set_tag(entry, key, &decode_id3_text(payload));
            }
            pos += 6 + size;
        } else {
            let Some(head) = data.get(pos..pos + 10) else { break };
            if head[0] == 0 {
                break;
            }
            let id = String::from_utf8_lossy(&head[0..4]).to_string();
            let size = if major == 4 {
                ((head[4] as usize & 0x7F) << 21)
                    | ((head[5] as usize & 0x7F) << 14)
                    | ((head[6] as usize & 0x7F) << 7)
                    | (head[7] as usize & 0x7F)
            } else {
                u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize
            };
            let Some(payload) = data.get(pos + 10..pos + 10 + size) else {
                break;
            };
            let key = match id.as_str() {
                "TIT2" => "title",
                "TPE1" => "artist",
                "TALB" => "album",
                "TRCK" => "track",
                _ => "",
            };
            if !key.is_empty() {
                set_tag(entry, key, &decode_id3_text(payload));
            }
            pos += 10 + size;
        }
    }
}

/// FLAC Vorbis comment 최소 파싱: TITLE/ARTIST/ALBUM/TRACKNUMBER.
fn parse_flac(buf: &[u8], entry: &mut Entry) {
    if buf.len() < 8 || &buf[0..4] != b"fLaC" {
        return;
    }
    let mut pos = 4usize;
    while pos + 4 <= buf.len() {
        let last = buf[pos] & 0x80 != 0;
        let block_type = buf[pos] & 0x7F;
        let len = ((buf[pos + 1] as usize) << 16)
            | ((buf[pos + 2] as usize) << 8)
            | buf[pos + 3] as usize;
        let start = pos + 4;
        let Some(block) = buf.get(start..start + len) else {
            break;
        };
        if block_type == 4 {
            parse_vorbis_comment(block, entry);
        }
        pos = start + len;
        if last {
            break;
        }
    }
}

fn parse_vorbis_comment(block: &[u8], entry: &mut Entry) {
    let mut pos = 0usize;
    let Some(vendor_len) = le_u32(block, pos).map(|v| v as usize) else {
        return;
    };
    pos += 4 + vendor_len;
    let Some(count) = le_u32(block, pos).map(|v| v as usize) else {
        return;
    };
    pos += 4;
    for _ in 0..count {
        let Some(len) = le_u32(block, pos).map(|v| v as usize) else {
            break;
        };
        pos += 4;
        let Some(raw) = block.get(pos..pos + len) else {
            break;
        };
        pos += len;
        let text = String::from_utf8_lossy(raw);
        if let Some((k, v)) = text.split_once('=') {
            let key = match k.trim().to_uppercase().as_str() {
                "TITLE" => "title",
                "ARTIST" => "artist",
                "ALBUM" => "album",
                "TRACKNUMBER" | "TRACK" => "track",
                _ => "",
            };
            if !key.is_empty() {
                set_tag(entry, key, v);
            }
        }
    }
}

// ------------------------------------------------------------------ 날짜

/// unix 타임스탬프(UTC)를 %Y %m %d %H %M %S 토큰으로 포맷한다.
pub fn format_date(unix_secs: i64, fmt: &str) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs = unix_secs.rem_euclid(86_400);
    // civil-from-days (Howard Hinnant 알고리즘)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    fmt.replace("%Y", &format!("{y:04}"))
        .replace("%m", &format!("{m:02}"))
        .replace("%d", &format!("{d:02}"))
        .replace("%H", &format!("{hh:02}"))
        .replace("%M", &format!("{mm:02}"))
        .replace("%S", &format!("{ss:02}"))
}

// ---------------------------------------------------------- 이름 계산

fn split_name(name: &str, is_dir: bool) -> (String, String) {
    if is_dir {
        return (name.to_string(), String::new());
    }
    match name.rfind('.') {
        Some(i) if i > 0 => (name[..i].to_string(), name[i + 1..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

fn apply_case(stem: &str, mode: &str) -> String {
    match mode {
        "lower" => stem.to_lowercase(),
        "upper" => stem.to_uppercase(),
        "title" => {
            // 구분자(공백/밑줄/하이픈)는 그대로 두고 단어 첫 글자만 올린다.
            let mut out = String::with_capacity(stem.len());
            let mut word_start = true;
            for c in stem.chars() {
                if c == ' ' || c == '_' || c == '-' {
                    out.push(c);
                    word_start = true;
                } else if word_start {
                    out.extend(c.to_uppercase());
                    word_start = false;
                } else {
                    out.extend(c.to_lowercase());
                }
            }
            out
        }
        _ => stem.to_string(),
    }
}

fn format_number(value: i64, digits: u32, style: &str) -> String {
    match style {
        "roman" if (1..=3999).contains(&value) => to_roman(value as u32),
        "alpha" if value >= 1 => to_alpha(value as u64),
        // 범위 밖 로마/알파벳과 알 수 없는 스타일은 10진수로 떨어진다.
        _ => format!(
            "{:0width$}",
            value,
            width = digits.clamp(1, 32) as usize
        ),
    }
}

fn to_roman(mut n: u32) -> String {
    const TABLE: [(u32, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (v, s) in TABLE {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// 1=A, 26=Z, 27=AA, 28=AB … (bijective base-26)
fn to_alpha(mut n: u64) -> String {
    let mut chars: Vec<char> = Vec::new();
    while n > 0 {
        n -= 1;
        chars.push((b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    chars.iter().rev().collect()
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out
}

fn cleanup_special(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' => out.push('_'),
            c if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' => out.push(c),
            c if c.is_whitespace() => out.push(' '),
            _ => {} // 그 밖의 특수문자는 제거
        }
    }
    out
}

fn trim_name(s: &str) -> String {
    s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '.')
        .to_string()
}

/// 간단한 NFC: 한글 자모(L+V, LV+T) 결합과 일부 라틴 결합 문자를
/// 완성형으로 합친다. 완전한 유니코드 NFC 정규화는 아니다.
fn normalize_nfc_simple(s: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(s.chars().count());
    for c in s.chars() {
        if let Some(&last) = out.last() {
            if let Some(composed) = compose_pair(last, c) {
                let n = out.len();
                out[n - 1] = composed;
                continue;
            }
        }
        out.push(c);
    }
    out.into_iter().collect()
}

fn compose_pair(base: char, next: char) -> Option<char> {
    let b = base as u32;
    let n = next as u32;
    // 한글 초성 + 중성
    if (0x1100..=0x1112).contains(&b) && (0x1161..=0x1175).contains(&n) {
        let l = b - 0x1100;
        let v = n - 0x1161;
        return char::from_u32(0xAC00 + (l * 21 + v) * 28);
    }
    // 한글 LV 음절 + 종성
    if (0xAC00..=0xD7A3).contains(&b) && (b - 0xAC00) % 28 == 0 && (0x11A8..=0x11C2).contains(&n)
    {
        return char::from_u32(b + (n - 0x11A7));
    }
    // 라틴 결합 문자 일부
    let composed = match (base, n) {
        ('a', 0x0300) => 'à',
        ('a', 0x0301) => 'á',
        ('a', 0x0302) => 'â',
        ('a', 0x0303) => 'ã',
        ('a', 0x0308) => 'ä',
        ('a', 0x030A) => 'å',
        ('A', 0x0300) => 'À',
        ('A', 0x0301) => 'Á',
        ('A', 0x0302) => 'Â',
        ('A', 0x0303) => 'Ã',
        ('A', 0x0308) => 'Ä',
        ('A', 0x030A) => 'Å',
        ('e', 0x0300) => 'è',
        ('e', 0x0301) => 'é',
        ('e', 0x0302) => 'ê',
        ('e', 0x0308) => 'ë',
        ('E', 0x0300) => 'È',
        ('E', 0x0301) => 'É',
        ('E', 0x0302) => 'Ê',
        ('E', 0x0308) => 'Ë',
        ('i', 0x0300) => 'ì',
        ('i', 0x0301) => 'í',
        ('i', 0x0302) => 'î',
        ('i', 0x0308) => 'ï',
        ('I', 0x0300) => 'Ì',
        ('I', 0x0301) => 'Í',
        ('I', 0x0302) => 'Î',
        ('I', 0x0308) => 'Ï',
        ('o', 0x0300) => 'ò',
        ('o', 0x0301) => 'ó',
        ('o', 0x0302) => 'ô',
        ('o', 0x0303) => 'õ',
        ('o', 0x0308) => 'ö',
        ('O', 0x0300) => 'Ò',
        ('O', 0x0301) => 'Ó',
        ('O', 0x0302) => 'Ô',
        ('O', 0x0303) => 'Õ',
        ('O', 0x0308) => 'Ö',
        ('u', 0x0300) => 'ù',
        ('u', 0x0301) => 'ú',
        ('u', 0x0302) => 'û',
        ('u', 0x0308) => 'ü',
        ('U', 0x0300) => 'Ù',
        ('U', 0x0301) => 'Ú',
        ('U', 0x0302) => 'Û',
        ('U', 0x0308) => 'Ü',
        ('y', 0x0301) => 'ý',
        ('y', 0x0308) => 'ÿ',
        ('Y', 0x0301) => 'Ý',
        ('n', 0x0303) => 'ñ',
        ('N', 0x0303) => 'Ñ',
        ('c', 0x0327) => 'ç',
        ('C', 0x0327) => 'Ç',
        _ => return None,
    };
    Some(composed)
}

struct CompiledRules {
    single: Option<Result<regex::Regex, String>>,
    steps: Vec<Option<Result<regex::Regex, String>>>,
}

fn compile_rules(rules: &Rules) -> CompiledRules {
    let compile = |pat: &str| {
        regex::Regex::new(pat).map_err(|e| format!("정규식 오류: {e}"))
    };
    CompiledRules {
        single: if rules.regex_find && !rules.find.is_empty() {
            Some(compile(&rules.find))
        } else {
            None
        },
        steps: rules
            .steps
            .iter()
            .map(|s| {
                if s.enabled && !s.find.is_empty() && (s.regex || s.kind == "regex") {
                    Some(compile(&s.find))
                } else {
                    None
                }
            })
            .collect(),
    }
}

fn replace_in(
    stem: &str,
    find: &str,
    replace: &str,
    compiled: Option<&Result<regex::Regex, String>>,
) -> Result<String, String> {
    if find.is_empty() {
        return Ok(stem.to_string());
    }
    match compiled {
        Some(Ok(re)) => Ok(re.replace_all(stem, replace).into_owned()),
        Some(Err(e)) => Err(e.clone()),
        None => Ok(stem.replace(find, replace)),
    }
}

fn apply_step(
    stem: String,
    step: &RuleStep,
    compiled: Option<&Result<regex::Regex, String>>,
) -> Result<String, String> {
    match step.kind.as_str() {
        "find_replace" | "replace" | "find" | "regex" => {
            replace_in(&stem, &step.find, &step.replace, compiled)
        }
        "prefix" => Ok(format!("{}{stem}", step.prefix)),
        "suffix" => Ok(format!("{stem}{}", step.suffix)),
        "case" | "case_mode" => Ok(apply_case(&stem, &step.case_mode)),
        "cleanup_spaces" => Ok(collapse_spaces(&stem)),
        "cleanup_special" => Ok(cleanup_special(&stem)),
        "trim" | "trim_name" => Ok(trim_name(&stem)),
        "unicode_nfc" | "nfc" => Ok(normalize_nfc_simple(&stem)),
        _ => {
            let mut s = replace_in(&stem, &step.find, &step.replace, compiled)?;
            s = format!("{}{s}{}", step.prefix, step.suffix);
            if !step.case_mode.is_empty() && step.case_mode != "none" {
                s = apply_case(&s, &step.case_mode);
            }
            Ok(s)
        }
    }
}

/// 템플릿에 {ext} 변수가 있는지(공백 허용: "{ ext }").
fn template_has_ext(template: &str) -> bool {
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(close) = chars[i + 1..].iter().position(|&c| c == '}') {
                let key: String = chars[i + 1..i + 1 + close].iter().collect();
                if key.trim() == "ext" {
                    return true;
                }
                i += close + 2;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn sanitize_var(s: &str) -> String {
    s.chars()
        .map(|c| if c == '/' || c == '\0' { '_' } else { c })
        .collect()
}

fn expand_template(
    template: &str,
    entry: &Entry,
    orig_stem: &str,
    final_ext: &str,
    rules: &Rules,
    counter_value: i64,
) -> String {
    let value_of = |key: &str| -> Option<String> {
        let v = match key {
            "name" => orig_stem.to_string(),
            "ext" => final_ext.to_string(),
            "date" => {
                let ts = if entry.exif_date != 0 {
                    entry.exif_date
                } else {
                    entry.modified
                };
                if ts == 0 || rules.date_format.is_empty() {
                    String::new()
                } else {
                    format_date(ts, &rules.date_format)
                }
            }
            "size" => entry.size.to_string(),
            "width" => entry.width.map(|w| w.to_string()).unwrap_or_default(),
            "height" => entry.height.map(|h| h.to_string()).unwrap_or_default(),
            "camera" => entry.camera.clone(),
            "title" => entry.title.clone(),
            "artist" => entry.artist.clone(),
            "album" => entry.album.clone(),
            "track" => entry.track.clone(),
            "counter" => format_number(counter_value, rules.number_digits, &rules.number_style),
            _ => return None,
        };
        Some(sanitize_var(&v))
    };
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(close) = chars[i + 1..].iter().position(|&c| c == '}') {
                let key: String = chars[i + 1..i + 1 + close].iter().collect();
                match value_of(key.trim()) {
                    Some(v) => out.push_str(&v),
                    None => {
                        // 알 수 없는 변수는 그대로 남겨 오타를 드러낸다.
                        out.push('{');
                        out.push_str(&key);
                        out.push('}');
                    }
                }
                i += close + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// 항목 하나의 새 이름을 계산한다. seq는 번호 순서(0부터).
/// 정규식이 잘못됐으면 Err(한국어 메시지).
fn compute_name(
    entry: &Entry,
    rules: &Rules,
    seq: usize,
    compiled: &CompiledRules,
) -> Result<String, String> {
    let (orig_stem, orig_ext) = split_name(&entry.name, entry.is_dir);
    let final_ext = if entry.is_dir {
        String::new()
    } else if rules.extension.trim().is_empty() {
        orig_ext.clone()
    } else {
        rules.extension.trim().trim_start_matches('.').to_string()
    };
    let counter_value = rules
        .number_start
        .wrapping_add(rules.number_step.wrapping_mul(seq as i64));

    let (mut stem, ext) = if !rules.template.trim().is_empty() {
        let expanded = expand_template(
            &rules.template,
            entry,
            &orig_stem,
            &final_ext,
            rules,
            counter_value,
        );
        if template_has_ext(&rules.template) {
            // 전체 이름 템플릿: 확장자를 다시 붙이지 않는다.
            let (s, e) = split_name(&expanded, false);
            (s, if entry.is_dir { String::new() } else { e })
        } else {
            (expanded, final_ext.clone())
        }
    } else if !rules.steps.is_empty() {
        let mut stem = orig_stem.clone();
        for (i, step) in rules.steps.iter().enumerate() {
            if step.enabled {
                stem = apply_step(stem, step, compiled.steps.get(i).and_then(|o| o.as_ref()))?;
            }
        }
        (stem, final_ext.clone())
    } else {
        let mut stem = replace_in(
            &orig_stem,
            &rules.find,
            &rules.replace,
            compiled.single.as_ref(),
        )?;
        stem = apply_case(&stem, &rules.case_mode);
        stem = format!("{}{stem}{}", rules.prefix, rules.suffix);
        (stem, final_ext.clone())
    };

    if rules.unicode_nfc {
        stem = normalize_nfc_simple(&stem);
    }
    if rules.cleanup_special {
        stem = cleanup_special(&stem);
    }
    if rules.cleanup_spaces {
        stem = collapse_spaces(&stem);
    }
    if rules.trim_name {
        stem = trim_name(&stem);
    }
    if rules.date && entry.modified != 0 && !rules.date_format.is_empty() {
        let ds = format_date(entry.modified, &rules.date_format);
        if !ds.is_empty() {
            stem = if rules.date_position == "suffix" {
                format!("{stem}{}{ds}", rules.date_separator)
            } else {
                format!("{ds}{}{stem}", rules.date_separator)
            };
        }
    }
    if rules.numbering {
        let num = format_number(counter_value, rules.number_digits, &rules.number_style);
        stem = if rules.number_position == "prefix" {
            format!("{num}{}{stem}", rules.number_separator)
        } else {
            format!("{stem}{}{num}", rules.number_separator)
        };
    }
    if ext.is_empty() {
        Ok(stem)
    } else {
        Ok(format!("{stem}.{ext}"))
    }
}

/// 항목 하나의 새 이름. index는 행 위치(0부터). 정규식 오류 시 원래 이름.
/// 미리보기 전체 계산은 preview()를 쓰는 쪽이 맞다(충돌·번호 재시작 포함).
pub fn new_name(entry: &Entry, rules: &Rules, index: usize) -> String {
    let compiled = compile_rules(rules);
    compute_name(entry, rules, index, &compiled).unwrap_or_else(|_| entry.name.clone())
}

fn invalid_name(name: &str, orig_name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("이름이 비어 있습니다");
    }
    // ".txt"처럼 확장자만 남으면 숨김 파일이 되어 버린다. 원래 숨김
    // 파일(.bashrc -> .zshrc) 이름 변경은 허용한다.
    if name.starts_with('.') && !orig_name.starts_with('.') {
        return Some("이름이 비어 있습니다(확장자만 남음)");
    }
    if name.contains('/') || name.contains('\0') {
        return Some("이름에 사용할 수 없는 문자가 있습니다");
    }
    if name == "." || name == ".." {
        return Some("사용할 수 없는 이름입니다");
    }
    if name.len() > 255 {
        return Some("이름이 너무 깁니다(255바이트 초과)");
    }
    None
}

fn error_is_warning_only(error: &str) -> bool {
    error.starts_with("경고:") && !error.contains(';')
}

fn row_applicable(row: &PreviewRow) -> bool {
    row.changed && !row.conflict && (row.error.is_empty() || error_is_warning_only(&row.error))
}

fn set_conflict(row: &mut PreviewRow, msg: &str) {
    row.conflict = true;
    if row.error.is_empty() {
        row.error = msg.to_string();
    } else if error_is_warning_only(&row.error) {
        row.error = format!("{msg}; {}", row.error);
    }
}

/// 모든 행을 미리 계산한다. 입력 순서를 유지하고 파일은 쓰지 않는다.
/// 충돌: 배치 안 대상 중복, 대소문자만 다른 대상, 이미 있는 대상
/// (같은 배치에서 이름이 바뀌어 비워지는 대상과 대소문자만 바꾸는
/// 경우는 충돌이 아니다). 번호는 폴더별/확장자별 재시작을 지원한다.
pub fn preview(entries: &[Entry], rules: &Rules) -> Vec<PreviewRow> {
    let compiled = compile_rules(rules);
    // 번호 순서: 전체 / 폴더별 / 확장자별 / 폴더+확장자별
    let mut counters: HashMap<(String, String), usize> = HashMap::new();
    let mut seqs: Vec<usize> = Vec::with_capacity(entries.len());
    for e in entries {
        let folder_key = if rules.number_per_folder {
            e.folder.clone()
        } else {
            String::new()
        };
        let ext_key = if rules.number_per_ext {
            split_name(&e.name, e.is_dir).1.to_lowercase()
        } else {
            String::new()
        };
        let slot = counters.entry((folder_key, ext_key)).or_insert(0);
        seqs.push(*slot);
        *slot += 1;
    }

    let mut rows: Vec<PreviewRow> = entries
        .iter()
        .zip(seqs.iter())
        .map(|(e, &seq)| {
            let (nn, mut error) = match compute_name(e, rules, seq, &compiled) {
                Ok(nn) => {
                    let err = invalid_name(&nn, &e.name).unwrap_or("").to_string();
                    (nn, err)
                }
                Err(msg) => (e.name.clone(), msg),
            };
            if is_symlink(Path::new(&e.path)) {
                let warning =
                    "경고: 심볼릭 링크 자체의 이름만 바뀝니다(가리키는 대상은 그대로입니다)";
                error = if error.is_empty() {
                    warning.to_string()
                } else {
                    format!("{error}; {warning}")
                };
            }
            let new_path = Path::new(&e.folder).join(&nn).to_string_lossy().to_string();
            PreviewRow {
                old_path: e.path.clone(),
                new_path,
                old_name: e.name.clone(),
                changed: nn != e.name,
                new_name: nn,
                folder: e.folder.clone(),
                is_dir: e.is_dir,
                conflict: false,
                error,
            }
        })
        .collect();

    // 실제로 적용될 행들만 충돌 계산에 넣는다.
    let applicable: Vec<bool> = rows
        .iter()
        .map(|r| r.changed && (r.error.is_empty() || error_is_warning_only(&r.error)))
        .collect();
    let mut target_count: HashMap<String, usize> = HashMap::new();
    let mut target_lower_count: HashMap<String, usize> = HashMap::new();
    for (r, &a) in rows.iter().zip(applicable.iter()) {
        if a {
            *target_count.entry(r.new_path.clone()).or_default() += 1;
            *target_lower_count
                .entry(r.new_path.to_lowercase())
                .or_default() += 1;
        }
    }
    // 기존 경로(소문자) -> (원래 경로, 적용 예정인지)
    let mut old_lower: HashMap<String, Vec<(String, bool)>> = HashMap::new();
    for (r, &a) in rows.iter().zip(applicable.iter()) {
        old_lower
            .entry(r.old_path.to_lowercase())
            .or_default()
            .push((r.old_path.clone(), a));
    }

    // 충돌 판정은 반복한다: 충돌로 적용되지 않는 행은 원래 자리를
    // 비워 주지 않으므로, 그 자리를 노리는 행도 충돌이 된다.
    loop {
        let moving: HashSet<String> = rows
            .iter()
            .zip(applicable.iter())
            .filter(|(r, &a)| a && !r.conflict)
            .map(|(r, _)| r.old_path.clone())
            .collect();
        let mut changed_any = false;
        for i in 0..rows.len() {
            if !applicable[i] || rows[i].conflict {
                continue;
            }
            let r = &rows[i];
            let msg = if target_count.get(&r.new_path).copied().unwrap_or(0) > 1 {
                Some("대상이 중복됩니다")
            } else if target_lower_count
                .get(&r.new_path.to_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
            {
                Some("대소문자만 다른 대상과 충돌합니다")
            } else if std::fs::symlink_metadata(&r.new_path).is_ok()
                && !moving.contains(&r.new_path)
            {
                Some("대상이 이미 존재합니다")
            } else if let Some(olds) = old_lower.get(&r.new_path.to_lowercase()) {
                // 이름이 바뀌지 않는(또는 충돌로 못 바뀌는) 기존 항목과
                // 대소문자만 다른 경우
                let clash = olds.iter().any(|(old, app)| {
                    old != &r.new_path
                        && old != &r.old_path
                        && (!app || !moving.contains(old))
                });
                if clash {
                    Some("대소문자만 다른 기존 항목과 충돌합니다")
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(msg) = msg {
                set_conflict(&mut rows[i], msg);
                changed_any = true;
            }
        }
        if !changed_any {
            break;
        }
    }
    rows
}

// ---------------------------------------------------------- 적용/되돌리기

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    started_at: i64,
    action: String,
    items: Vec<JournalItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalItem {
    old_path: String,
    new_path: String,
}

fn journal_path() -> PathBuf {
    data_dir().join("rename-journal.json")
}

/// 미완료 이름 변경 작업이 남아 있으면 설명을 돌려준다.
pub fn pending_journal() -> Option<String> {
    let path = journal_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => {
            if path.exists() {
                return Some(format!(
                    "미완료 이름 변경 저널이 있지만 읽을 수 없습니다: {}",
                    path.display()
                ));
            }
            return None;
        }
    };
    match serde_json::from_str::<Journal>(&text) {
        Ok(j) => Some(format!(
            "미완료 이름 변경 작업이 있습니다: {} ({}개 항목, 시작 {}). 저널: {}",
            j.action,
            j.items.len(),
            format_date(j.started_at, "%Y-%m-%d %H:%M:%S"),
            path.display()
        )),
        Err(_) => Some(format!(
            "미완료 이름 변경 저널이 있지만 형식이 올바르지 않습니다: {}",
            path.display()
        )),
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    // 예측 불가능한 이름 + O_EXCL 임시 파일 + fsync + rename.
    // 미리 심어 둔 심링크를 따라가 다른 파일을 덮지 않는다.
    write_file_atomic(path, text.as_bytes())
}

fn write_journal(action: &str, rows: &[PreviewRow]) -> Result<(), String> {
    let journal = Journal {
        started_at: now_secs(),
        action: action.to_string(),
        items: rows
            .iter()
            .map(|r| JournalItem {
                old_path: r.old_path.clone(),
                new_path: r.new_path.clone(),
            })
            .collect(),
    };
    let text = serde_json::to_string(&journal).map_err(|e| e.to_string())?;
    write_atomic(&journal_path(), &text)
}

fn unique_temp_path(folder: &Path, index: usize) -> Option<PathBuf> {
    // 예측 불가능한 이름. rename은 심링크 자체를 교체하므로 설령
    // 이름이 겹쳐도 링크 대상 파일을 덮지 않는다.
    for _ in 0..100 {
        let candidate = folder.join(format!(
            ".omafiletools-rename-{}-{index}-{}",
            std::process::id(),
            random_suffix()
        ));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return Some(candidate);
        }
    }
    None
}

/// 부모 폴더까지 함께 바뀐 쌍의 새 경로를 최종 위치로 보정한다.
fn finalize_pairs(pairs: &[(String, String)]) -> Vec<(String, String)> {
    // 부모 폴더 쌍을 맵으로 찾아 경로 접두사를 거슬러 올라간다.
    // (예전 구현은 쌍마다 전체를 훑어 5000개에서 수십 초가 걸렸다.)
    let mut order: Vec<usize> = (0..pairs.len()).collect();
    order.sort_by_key(|&i| Path::new(&pairs[i].0).components().count());
    let mut finals: HashMap<String, String> = HashMap::new();
    for &i in &order {
        let (old, new) = &pairs[i];
        // new의 조상 경로 중 함께 바뀐 폴더가 있으면 그 최종 위치로 보정.
        let mut final_new = new.clone();
        let mut anc = Path::new(new).parent();
        while let Some(a) = anc {
            let a_str = a.to_string_lossy();
            if a_str.as_ref() != old.as_str() {
                if let Some(anc_final) = finals.get(a_str.as_ref()) {
                    let rest = &new[a_str.len() + 1..];
                    final_new = format!("{anc_final}/{rest}");
                    break;
                }
            }
            anc = a.parent();
        }
        finals.insert(old.clone(), final_new);
    }
    pairs
        .iter()
        .map(|(old, new)| {
            (
                old.clone(),
                finals.get(old).cloned().unwrap_or_else(|| new.clone()),
            )
        })
        .collect()
}

/// 공통 적용 엔진. 깊이 그룹별로 2단계(임시 이름 경유) 적용한다.
/// - 적용: 깊은 경로 먼저(자식을 바꾼 뒤 부모 폴더를 바꾼다).
/// - 되돌리기: 얕은 경로 먼저(부모를 되돌린 뒤 자식 경로를 보정해 되돌린다).
/// 같은 깊이 안에서는 맞바꾸기·연쇄가 가능하다. 대상이 이미 있으면
/// 덮어쓰지 않고 그 항목만 원래 이름으로 되돌린다.
fn apply_rows<F: FnMut(usize, usize, &str)>(
    rows: Vec<PreviewRow>,
    mut progress: F,
    shallow_first: bool,
    action: &str,
    record_pairs: bool,
) -> ApplyResult {
    let todo: Vec<PreviewRow> = rows.into_iter().filter(row_applicable).collect();
    let total = todo.len();
    let mut result = ApplyResult::default();
    if total == 0 {
        return result;
    }
    // 원본/대상 중복 행은 전부 제외한다(미리보기를 거치지 않은 입력 방어).
    let mut old_count: HashMap<String, usize> = HashMap::new();
    let mut target_count: HashMap<String, usize> = HashMap::new();
    for r in &todo {
        *old_count.entry(r.old_path.clone()).or_default() += 1;
        *target_count.entry(r.new_path.clone()).or_default() += 1;
    }
    let mut work: Vec<PreviewRow> = Vec::new();
    let mut processed = 0usize;
    for r in todo {
        if old_count.get(&r.old_path).copied().unwrap_or(0) > 1 {
            result.failed += 1;
            result
                .errors
                .push(format!("{}: 원본 경로가 중복됩니다", r.old_name));
            processed += 1;
            progress(processed, total, &r.old_name);
        } else if target_count.get(&r.new_path).copied().unwrap_or(0) > 1 {
            result.failed += 1;
            result
                .errors
                .push(format!("{}: 대상이 중복됩니다", r.old_name));
            processed += 1;
            progress(processed, total, &r.old_name);
        } else {
            work.push(r);
        }
    }

    let mut journal_written = false;
    if !work.is_empty() {
        if let Err(e) = write_journal(action, &work) {
            result.failed += work.len();
            result
                .errors
                .push(format!("저널 기록에 실패해 적용을 중단했습니다: {e}"));
            progress(total, total, "");
            append_history(&HistoryEntry {
                ts: now_secs(),
                tool: "renamer".into(),
                action: action.to_string(),
                detail: format!("{}개 완료, {}개 실패", result.done, result.failed),
                ok: false,
                pairs: Vec::new(),
            });
            return result;
        }
        journal_written = true;
    }

    let mut groups: BTreeMap<usize, Vec<PreviewRow>> = BTreeMap::new();
    for r in work {
        let depth = Path::new(&r.old_path).components().count();
        groups.entry(depth).or_default().push(r);
    }
    let mut depths: Vec<usize> = groups.keys().copied().collect();
    if !shallow_first {
        depths.reverse();
    }

    let mut completed: Vec<(String, String)> = Vec::new();
    for depth in depths {
        let mut group = groups.remove(&depth).unwrap_or_default();
        // 되돌리기에서 부모 폴더가 먼저 복원되면 자식의 현재 경로 접두사를
        // 복원된 부모 경로로 바꿔 준다(최종 경로 쌍/미리보기 경로 쌍 모두 동작).
        if !completed.is_empty() {
            let done_map: HashMap<&str, &str> = completed
                .iter()
                .map(|(o, n)| (o.as_str(), n.as_str()))
                .collect();
            for row in &mut group {
                // 조상 폴더가 여럿 복원됐으면(루트+하위 폴더) 접두사를
                // 단계마다 바꿔야 한다. 한 번만 바꾸면 중간 폴더 이름이
                // 옛 이름으로 남아 자식을 찾지 못한다.
                for _ in 0..=completed.len() {
                    let mut replaced = false;
                    let mut anc = Path::new(&row.old_path).parent();
                    while let Some(a) = anc {
                        let a_str = a.to_string_lossy();
                        if let Some(new) = done_map.get(a_str.as_ref()) {
                            let rest = row.old_path[a_str.len() + 1..].to_string();
                            row.old_path = format!("{new}/{rest}");
                            replaced = true;
                            break;
                        }
                        anc = a.parent();
                    }
                    if !replaced {
                        break;
                    }
                }
            }
        }
        // 1단계: 옛 이름 -> 임시 이름 (같은 폴더, 충돌 없는 이름 확인)
        let mut staged: Vec<(PreviewRow, PathBuf)> = Vec::new();
        for (i, row) in group.into_iter().enumerate() {
            let folder = Path::new(&row.old_path)
                .parent()
                .map(|p| p.to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from(if row.folder.is_empty() {
                    ".".to_string()
                } else {
                    row.folder.clone()
                }));
            match unique_temp_path(&folder, i) {
                Some(tmp) => match std::fs::rename(&row.old_path, &tmp) {
                    Ok(()) => staged.push((row, tmp)),
                    Err(e) => {
                        result.failed += 1;
                        result.errors.push(format!("{}: {e}", row.old_name));
                        processed += 1;
                        progress(processed, total, &row.old_name);
                    }
                },
                None => {
                    result.failed += 1;
                    result.errors.push(format!(
                        "{}: 임시 이름을 만들 수 없습니다",
                        row.old_name
                    ));
                    processed += 1;
                    progress(processed, total, &row.old_name);
                }
            }
        }
        // 2단계: 임시 이름 -> 새 이름 (대상이 있으면 덮어쓰지 않는다)
        for (row, tmp) in staged {
            // 되돌리기에서 원래 폴더가 사라졌으면 다시 만든다.
            if let Some(parent) = Path::new(&row.new_path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            if std::fs::symlink_metadata(&row.new_path).is_ok() {
                let rollback = std::fs::rename(&tmp, &row.old_path);
                result.failed += 1;
                result.errors.push(match rollback {
                    Ok(()) => format!("{}: 대상이 이미 존재해 건너뛰었습니다", row.new_name),
                    Err(e) => format!(
                        "{}: 대상이 이미 존재하고 복구도 실패했습니다({e}). 임시 이름으로 남아 있습니다: {}",
                        row.new_name,
                        tmp.display()
                    ),
                });
            } else {
                match std::fs::rename(&tmp, &row.new_path) {
                    Ok(()) => {
                        result.done += 1;
                        completed.push((row.old_path.clone(), row.new_path.clone()));
                    }
                    Err(e) => {
                        let rollback = std::fs::rename(&tmp, &row.old_path);
                        result.failed += 1;
                        result.errors.push(match rollback {
                            Ok(()) => format!("{}: {e}", row.new_name),
                            Err(re) => format!(
                                "{}: {e} (복구 실패: {re}). 임시 이름으로 남아 있습니다: {}",
                                row.new_name,
                                tmp.display()
                            ),
                        });
                    }
                }
            }
            processed += 1;
            progress(processed, total, &row.new_name);
        }
    }

    if journal_written {
        let _ = std::fs::remove_file(journal_path());
    }
    result.pairs = finalize_pairs(&completed);
    append_history(&HistoryEntry {
        ts: now_secs(),
        tool: "renamer".into(),
        action: action.to_string(),
        detail: format!("{}개 완료, {}개 실패", result.done, result.failed),
        ok: result.failed == 0,
        pairs: if record_pairs {
            result.pairs.clone()
        } else {
            Vec::new()
        },
    });
    result
}

/// 미리보기 행 중 바뀐 것·충돌 없는 것·오류 없는 것(경고만 있는 행 포함)을
/// 적용한다. 깊은 경로 먼저, 2단계 임시 이름 방식이라 맞바꾸기가 된다.
/// 시작 시 저널을 쓰고 끝나면 지우며, history에 기록한다.
/// progress(끝난 수, 전체 수, 현재 이름)가 항목마다 불린다.
pub fn apply<F: FnMut(usize, usize, &str)>(rows: &[PreviewRow], progress: F) -> ApplyResult {
    apply_rows(rows.to_vec(), progress, false, "이름 변경", true)
}

/// 이전 적용을 되돌린다: 새 경로를 옛 경로로. 얕은 경로 먼저 처리해
/// 부모 폴더와 자식이 함께 바뀐 경우도 복원된다.
pub fn undo<F: FnMut(usize, usize, &str)>(
    pairs: &[(String, String)],
    progress: F,
) -> ApplyResult {
    // 옛 버전 이력의 휴지통 쌍 (원본, "휴지통")처럼 실제 경로가 아닌
    // 쌍은 되돌리지 않는다. 그대로 rename하면 현재 폴더의 "휴지통"이라는
    // 이름의 엉뚱한 파일을 옮겨 버린다.
    let (valid, invalid): (Vec<_>, Vec<_>) = pairs.iter().partition(|(old, new)| {
        new != "휴지통"
            && !(Path::new(old).is_absolute() && !Path::new(new).is_absolute())
    });
    // 동기화 덮어쓰기 백업 복원: 원래 자리에 지금 파일(새 버전)이
    // 있으면 휴지통으로 비켜 두고 옛 버전을 되돌린다. 맞바꾸기 쌍
    // (다른 쌍의 새 경로가 원래 자리인 경우)은 건드리지 않는다.
    let new_paths: HashSet<&str> = valid.iter().map(|(_, n)| n.as_str()).collect();
    let mut to_undo: Vec<&(String, String)> = Vec::new();
    let mut pre_errors: Vec<String> = Vec::new();
    for pair in &valid {
        let (old, new) = (&pair.0, &pair.1);
        let old_md = std::fs::symlink_metadata(old);
        let new_md = std::fs::symlink_metadata(new);
        let restore_over = old != new
            && !new_paths.contains(old.as_str())
            && old_md.as_ref().map(|m| !m.is_dir()).unwrap_or(false)
            && new_md.as_ref().map(|m| !m.is_dir()).unwrap_or(false);
        if restore_over {
            match trash_one_dest(Path::new(old)) {
                Ok(_) => to_undo.push(pair),
                Err(e) => pre_errors.push(format!(
                    "{old}: 지금 파일을 휴지통으로 비켜 두지 못해 복원하지 않았습니다 ({e})"
                )),
            }
        } else {
            to_undo.push(pair);
        }
    }
    let mut result = undo_valid(&to_undo, progress);
    result.failed += pre_errors.len();
    result.errors.extend(pre_errors);
    for (old, new) in invalid {
        result.failed += 1;
        result.errors.push(format!(
            "{old}: 되돌릴 위치를 알 수 없습니다 ({new}). 휴지통에서 직접 복원하세요"
        ));
    }
    result
}

fn undo_valid<F: FnMut(usize, usize, &str)>(
    pairs: &[&(String, String)],
    progress: F,
) -> ApplyResult {
    let rows: Vec<PreviewRow> = pairs
        .iter()
        .map(|(old, new)| {
            let (old, new) = (old.as_str(), new.as_str());
            let np = Path::new(new);
            PreviewRow {
                old_path: new.to_string(),
                new_path: old.to_string(),
                old_name: np
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                new_name: Path::new(old)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                folder: np
                    .parent()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                is_dir: np.is_dir(),
                changed: old != new,
                conflict: false,
                error: String::new(),
            }
        })
        .collect();
    let mut result = apply_rows(rows, progress, true, "이름 변경 되돌리기", false);
    result.pairs.clear();
    result
}

// ------------------------------------------------------------------ 프리셋

fn presets_path() -> PathBuf {
    data_dir().join("presets.json")
}

fn load_presets_strict() -> Result<Vec<Preset>, String> {
    let path = presets_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("프리셋 파일을 읽을 수 없습니다: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("프리셋 파일 형식이 올바르지 않습니다: {e}"))
}

/// 저장된 프리셋 목록. 파일이 없거나 깨졌으면 빈 목록.
pub fn load_presets() -> Vec<Preset> {
    load_presets_strict().unwrap_or_default()
}

/// 프리셋 목록을 오류와 함께 읽는다 (깨진 파일을 조용히 숨기지 않음).
pub fn load_presets_checked() -> Result<Vec<Preset>, String> {
    load_presets_strict()
}

/// 프리셋 저장(같은 이름이면 교체). data_dir/presets.json에 원자적으로 쓴다.
pub fn save_preset(preset: &Preset) -> Result<(), String> {
    let name = preset.name.trim().to_string();
    if name.is_empty() {
        return Err("프리셋 이름이 비어 있습니다".to_string());
    }
    let mut list = load_presets_strict()?;
    let mut to_save = preset.clone();
    to_save.name = name.clone();
    match list.iter_mut().find(|p| p.name == name) {
        Some(slot) => *slot = to_save,
        None => list.push(to_save),
    }
    let text = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
    write_atomic(&presets_path(), &text)
}

/// 이름으로 프리셋 삭제. 없으면 오류.
pub fn delete_preset(name: &str) -> Result<(), String> {
    let mut list = load_presets_strict()?;
    let before = list.len();
    list.retain(|p| p.name != name);
    if list.len() == before {
        return Err(format!("프리셋을 찾을 수 없습니다: {name}"));
    }
    let text = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
    write_atomic(&presets_path(), &text)
}

// ------------------------------------------------------------------ 테스트

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            path: format!("/nonexistent-oma-filetools/{name}"),
            name: name.to_string(),
            folder: "/nonexistent-oma-filetools".to_string(),
            modified: 1_700_000_000, // 2023-11-14 UTC
            ..Entry::default()
        }
    }

    #[test]
    fn regex_capture_groups() {
        let rules = Rules {
            find: r"^(IMG)_(\d+)$".into(),
            replace: "$2-$1".into(),
            regex_find: true,
            ..Rules::default()
        };
        let rows = preview(&[entry("IMG_1234.jpg")], &rules);
        assert_eq!(rows[0].new_name, "1234-IMG.jpg");
        assert!(rows[0].error.is_empty());
    }

    #[test]
    fn regex_invalid_is_error_not_change() {
        let rules = Rules {
            find: "(".into(),
            replace: "x".into(),
            regex_find: true,
            ..Rules::default()
        };
        let rows = preview(&[entry("a.txt")], &rules);
        assert_eq!(rows[0].new_name, "a.txt");
        assert!(!rows[0].changed);
        assert!(rows[0].error.contains("정규식 오류"));
    }

    #[test]
    fn template_variables() {
        let mut e = entry("photo.jpg");
        e.width = Some(4032);
        e.height = Some(3024);
        e.camera = "Pixel 8".into();
        e.title = "바다".into();
        let rules = Rules {
            template: "{date}_{counter}_{title}_{width}x{height}".into(),
            date_format: "%Y%m%d".into(),
            number_digits: 2,
            ..Rules::default()
        };
        let rows = preview(&[e], &rules);
        assert_eq!(rows[0].new_name, "20231114_01_바다_4032x3024.jpg");
    }

    #[test]
    fn template_with_ext_is_full_name() {
        let rules = Rules {
            template: "{name}_copy.{ext}".into(),
            ..Rules::default()
        };
        let rows = preview(&[entry("a.txt")], &rules);
        assert_eq!(rows[0].new_name, "a_copy.txt");
    }

    #[test]
    fn roman_and_alpha_numbers() {
        assert_eq!(format_number(4, 3, "roman"), "IV");
        assert_eq!(format_number(2024, 3, "roman"), "MMXXIV");
        assert_eq!(format_number(1, 3, "alpha"), "A");
        assert_eq!(format_number(27, 3, "alpha"), "AA");
        assert_eq!(format_number(28, 3, "alpha"), "AB");
        let rules = Rules {
            numbering: true,
            number_style: "roman".into(),
            number_start: 4,
            ..Rules::default()
        };
        let rows = preview(&[entry("a.txt"), entry("b.txt")], &rules);
        assert_eq!(rows[0].new_name, "a_IV.txt");
        assert_eq!(rows[1].new_name, "b_V.txt");
    }

    #[test]
    fn number_per_ext_restarts() {
        let rules = Rules {
            numbering: true,
            number_per_ext: true,
            number_digits: 1,
            ..Rules::default()
        };
        let rows = preview(
            &[entry("a.jpg"), entry("b.png"), entry("c.jpg")],
            &rules,
        );
        assert_eq!(rows[0].new_name, "a_1.jpg");
        assert_eq!(rows[1].new_name, "b_1.png");
        assert_eq!(rows[2].new_name, "c_2.jpg");
    }

    #[test]
    fn cleanup_rules() {
        let rules = Rules {
            cleanup_spaces: true,
            cleanup_special: true,
            trim_name: true,
            ..Rules::default()
        };
        let rows = preview(&[entry("  a   b!! c  .txt")], &rules);
        assert_eq!(rows[0].new_name, "a b c.txt");
    }

    #[test]
    fn steps_apply_in_order() {
        let rules = Rules {
            steps: vec![
                RuleStep {
                    kind: "prefix".into(),
                    prefix: "IMG_".into(),
                    ..RuleStep::default()
                },
                RuleStep {
                    kind: "find_replace".into(),
                    find: "IMG".into(),
                    replace: "사진".into(),
                    ..RuleStep::default()
                },
                RuleStep {
                    kind: "case".into(),
                    case_mode: "upper".into(),
                    enabled: false,
                    ..RuleStep::default()
                },
            ],
            ..Rules::default()
        };
        let rows = preview(&[entry("001.jpg")], &rules);
        assert_eq!(rows[0].new_name, "사진_001.jpg");
    }

    #[test]
    fn unicode_nfc_hangul_jamo() {
        // ㄱ + ㅏ + ㄱ(종성) -> 각
        assert_eq!(normalize_nfc_simple("\u{1100}\u{1161}\u{11A8}"), "각");
        assert_eq!(normalize_nfc_simple("e\u{0301}"), "é");
    }

    #[test]
    fn duplicate_target_conflict() {
        let rules = Rules {
            template: "same".into(),
            ..Rules::default()
        };
        let rows = preview(&[entry("a.txt"), entry("b.txt")], &rules);
        assert!(rows.iter().all(|r| r.conflict));
    }

    #[test]
    fn id3v2_tags() {
        fn frame(id: &str, text: &str) -> Vec<u8> {
            let mut v = Vec::new();
            v.extend_from_slice(id.as_bytes());
            v.extend_from_slice(&((text.len() + 1) as u32).to_be_bytes());
            v.extend_from_slice(&[0, 0, 3]);
            v.extend_from_slice(text.as_bytes());
            v
        }
        let mut tag = Vec::new();
        tag.extend(frame("TIT2", "노래 제목"));
        tag.extend(frame("TPE1", "가수"));
        tag.extend(frame("TRCK", "3/12"));
        let mut buf = Vec::new();
        buf.extend_from_slice(b"ID3");
        buf.extend_from_slice(&[3, 0, 0, 0, 0, 0, tag.len() as u8]);
        buf.extend(tag);
        let mut e = entry("song.mp3");
        parse_id3v2(&buf, &mut e);
        assert_eq!(e.title, "노래 제목");
        assert_eq!(e.artist, "가수");
        assert_eq!(e.track, "3");
    }

    #[test]
    fn flac_vorbis_comment() {
        let mut comment = Vec::new();
        comment.extend_from_slice(&0u32.to_le_bytes()); // vendor 길이
        comment.extend_from_slice(&2u32.to_le_bytes()); // 항목 수
        for item in ["TITLE=플랙 노래", "TRACKNUMBER=07"] {
            comment.extend_from_slice(&(item.len() as u32).to_le_bytes());
            comment.extend_from_slice(item.as_bytes());
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(b"fLaC");
        buf.push(0x84); // 마지막 블록 + Vorbis comment(4)
        buf.extend_from_slice(&[
            (comment.len() >> 16) as u8,
            (comment.len() >> 8) as u8,
            comment.len() as u8,
        ]);
        buf.extend(comment);
        let mut e = entry("song.flac");
        parse_flac(&buf, &mut e);
        assert_eq!(e.title, "플랙 노래");
        assert_eq!(e.track, "07");
    }

    #[test]
    fn jpeg_exif_model_and_date() {
        // 리틀엔디언 TIFF: IFD0(Model, Exif 포인터) + Exif IFD(DateTimeOriginal)
        let mut tiff: Vec<u8> = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 오프셋
        // IFD0: 항목 2개, 크기 2+24+4=30 -> 문자열은 38부터
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&0x0110u16.to_le_bytes()); // Model
        tiff.extend_from_slice(&2u16.to_le_bytes()); // ASCII
        tiff.extend_from_slice(&5u32.to_le_bytes()); // "CamX\0"
        tiff.extend_from_slice(&38u32.to_le_bytes());
        tiff.extend_from_slice(&0x8769u16.to_le_bytes()); // Exif IFD 포인터
        tiff.extend_from_slice(&4u16.to_le_bytes()); // LONG
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&43u32.to_le_bytes()); // Exif IFD 오프셋
        tiff.extend_from_slice(&0u32.to_le_bytes()); // 다음 IFD 없음
        tiff.extend_from_slice(b"CamX\0"); // 38..43
        // Exif IFD at 43: 항목 1개, 크기 2+12+4=18 -> 문자열은 61부터
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x9003u16.to_le_bytes()); // DateTimeOriginal
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&20u32.to_le_bytes());
        tiff.extend_from_slice(&61u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        tiff.extend_from_slice(b"2023:01:02 03:04:05\0");

        let mut jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let seg_len = (2 + 6 + tiff.len()) as u16;
        jpeg.extend_from_slice(&seg_len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend(tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let (camera, date) = parse_jpeg_exif(&jpeg);
        assert_eq!(camera, "CamX");
        assert_eq!(format_date(date, "%Y-%m-%d %H:%M:%S"), "2023-01-02 03:04:05");
    }
}
