//! Integration tests with real files: compare, duplicate, rename, BLAKE3.
use filetools_core::common::{blake3_hex, hash_file_blake3};
use filetools_core::{compare, dupe, renamer};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

fn tmpdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omafiletools-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn blake3_official_vectors() {
    // Official BLAKE3 test vectors (input = repeating 0,1,2,...251 pattern).
    assert_eq!(
        blake3_hex(b""),
        "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
    );
    // Chunk-boundary consistency: hashing in pieces equals one shot.
    let input: Vec<u8> = (0..5000).map(|i| (i % 251) as u8).collect();
    let mut h = filetools_core::common::Blake3::new();
    for chunk in input.chunks(777) {
        h.update(chunk);
    }
    assert_eq!(filetools_core::common::hex(&h.finalize()), blake3_hex(&input));
}

#[test]
fn compare_real_folders_and_sync() {
    let base = tmpdir("compare");
    let left = base.join("left");
    let right = base.join("right");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("same.txt"), "hello\n").unwrap();
    fs::write(right.join("same.txt"), "hello\n").unwrap();
    fs::write(left.join("diff.txt"), "left version\n").unwrap();
    fs::write(right.join("diff.txt"), "right version, longer\n").unwrap();
    fs::write(left.join("only-left.txt"), "L").unwrap();
    fs::write(right.join("only-right.txt"), "R").unwrap();
    fs::write(left.join("old-name.txt"), "renamed content").unwrap();
    fs::write(right.join("new-name.txt"), "renamed content").unwrap();
    fs::write(left.join("sub/nested.txt"), "nested").unwrap();

    let cancel = AtomicBool::new(false);
    let result = compare::compare_folders(
        &left,
        &right,
        compare::Criterion::Hash,
        &[],
        &cancel,
        &|_, _, _| {},
    )
    .unwrap();
    let status_of = |rel: &str| {
        result
            .entries
            .iter()
            .find(|e| e.rel == rel)
            .map(|e| e.status)
    };
    assert_eq!(status_of("same.txt"), Some(compare::Status::Same));
    assert_eq!(status_of("diff.txt"), Some(compare::Status::Different));
    assert_eq!(status_of("only-left.txt"), Some(compare::Status::LeftOnly));
    assert_eq!(status_of("only-right.txt"), Some(compare::Status::RightOnly));
    assert_eq!(status_of("old-name.txt"), Some(compare::Status::Renamed));

    // Sync left -> right, selected only (미리보기 계획 그대로 실행).
    let selected = ["diff.txt".to_string(), "sub/nested.txt".to_string()];
    let plan = compare::sync_plan(
        &left,
        &right,
        compare::Direction::LeftToRight,
        compare::Criterion::Hash,
        &[],
        Some(&selected),
        false,
    )
    .unwrap();
    let report = compare::sync_run(
        &left,
        &right,
        compare::Direction::LeftToRight,
        compare::Criterion::Hash,
        &[],
        Some(&selected),
        false,
        &plan,
        &cancel,
        &|_, _, _| {},
    )
    .unwrap();
    assert_eq!(report.copied, 2, "errors: {:?}", report.errors);
    assert_eq!(
        fs::read_to_string(right.join("diff.txt")).unwrap(),
        "left version\n"
    );
    assert_eq!(
        fs::read_to_string(right.join("sub/nested.txt")).unwrap(),
        "nested"
    );
    // Not selected: untouched.
    assert!(!right.join("only-left.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dupe_real_files() {
    let base = tmpdir("dupe");
    let payload = vec![7u8; 200_000];
    fs::write(base.join("a.bin"), &payload).unwrap();
    fs::create_dir_all(base.join("sub")).unwrap();
    fs::write(base.join("sub/b.bin"), &payload).unwrap();
    fs::write(base.join("unique.bin"), b"unique").unwrap();
    fs::write(base.join("same-size-diff.bin"), vec![9u8; 200_000]).unwrap();

    let options = dupe::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let (entries, errors) = dupe::collect(
        &[base.to_string_lossy().into_owned()],
        &options,
        &cancel,
        &|_| {},
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(entries.len(), 4);
    let result = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &options, &cancel, &|_| {});
    assert_eq!(result.groups.len(), 1, "groups: {:?}", result.groups.len());
    assert_eq!(result.groups[0].files.len(), 2);
    assert_eq!(result.wasted_bytes, 200_000);

    // Auto-select keeps exactly one, trash reports exact done_paths.
    let selected = dupe::auto_select(&result.groups, dupe::KeepRule::Oldest, &options);
    assert_eq!(selected.len(), 1);
    // Point HOME at the temp dir so the trash fallback stays inside it.
    std::env::set_var("XDG_DATA_HOME", base.join("xdg"));
    let op = dupe::trash_files(
        &selected,
        &std::collections::HashMap::new(),
        &cancel,
        &|_| {},
    );
    assert_eq!(op.done, 1, "failed: {:?}", op.failed);
    assert_eq!(op.done_paths, selected);
    assert!(!PathBuf::from(&selected[0]).exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rename_real_files() {
    let base = tmpdir("rename");
    fs::write(base.join("photo 1.jpg"), b"jpeg-bytes-1").unwrap();
    fs::write(base.join("photo 2.jpg"), b"jpeg-bytes-2").unwrap();
    let entries = renamer::collect(&[base.to_string_lossy().into_owned()], true);
    let files: Vec<_> = entries.into_iter().filter(|e| !e.is_dir).collect();
    assert_eq!(files.len(), 2);

    let mut rules = renamer::Rules::default();
    rules.regex_find = true;
    rules.find = r"photo (\d+)".into();
    rules.replace = "IMG_$1".into();
    rules.cleanup_spaces = true;
    let rows = renamer::preview(&files, &rules);
    assert!(rows.iter().all(|r| r.changed && !r.conflict && r.error.is_empty()),
        "rows: {rows:?}");
    let result = renamer::apply(&rows, |_, _, _| {});
    assert_eq!(result.done, 2, "errors: {:?}", result.errors);
    assert!(base.join("IMG_1.jpg").exists());
    assert!(base.join("IMG_2.jpg").exists());

    let undo = renamer::undo(&result.pairs, |_, _, _| {});
    assert_eq!(undo.done, 2, "errors: {:?}", undo.errors);
    assert!(base.join("photo 1.jpg").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hash_file_matches_memory() {
    let base = tmpdir("hash");
    let data: Vec<u8> = (0..300_000).map(|i| (i % 251) as u8).collect();
    let path = base.join("big.bin");
    fs::write(&path, &data).unwrap();
    assert_eq!(hash_file_blake3(&path).unwrap(), blake3_hex(&data));
    let _ = fs::remove_dir_all(&base);
}
