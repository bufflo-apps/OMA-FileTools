//! v4 전수조사 회귀 테스트. 각 테스트는 수정 전 코드에서 실패하던
//! 문제를 재현한다 (동기화 미리보기 불일치, 덮어쓰기 백업 없음,
//! 임시 파일 심링크, 중복 전부 삭제, 보호 폴더 상대 경로,
//! 심링크 해시 캐시, FIFO 멈춤 등).
use filetools_core::{common, compare, dupe, renamer};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn tmpdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "oma-ft-repro-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn write(p: &Path, c: &[u8]) {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, c).unwrap();
}

#[test]
fn repro_sync_preview_differs_from_run() {
    let base = tmpdir("sync");
    let (l, r) = (base.join("l"), base.join("r"));
    write(&l.join("seen.txt"), b"seen");
    fs::create_dir_all(&r).unwrap();
    let plan = compare::sync_plan(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, true,
    ).unwrap();
    assert_eq!(plan.copy, vec!["seen.txt".to_string()]);
    // 미리보기 뒤에 생긴 파일들
    write(&l.join("unseen.txt"), b"unseen");
    write(&r.join("extra-unseen.txt"), b"extra");
    let cancel = AtomicBool::new(false);
    let report = compare::sync_run(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, true, &plan, &cancel, &|_, _, _| {},
    ).unwrap();
    assert!(report.needs_repreview, "변경 감지 시 중단해야 함: {report:?}");
    assert!(!r.join("unseen.txt").exists(), "미리보기에 없던 파일이 복사됨: {report:?}");
    assert!(!r.join("seen.txt").exists(), "중단 시 아무것도 복사하면 안 됨: {report:?}");
    assert!(r.join("extra-unseen.txt").exists(), "미리보기에 없던 파일이 삭제됨: {report:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn repro_sync_overwrite_no_backup() {
    let base = tmpdir("overwrite");
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    let (l, r) = (base.join("l"), base.join("r"));
    write(&l.join("a.txt"), b"new-content-longer");
    write(&r.join("a.txt"), b"old");
    let plan = compare::sync_plan(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false,
    ).unwrap();
    let cancel = AtomicBool::new(false);
    let report = compare::sync_run(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false, &plan, &cancel, &|_, _, _| {},
    ).unwrap();
    assert_eq!(report.copied, 1, "{report:?}");
    assert_eq!(report.backed_up, 1, "{report:?}");
    // 옛 내용이 휴지통 어딘가에 남아 있어야 한다
    let trash = base.join("xdg/Trash/files");
    let found = fs::read_dir(&trash)
        .map(|rd| rd.filter_map(|e| e.ok()).any(|e| {
            fs::read(e.path()).map(|c| c == b"old").unwrap_or(false)
        }))
        .unwrap_or(false);
    assert!(found, "덮어쓴 옛 버전 백업이 없음");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn repro_temp_symlink_overwrites_victim() {
    let base = tmpdir("tmplink");
    let (src, dst, victim) = (base.join("src.txt"), base.join("dst.txt"), base.join("victim.txt"));
    write(&src, b"attacker-controlled-copy");
    write(&victim, b"victim-original");
    // 예측 가능한 임시 이름에 심링크를 미리 심는다
    let now = common::now_secs();
    for sec in now..now + 10 {
        let tmp = base.join(format!(".omafiletools-copy-{}-{sec}", std::process::id()));
        let _ = std::os::unix::fs::symlink(&victim, &tmp);
    }
    let _ = common::copy_atomic(&src, &dst, &base);
    assert_eq!(fs::read(&victim).unwrap(), b"victim-original", "심링크 따라가 대상 덮어씀");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn repro_dupe_trash_all_and_protected() {
    let base = tmpdir("dupeall");
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    write(&base.join("keep/a.bin"), b"same");
    write(&base.join("b.bin"), b"same");
    let paths = vec![
        base.join("keep/a.bin").to_string_lossy().into_owned(),
        base.join("b.bin").to_string_lossy().into_owned(),
    ];
    let opts = dupe::ScanOptions {
        protected_folders: vec![base.join("keep").to_string_lossy().into_owned()],
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(
        &[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {},
    );
    let result = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    assert_eq!(result.groups.len(), 1);
    let op = dupe::trash_files_guarded(
        &paths, &result.groups, &opts.protected_folders, &HashMap::new(), &cancel, &|_| {},
    );
    let remaining = paths.iter().filter(|p| Path::new(p).exists()).count();
    assert!(remaining >= 1, "전부 삭제됨: {op:?}");
    assert!(base.join("keep/a.bin").exists(), "보호 파일이 삭제됨: {op:?}");
    assert!(!op.failed.is_empty(), "거부 사유가 보여야 함: {op:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn repro_protected_relative_path() {
    let base = tmpdir("prot");
    write(&base.join("keep/a.bin"), b"same");
    write(&base.join("b.bin"), b"same");
    let opts = dupe::ScanOptions {
        protected_folders: vec!["keep".to_string()],
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    // 앱 실행 폴더(cwd)가 스캔 폴더 밖인 실제 상황
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(std::env::temp_dir()).unwrap();
    let (entries, errors) = dupe::collect(
        &[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {},
    );
    std::env::set_current_dir(prev).unwrap();
    let a = entries.iter().find(|e| e.path.ends_with("keep/a.bin")).unwrap();
    assert!(a.protected || !errors.is_empty(),
        "상대 경로 보호 폴더가 조용히 무효: protected={} errors={errors:?}", a.protected);
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn repro_symlink_hash_cache_stale() {
    let base = tmpdir("linkcache");
    std::env::set_var("XDG_CACHE_HOME", base.join("cache"));
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    let (l, r) = (base.join("l"), base.join("r"));
    fs::create_dir_all(&l).unwrap();
    fs::create_dir_all(&r).unwrap();
    // 샘플 구간 밖(100KiB 지점)만 다른 1MiB 파일
    let mut content = vec![7u8; 1024 * 1024];
    let target = base.join("target.bin");
    write(&target, &content);
    write(&r.join("a.bin"), &content);
    std::os::unix::fs::symlink(&target, l.join("a.bin")).unwrap();
    let cancel = AtomicBool::new(false);
    let res = compare::compare_folders(
        &l, &r, compare::Criterion::Hash, &[], &cancel, &|_, _, _| {},
    ).unwrap();
    assert_eq!(res.entries[0].status, compare::Status::Same);
    // 대상 내용을 제자리에서 바꾼다(링크 자체 메타데이터는 그대로)
    content[100 * 1024] = 9;
    write(&target, &content);
    let res2 = compare::compare_folders(
        &l, &r, compare::Criterion::Hash, &[], &cancel, &|_, _, _| {},
    ).unwrap();
    assert_eq!(res2.entries[0].status, compare::Status::Different,
        "낡은 캐시 해시로 같다고 판정");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn repro_fifo_hash_hangs() {
    let base = tmpdir("fifo");
    let fifo = base.join("pipe");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success());
    // 수정 전에는 여기서 영원히 멈춘다 (timeout으로 확인)
    let r = common::hash_file_blake3(&fifo);
    assert!(r.is_err(), "FIFO 해시는 오류로 끝나야 한다");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sync_modified_after_preview_aborts() {
    let base = tmpdir("syncmod");
    let (l, r) = (base.join("l"), base.join("r"));
    write(&l.join("a.txt"), b"version-1");
    write(&r.join("a.txt"), b"old");
    let plan = compare::sync_plan(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false,
    ).unwrap();
    write(&l.join("a.txt"), b"version-2-changed");
    let cancel = AtomicBool::new(false);
    let report = compare::sync_run(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false, &plan, &cancel, &|_, _, _| {},
    ).unwrap();
    assert!(report.needs_repreview, "{report:?}");
    assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"old");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn sync_overwrite_undo_restores_old_version() {
    let base = tmpdir("syncundo");
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    let (l, r) = (base.join("l"), base.join("r"));
    write(&l.join("a.txt"), b"new-content-longer");
    write(&r.join("a.txt"), b"old");
    let plan = compare::sync_plan(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false,
    ).unwrap();
    let cancel = AtomicBool::new(false);
    let report = compare::sync_run(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::SizeDate,
        &[], None, false, &plan, &cancel, &|_, _, _| {},
    ).unwrap();
    assert_eq!(report.backed_up, 1, "{report:?}");
    assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"new-content-longer");
    // 작업 이력의 되돌리기 쌍으로 옛 버전 복원
    let history = common::read_history(10);
    let entry = history.iter().find(|h| h.action == "sync" && !h.pairs.is_empty())
        .expect("동기화 이력에 되돌리기 쌍이 있어야 함");
    let undo = renamer::undo(&entry.pairs, |_, _, _| {});
    assert_eq!(undo.failed, 0, "{undo:?}");
    assert_eq!(fs::read(r.join("a.txt")).unwrap(), b"old");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn fifo_compare_and_sync_skip() {
    let base = tmpdir("fifocmp");
    let (l, r) = (base.join("l"), base.join("r"));
    fs::create_dir_all(&l).unwrap();
    fs::create_dir_all(&r).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(l.join("pipe")).status().unwrap().success());
    write(&r.join("pipe"), b"");
    write(&l.join("real.txt"), b"real");
    let cancel = AtomicBool::new(false);
    // 해시 기준이어도 FIFO에서 멈추지 않아야 한다
    let res = compare::compare_folders(
        &l, &r, compare::Criterion::Hash, &[], &cancel, &|_, _, _| {},
    ).unwrap();
    let pipe = res.entries.iter().find(|e| e.rel == "pipe").unwrap();
    assert!(pipe.note.contains("특수 파일"), "{pipe:?}");
    let plan = compare::sync_plan(
        &l, &r, compare::Direction::LeftToRight, compare::Criterion::Hash,
        &[], None, true,
    ).unwrap();
    assert!(!plan.copy.contains(&"pipe".to_string()), "{plan:?}");
    assert!(plan.warnings.iter().any(|w| w.contains("pipe")), "{plan:?}");
    assert!(plan.copy.contains(&"real.txt".to_string()));
    // 텍스트 diff도 오류로 끝나야 한다
    assert!(compare::diff_text_files(&l.join("pipe"), &r.join("pipe"), false).is_err());
    assert!(compare::hex_diff(&l.join("pipe"), &r.join("pipe")).is_err());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dupe_guard_move_hardlink_and_unknown() {
    let base = tmpdir("guard");
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    write(&base.join("keep/a.bin"), b"same-content");
    write(&base.join("b.bin"), b"same-content");
    write(&base.join("c.bin"), b"same-content");
    let opts = dupe::ScanOptions {
        protected_folders: vec![base.join("keep").to_string_lossy().into_owned()],
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    let result = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    assert_eq!(result.groups.len(), 1);
    let all: Vec<String> = result.groups[0].files.iter().map(|f| f.path.clone()).collect();
    // 전부 이동하려 해도 보호 파일은 남고 최소 1개 규칙이 적용된다
    let dest = base.join("moved");
    let op = dupe::move_files_guarded(
        &all, &result.groups, &opts.protected_folders,
        &dest.to_string_lossy(), &cancel, &|_| {},
    );
    assert!(base.join("keep/a.bin").exists(), "{op:?}");
    assert!(!op.failed.is_empty(), "{op:?}");
    // 스캔에 없는 파일은 거부
    write(&base.join("outsider.bin"), b"same-content");
    let op2 = dupe::trash_files_guarded(
        &[base.join("outsider.bin").to_string_lossy().into_owned()],
        &result.groups, &opts.protected_folders, &HashMap::new(), &cancel, &|_| {},
    );
    assert_eq!(op2.done, 0, "{op2:?}");
    assert!(base.join("outsider.bin").exists());
    // 보호 파일을 하드링크로 교체하려 해도 거부
    let keep = base.join("b.bin").to_string_lossy().into_owned();
    let prot = base.join("keep/a.bin").to_string_lossy().into_owned();
    let op3 = dupe::replace_with_hardlink_guarded(
        &[(keep, vec![prot])], &result.groups, &opts.protected_folders,
    );
    assert_eq!(op3.done, 0, "{op3:?}");
    assert!(!op3.failed.is_empty());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dupe_date_filter_and_empty_lists() {
    let base = tmpdir("datefilter");
    write(&base.join("old.bin"), b"same");
    write(&base.join("new.bin"), b"same");
    write(&base.join("empty.txt"), b"");
    fs::create_dir_all(base.join("emptydir")).unwrap();
    // old.bin 수정일을 과거로
    let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    let f = fs::File::options().write(true).open(base.join("old.bin")).unwrap();
    f.set_modified(old_time).unwrap();
    drop(f);
    let opts = dupe::ScanOptions {
        modified_after: 1_700_000_000,
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    assert!(entries.iter().all(|e| !e.path.ends_with("old.bin")), "{entries:?}");
    assert!(entries.iter().any(|e| e.path.ends_with("new.bin")));
    let result = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    assert!(result.empty_files.iter().any(|p| p.ends_with("empty.txt")), "{result:?}");
    assert!(result.empty_folders.iter().any(|p| p.ends_with("emptydir")), "{result:?}");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn protected_nonexistent_warns() {
    let base = tmpdir("protwarn");
    write(&base.join("a.bin"), b"x");
    let opts = dupe::ScanOptions {
        protected_folders: vec!["/nonexistent-oma-keep-xyz".to_string()],
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let (_entries, errors) = dupe::collect(
        &[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {},
    );
    assert!(errors.iter().any(|e| e.contains("보호 폴더가 없어")), "{errors:?}");
    let _ = fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn atomic_write_does_not_follow_symlink() {
    let base = tmpdir("atomiclink");
    let victim = base.join("victim.txt");
    let settings = base.join("settings.json");
    write(&victim, b"victim-original");
    std::os::unix::fs::symlink(&victim, &settings).unwrap();
    common::write_file_atomic(&settings, b"{\"theme\":\"dark\"}").unwrap();
    assert_eq!(fs::read(&victim).unwrap(), b"victim-original");
    assert_eq!(fs::read(&settings).unwrap(), b"{\"theme\":\"dark\"}");
    assert!(!settings.is_symlink());
    let _ = fs::remove_dir_all(&base);
}
