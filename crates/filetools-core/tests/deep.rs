//! Deep tests (v2 regression): bulk compare/dupe, rename matrix, similar
//! photo, undo, archives. Run: cargo test --test deep -- --nocapture
use filetools_core::{compare, dupe, renamer};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Once;

static INIT: Once = Once::new();
fn init_xdg() {
    INIT.call_once(|| {
        let base = std::env::temp_dir().join(format!("omafiletools-deep-xdg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("data")).unwrap();
        fs::create_dir_all(base.join("cache")).unwrap();
        std::env::set_var("XDG_DATA_HOME", base.join("data"));
        std::env::set_var("XDG_CACHE_HOME", base.join("cache"));
    });
}
fn tmpdir(name: &str) -> PathBuf {
    init_xdg();
    let dir = std::env::temp_dir().join(format!("omafiletools-deep-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn set_mtime(path: &Path, secs: i64, nanos: i64) {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let times = [
        libc::timespec { tv_sec: secs, tv_nsec: nanos },
        libc::timespec { tv_sec: secs, tv_nsec: nanos },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat {}", path.display());
}
fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(1);
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 32) as u8 }).collect()
}
fn cmp(l: &Path, r: &Path, crit: compare::Criterion) -> compare::CompareResult {
    compare::compare_folders(l, r, crit, &[], &AtomicBool::new(false), &|_, _, _| {}).unwrap()
}
fn status_map(res: &compare::CompareResult) -> HashMap<String, compare::Status> {
    res.entries.iter().map(|e| (e.rel.clone(), e.status)).collect()
}

// ------------------------------------------------------------ bulk compare
#[test]
fn bulk_compare_accuracy() {
    let base = tmpdir("bulkcmp");
    let (l, r) = (base.join("L"), base.join("R"));
    for d in 0..20 { fs::create_dir_all(l.join(format!("d{d}"))).unwrap(); fs::create_dir_all(r.join(format!("d{d}"))).unwrap(); }
    // 1200 same (mtime differs -> hash must confirm)
    for i in 0..1200 {
        let c = payload(i as u64 + 1, 300 + (i % 700));
        fs::write(l.join(format!("d{}/same{i}.bin", i % 20)), &c).unwrap();
        fs::write(r.join(format!("d{}/same{i}.bin", i % 20)), &c).unwrap();
        set_mtime(&l.join(format!("d{}/same{i}.bin", i % 20)), 1_600_000_000, 0);
        set_mtime(&r.join(format!("d{}/same{i}.bin", i % 20)), 1_600_100_000, 0);
    }
    // 600 different, same size, mtime differs
    for i in 0..600 {
        fs::write(l.join(format!("diff{i}.bin")), payload(10_000 + i as u64, 512)).unwrap();
        fs::write(r.join(format!("diff{i}.bin")), payload(20_000 + i as u64, 512)).unwrap();
        set_mtime(&l.join(format!("diff{i}.bin")), 1_600_000_000, 0);
        set_mtime(&r.join(format!("diff{i}.bin")), 1_600_100_000, 0);
    }
    // 400 different size
    for i in 0..400 {
        fs::write(l.join(format!("sz{i}.bin")), payload(30_000 + i as u64, 100)).unwrap();
        fs::write(r.join(format!("sz{i}.bin")), payload(30_000 + i as u64, 200)).unwrap();
    }
    // 300+300 only one side (unique sizes so no rename pairing)
    for i in 0..300 {
        fs::write(l.join(format!("lo{i}.bin")), payload(40_000 + i as u64, 1000 + i)).unwrap();
        fs::write(r.join(format!("ro{i}.bin")), payload(50_000 + i as u64, 5000 + i)).unwrap();
    }
    // 100 renamed pairs
    for i in 0..100 {
        let c = payload(60_000 + i as u64, 777);
        fs::write(l.join(format!("old{i}.bin")), &c).unwrap();
        fs::write(r.join(format!("new{i}.bin")), &c).unwrap();
    }
    // 50 case-only, same content
    for i in 0..50 {
        let c = payload(70_000 + i as u64, 333);
        fs::write(l.join(format!("Case{i}.bin")), &c).unwrap();
        fs::write(r.join(format!("case{i}.bin")), &c).unwrap();
    }
    // 100 permission-only difference
    for i in 0..100 {
        let c = payload(80_000 + i as u64, 128);
        fs::write(l.join(format!("perm{i}.bin")), &c).unwrap();
        fs::write(r.join(format!("perm{i}.bin")), &c).unwrap();
        fs::set_permissions(l.join(format!("perm{i}.bin")), fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(r.join(format!("perm{i}.bin")), fs::Permissions::from_mode(0o600)).unwrap();
        set_mtime(&l.join(format!("perm{i}.bin")), 1_600_000_000, 0);
        set_mtime(&r.join(format!("perm{i}.bin")), 1_600_100_000, 0);
    }
    let t = std::time::Instant::now();
    let res = cmp(&l, &r, compare::Criterion::Hash);
    println!("bulk compare: {:?} summary={:?}", t.elapsed(), res.summary);
    let m = status_map(&res);
    let count = |pred: &dyn Fn(&str) -> bool, st: compare::Status| {
        m.iter().filter(|(k, v)| pred(k) && **v == st).count()
    };
    assert_eq!(count(&|k| k.contains("/same"), compare::Status::Same), 1200);
    assert_eq!(count(&|k| k.starts_with("diff"), compare::Status::Different), 600);
    assert_eq!(count(&|k| k.starts_with("sz"), compare::Status::Different), 400);
    assert_eq!(count(&|k| k.starts_with("lo"), compare::Status::LeftOnly), 300);
    assert_eq!(count(&|k| k.starts_with("ro"), compare::Status::RightOnly), 300);
    assert_eq!(count(&|k| k.starts_with("old"), compare::Status::Renamed), 100);
    assert_eq!(count(&|k| k.starts_with("new"), compare::Status::Renamed), 100);
    assert_eq!(res.summary.case_only, 100, "50 pairs x2");
    assert_eq!(count(&|k| k.starts_with("perm"), compare::Status::Same), 100);
    let perm_notes = res.entries.iter().filter(|e| e.rel.starts_with("perm") && e.note.contains("권한")).count();
    assert_eq!(perm_notes, 100);
    assert_eq!(res.summary.errors.len(), 0, "{:?}", res.summary.errors);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hash_criterion_same_size_same_mtime_diff_content() {
    // cp -p / touch -r / archive extract preserve mtime: Hash criterion
    // must still see different content.
    let base = tmpdir("hashmtime");
    let (l, r) = (base.join("L"), base.join("R"));
    fs::create_dir_all(&l).unwrap(); fs::create_dir_all(&r).unwrap();
    for i in 0..20 {
        fs::write(l.join(format!("f{i}.bin")), payload(100 + i, 4096)).unwrap();
        fs::write(r.join(format!("f{i}.bin")), payload(200 + i, 4096)).unwrap();
        set_mtime(&l.join(format!("f{i}.bin")), 1_600_000_000, 123_456_789);
        set_mtime(&r.join(format!("f{i}.bin")), 1_600_000_000, 123_456_789);
    }
    // same content, same mtime -> Same
    fs::write(l.join("eq.bin"), payload(1, 4096)).unwrap();
    fs::write(r.join("eq.bin"), payload(1, 4096)).unwrap();
    set_mtime(&l.join("eq.bin"), 1_600_000_000, 0);
    set_mtime(&r.join("eq.bin"), 1_600_000_000, 0);
    let res = cmp(&l, &r, compare::Criterion::Hash);
    let m = status_map(&res);
    assert_eq!(m.values().filter(|s| **s == compare::Status::Different).count(), 20, "{m:?}");
    assert_eq!(m["eq.bin"], compare::Status::Same);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn hash_cache_not_stale_after_inplace_rewrite() {
    // Same size, same inode, mtime restored to the same second (nanos
    // differ) after content change: cached hash must not be served.
    let base = tmpdir("cachestale");
    let (l, r) = (base.join("L"), base.join("R"));
    fs::create_dir_all(&l).unwrap(); fs::create_dir_all(&r).unwrap();
    fs::write(l.join("f.bin"), payload(1, 8192)).unwrap();
    fs::write(r.join("f.bin"), payload(2, 8192)).unwrap();
    set_mtime(&l.join("f.bin"), 1_600_000_000, 111_000_000);
    set_mtime(&r.join("f.bin"), 1_600_200_000, 222_000_000);
    assert_eq!(status_map(&cmp(&l, &r, compare::Criterion::Hash))["f.bin"], compare::Status::Different);
    // Rewrite right in place to match left; restore mtime second.
    fs::write(r.join("f.bin"), payload(1, 8192)).unwrap();
    set_mtime(&r.join("f.bin"), 1_600_200_000, 999_000_000);
    assert_eq!(status_map(&cmp(&l, &r, compare::Criterion::Hash))["f.bin"], compare::Status::Same,
        "stale cache served");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn case_only_diff_content_is_not_case_only() {
    let base = tmpdir("casediff");
    let (l, r) = (base.join("L"), base.join("R"));
    fs::create_dir_all(&l).unwrap(); fs::create_dir_all(&r).unwrap();
    fs::write(l.join("Foo.bin"), payload(1, 500)).unwrap();
    fs::write(r.join("foo.bin"), payload(2, 500)).unwrap(); // same size, diff content
    fs::write(l.join("Bar.bin"), payload(3, 500)).unwrap();
    fs::write(r.join("bar.bin"), payload(3, 500)).unwrap(); // same content
    let res = cmp(&l, &r, compare::Criterion::Hash);
    let m = status_map(&res);
    println!("case map: {m:?}");
    assert_eq!(m["Bar.bin"], compare::Status::CaseOnly);
    assert_ne!(m["Foo.bin"], compare::Status::CaseOnly, "diff content must not be CaseOnly (sync would skip it)");
    let _ = fs::remove_dir_all(&base);
}

// ------------------------------------------------------------ dupe bulk
#[test]
fn bulk_dupe_accuracy() {
    let base = tmpdir("bulkdupe");
    for d in 0..10 { fs::create_dir_all(base.join(format!("d{d}"))).unwrap(); }
    // 200 groups x 3 copies, different names
    for g in 0..200 {
        let c = payload(1000 + g as u64, 600 + g);
        for k in 0..3 { fs::write(base.join(format!("d{}/g{g}_{k}.bin", (g + k) % 10)), &c).unwrap(); }
    }
    // 500 same-size different content
    for i in 0..500 { fs::write(base.join(format!("same-size{i}.bin")), payload(5000 + i as u64, 1024)).unwrap(); }
    // big files differing only outside sample regions (head/mid/tail 64KiB)
    let mut a = payload(42, 1024 * 1024);
    let mut b = a.clone(); b[200_000] ^= 0xFF; // between head sample and mid sample
    fs::write(base.join("big-a.bin"), &a).unwrap();
    fs::write(base.join("big-b.bin"), &b).unwrap();
    a[200_000] ^= 0xFF;
    fs::write(base.join("big-c.bin"), &a).unwrap(); // == b
    // 50 empty + 1 empty in subdir
    for i in 0..50 { fs::write(base.join(format!("empty{i}.bin")), b"").unwrap(); }
    // unique
    for i in 0..100 { fs::write(base.join(format!("uniq{i}.bin")), payload(9000 + i as u64, 3000 + i * 7)).unwrap(); }

    let opts = dupe::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let (entries, errors) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    assert!(errors.is_empty(), "{errors:?}");
    println!("dupe collected {}", entries.len());
    let t = std::time::Instant::now();
    let res = dupe::find_duplicates(entries.clone(), dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    println!("dupe hash: {:?} groups={} dup={} wasted={} empty={}", t.elapsed(), res.groups.len(), res.duplicate_files, res.wasted_bytes, res.empty_files.len());
    assert_eq!(res.groups.len(), 201, "200 groups + big-b/big-c");
    assert!(res.groups.iter().all(|g| g.files.len() == 3 || g.size == 1024 * 1024));
    assert_eq!(res.empty_files.len(), 50);
    // include_empty -> one empty group of 50
    let mut opts2 = opts.clone(); opts2.include_empty = true;
    let (e2, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts2, &cancel, &|_| {});
    let res2 = dupe::find_duplicates(e2, dupe::ScanMode::Hash, &opts2, &cancel, &|_| {});
    let empty_group = res2.groups.iter().find(|g| g.key == "empty").expect("empty group");
    assert_eq!(empty_group.files.len(), 50);
    // trash of empty group with expected map like the app builds (key="empty")
    let victim = empty_group.files[0].clone();
    let mut expected = HashMap::new();
    expected.insert(victim.path.clone(), (victim.size, victim.modified, "empty".to_string()));
    let op = dupe::trash_files(&[victim.path.clone()], &expected, &cancel, &|_| {});
    assert_eq!(op.done, 1, "empty trash failed: {:?}", op.failed);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dupe_name_and_similar_trash_expected() {
    // App builds expected=(size, modified, group.key). For name/similar
    // modes key is not a hash; trash must not fail hash verification.
    let base = tmpdir("dupetrashkey");
    fs::create_dir_all(base.join("a")).unwrap(); fs::create_dir_all(base.join("b")).unwrap();
    fs::write(base.join("a/same.txt"), b"one").unwrap();
    fs::write(base.join("b/same.txt"), b"two!!").unwrap();
    let opts = dupe::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    let res = dupe::find_duplicates(entries, dupe::ScanMode::Name, &opts, &cancel, &|_| {});
    assert_eq!(res.groups.len(), 1);
    let g = &res.groups[0];
    let victim = g.files[0].clone();
    let mut expected = HashMap::new();
    expected.insert(victim.path.clone(), (victim.size, victim.modified, g.key.clone()));
    let op = dupe::trash_files(&[victim.path.clone()], &expected, &cancel, &|_| {});
    assert_eq!(op.done, 1, "name-mode trash failed: {:?}", op.failed);
    let _ = fs::remove_dir_all(&base);
}

// ------------------------------------------------------------ renamer
fn entry(name: &str) -> renamer::Entry {
    renamer::Entry { path: format!("/nonexistent-deep/{name}"), name: name.into(),
        folder: "/nonexistent-deep".into(), modified: 1_700_000_000, size: 1234,
        width: Some(800), height: Some(600), camera: "Canon X".into(),
        title: "Song/One".into(), artist: "Artist".into(), album: "Album".into(),
        track: "3".into(), ..Default::default() }
}
fn names(entries: &[renamer::Entry], rules: &renamer::Rules) -> Vec<String> {
    renamer::preview(entries, rules).iter().map(|r| r.new_name.clone()).collect()
}

#[test]
fn rename_rules_matrix() {
    // regex capture: $1, ${name}, $$, $0
    let mut r = renamer::Rules::default();
    r.regex_find = true; r.find = r"^(?<pre>IMG)_(\d+)$".into(); r.replace = "$2-${pre}-$$-$0".into();
    assert_eq!(names(&[entry("IMG_42.jpg")], &r), ["42-IMG-$-IMG_42.jpg"]);
    // invalid regex -> error row, unchanged
    r.find = "(".into();
    let rows = renamer::preview(&[entry("a.jpg")], &r);
    assert!(!rows[0].error.is_empty() && !rows[0].changed || !rows[0].error.is_empty());
    // steps order + disabled
    let mut r = renamer::Rules::default();
    r.steps = vec![
        renamer::RuleStep { kind: "prefix".into(), prefix: "X_".into(), ..Default::default() },
        renamer::RuleStep { kind: "find_replace".into(), find: "X".into(), replace: "Y".into(), ..Default::default() },
        renamer::RuleStep { kind: "suffix".into(), suffix: "_Z".into(), enabled: false, ..Default::default() },
    ];
    assert_eq!(names(&[entry("a.txt")], &r), ["Y_a.txt"]);
    // template all vars
    let mut r = renamer::Rules::default();
    r.template = "{artist}-{track}-{title}-{width}x{height}-{size}-{camera}".into();
    assert_eq!(names(&[entry("a.mp3")], &r), ["Artist-3-Song_One-800x600-1234-Canon X.mp3"]);
    // template with {ext}: no double extension
    r.template = "{name}.{ext}".into();
    assert_eq!(names(&[entry("a.jpg")], &r), ["a.jpg"]);
    // template { ext } with spaces (expand trims key)
    r.template = "{name}.{ ext }".into();
    assert_eq!(names(&[entry("a.jpg")], &r), ["a.jpg"], "spaced ext double-appended");
    // unknown var stays visible
    r.template = "{bogus}_{name}".into();
    assert_eq!(names(&[entry("a.jpg")], &r), ["{bogus}_a.jpg"]);
    // counter in template, roman/alpha, per-ext restart
    let mut r = renamer::Rules::default();
    r.template = "{counter}_{name}".into(); r.number_style = "roman".into(); r.number_start = 4;
    assert_eq!(names(&[entry("a.jpg"), entry("b.jpg")], &r), ["IV_a.jpg", "V_b.jpg"]);
    r.number_style = "alpha".into(); r.number_start = 26;
    assert_eq!(names(&[entry("a.jpg"), entry("b.jpg")], &r), ["Z_a.jpg", "AA_b.jpg"]);
    // numbering per folder / per ext
    let mut r = renamer::Rules::default();
    r.numbering = true; r.number_per_ext = true; r.number_digits = 2;
    assert_eq!(names(&[entry("a.jpg"), entry("b.png"), entry("c.jpg")], &r),
        ["a_01.jpg", "b_01.png", "c_02.jpg"]);
    // negative start/step
    r.number_per_ext = false; r.number_start = 3; r.number_step = -1;
    assert_eq!(names(&[entry("a.jpg"), entry("b.jpg"), entry("c.jpg")], &r),
        ["a_03.jpg", "b_02.jpg", "c_01.jpg"]);
    // date prefix (UTC): 1700000000 = 2023-11-14 22:13:20 UTC
    let mut r = renamer::Rules::default();
    r.date = true; r.date_format = "%Y%m%d".into();
    assert_eq!(names(&[entry("a.jpg")], &r), ["20231114_a.jpg"]);
    // case title keeps separators?
    let mut r = renamer::Rules::default();
    r.case_mode = "title".into();
    println!("title: {:?}", names(&[entry("my_file-name test.jpg")], &r));
    // extension change, dir with dot, hidden, tar.gz
    let mut r = renamer::Rules::default();
    r.extension = "png".into();
    assert_eq!(names(&[entry("a.jpg")], &r), ["a.png"]);
    assert_eq!(names(&[entry("archive.tar.gz")], &renamer::Rules { prefix: "x_".into(), ..Default::default() }),
        ["x_archive.tar.gz"]);
    assert_eq!(names(&[entry(".bashrc")], &renamer::Rules { prefix: "x_".into(), ..Default::default() }),
        ["x_.bashrc"]);
    let mut d = entry("my.dir"); d.is_dir = true;
    assert_eq!(names(&[d], &renamer::Rules { prefix: "x_".into(), ..Default::default() }), ["x_my.dir"]);
    // cleanup + NFC hangul jamo
    let mut r = renamer::Rules::default();
    r.cleanup_spaces = true; r.cleanup_special = true; r.trim_name = true;
    assert_eq!(names(&[entry("  a   b#c!.txt")], &r), ["a bc.txt"]);
    let mut r = renamer::Rules::default(); r.unicode_nfc = true;
    let jamo = "\u{1100}\u{1161}\u{11A8}.txt"; // 각 -> 각
    assert_eq!(names(&[entry(jamo)], &r), ["각.txt"]);
    // invalid results flagged
    let rows = renamer::preview(&[entry("a.txt")], &renamer::Rules { find: "a".into(), replace: "".into(), ..Default::default() });
    assert!(!rows[0].error.is_empty(), "empty stem -> '.txt' row: {rows:?}");
    let long = format!("{}.txt", "x".repeat(300));
    let rows = renamer::preview(&[entry("a.txt")], &renamer::Rules { prefix: "x".repeat(300), ..Default::default() });
    assert!(!rows[0].error.is_empty());
    let _ = long;
}

#[test]
fn rename_conflicts() {
    let base = tmpdir("rnconflict");
    for n in ["a.txt", "b.txt", "c.txt", "taken.txt"] { fs::write(base.join(n), n).unwrap(); }
    let mk = |name: &str| renamer::Entry { path: base.join(name).to_string_lossy().into_owned(),
        name: name.into(), folder: base.to_string_lossy().into_owned(), ..Default::default() };
    // duplicate target
    let mut r = renamer::Rules::default(); r.template = "same".into();
    let rows = renamer::preview(&[mk("a.txt"), mk("b.txt")], &r);
    assert!(rows.iter().all(|x| x.conflict), "{rows:?}");
    // existing target not in batch
    let mut r = renamer::Rules::default(); r.find = "a".into(); r.replace = "taken".into();
    let rows = renamer::preview(&[mk("a.txt")], &r);
    assert!(rows[0].conflict);
    // chain a->b, b->c : no conflict, apply works
    let rows = {
        let mut r1 = renamer::Rules::default(); r1.template = "{name}x".into();
        renamer::preview(&[mk("a.txt"), mk("b.txt")], &r1)
    };
    assert!(rows.iter().all(|x| !x.conflict));
    // target freed only by a conflicted row: a->taken(conflict dup with b->taken), c->a
    // preview must flag c too because a will not actually move.
    let entries = vec![mk("a.txt"), mk("b.txt"), mk("c.txt")];
    let mut rows = renamer::preview(&entries, &renamer::Rules::default());
    rows[0].new_name = "taken.txt".into(); rows[0].new_path = base.join("taken.txt").to_string_lossy().into_owned(); rows[0].changed = true;
    rows[1].new_name = "taken.txt".into(); rows[1].new_path = base.join("taken.txt").to_string_lossy().into_owned(); rows[1].changed = true;
    rows[2].new_name = "a.txt".into(); rows[2].new_path = base.join("a.txt").to_string_lossy().into_owned(); rows[2].changed = true;
    // (preview already ran; simulate via rules instead below)
    drop(rows);
    // via template per-name not possible; use steps find/replace mapping a->taken, b->taken is same rule...
    // Instead verify apply() safety: conflicted rows excluded, c fails safely, no overwrite.
    let mut rows = renamer::preview(&entries, &renamer::Rules::default());
    for (i, nn) in ["taken.txt", "taken.txt", "a.txt"].iter().enumerate() {
        rows[i].new_name = nn.to_string();
        rows[i].new_path = base.join(nn).to_string_lossy().into_owned();
        rows[i].changed = true;
    }
    let res = renamer::apply(&rows, |_, _, _| {});
    println!("apply conflicted chain: done={} failed={} errors={:?}", res.done, res.failed, res.errors);
    assert_eq!(fs::read_to_string(base.join("a.txt")).unwrap(), "a.txt");
    assert_eq!(fs::read_to_string(base.join("taken.txt")).unwrap(), "taken.txt");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rename_apply_swap_chain_nested_undo() {
    let base = tmpdir("rnapply");
    fs::write(base.join("a.txt"), "A").unwrap();
    fs::write(base.join("b.txt"), "B").unwrap();
    fs::create_dir_all(base.join("dir")).unwrap();
    fs::write(base.join("dir/inner.txt"), "I").unwrap();
    let entries = renamer::collect(&[base.to_string_lossy().into_owned()], true);
    // swap a<->b via manual rows from preview of identity
    let files: Vec<_> = entries.iter().filter(|e| !e.is_dir && e.folder == base.to_string_lossy()).cloned().collect();
    let mut rows = renamer::preview(&files, &renamer::Rules::default());
    for row in rows.iter_mut() {
        let nn = if row.old_name == "a.txt" { "b.txt" } else { "a.txt" };
        row.new_name = nn.into(); row.new_path = base.join(nn).to_string_lossy().into_owned(); row.changed = true;
    }
    let res = renamer::apply(&rows, |_, _, _| {});
    assert_eq!(res.done, 2, "{:?}", res.errors);
    assert_eq!(fs::read_to_string(base.join("a.txt")).unwrap(), "B");
    assert_eq!(fs::read_to_string(base.join("b.txt")).unwrap(), "A");
    let undo = renamer::undo(&res.pairs, |_, _, _| {});
    assert_eq!(undo.done, 2, "{:?}", undo.errors);
    assert_eq!(fs::read_to_string(base.join("a.txt")).unwrap(), "A");
    // nested dir + child rename + undo
    let entries = renamer::collect(
        &[base.join("dir").to_string_lossy().into_owned(),
          base.join("a.txt").to_string_lossy().into_owned()], true);
    let rows = renamer::preview(&entries, &renamer::Rules { prefix: "x_".into(), ..Default::default() });
    let res = renamer::apply(&rows, |_, _, _| {});
    println!("nested apply done={} failed={} {:?}", res.done, res.failed, res.errors);
    assert!(base.join("x_dir/x_inner.txt").exists(), "{:?}", res.pairs);
    assert!(base.join("x_a.txt").exists());
    let undo = renamer::undo(&res.pairs, |_, _, _| {});
    assert_eq!(undo.failed, 0, "{:?}", undo.errors);
    assert!(base.join("dir/inner.txt").exists());
    assert!(base.join("a.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn undo_trash_pairs_must_not_move_unrelated_file() {
    // History pairs for trash are (original, "휴지통"). Feeding them to
    // renamer::undo (history undo button does) must not rename a file
    // literally named 휴지통 in cwd, and ideally restores from trash.
    let base = tmpdir("undotrash");
    let victim = base.join("victim.txt");
    fs::write(&victim, "data").unwrap();
    let cancel = AtomicBool::new(false);
    let op = dupe::trash_files(&[victim.to_string_lossy().into_owned()], &HashMap::new(), &cancel, &|_| {});
    assert_eq!(op.done, 1, "{:?}", op.failed);
    assert!(!victim.exists());
    // sentinel pair from old history must be refused, not renamed
    let sentinel = vec![(victim.to_string_lossy().into_owned(), "휴지통".to_string())];
    let refused = renamer::undo(&sentinel, |_, _, _| {});
    assert_eq!(refused.done, 0);
    assert_eq!(refused.failed, 1);
    // real pairs recorded in history point at the trash location
    let hist = filetools_core::common::read_history(50);
    let entry = hist.iter().find(|h| h.tool == "dupe" && h.action == "trash"
        && h.pairs.iter().any(|(a, _)| a == &victim.to_string_lossy()))
        .expect("trash history with pairs");
    println!("trash pairs: {:?}", entry.pairs);
    let undo = renamer::undo(&entry.pairs, |_, _, _| {});
    println!("trash undo: done={} failed={} {:?}", undo.done, undo.failed, undo.errors);
    assert!(victim.exists(), "delete undo did not restore the file");
    assert_eq!(fs::read_to_string(&victim).unwrap(), "data");
    let _ = fs::remove_dir_all(&base);
}

// ------------------------------------------------------------ similar photo
fn save_png(path: &Path, w: u32, h: u32, f: &dyn Fn(u32, u32) -> [u8; 3]) {
    let mut img = image::RgbImage::new(w, h);
    for y in 0..h { for x in 0..w { img.put_pixel(x, y, image::Rgb(f(x, y))); } }
    img.save(path).unwrap();
}
#[test]
fn similar_photo_detection() {
    let base = tmpdir("similar");
    // gradient scene
    let scene = |x: u32, y: u32| -> [u8; 3] {
        let v = ((x * 255 / 200) as i32 + ((y as i32 - 75).abs())) .clamp(0, 255) as u8;
        [v, (255 - v), 128]
    };
    save_png(&base.join("orig.png"), 200, 150, &scene);
    save_png(&base.join("small.png"), 100, 75, &|x, y| scene(x * 2, y * 2));
    save_png(&base.join("bright.png"), 200, 150, &|x, y| { let c = scene(x, y); [c[0].saturating_add(12), c[1].saturating_add(12), c[2].saturating_add(12)] });
    save_png(&base.join("noisy.png"), 200, 150, &|x, y| { let c = scene(x, y); let n = ((x * 31 + y * 17) % 9) as i16 - 4;
        [(c[0] as i16 + n).clamp(0, 255) as u8, (c[1] as i16 + n).clamp(0, 255) as u8, c[2]] });
    save_png(&base.join("inverted.png"), 200, 150, &|x, y| { let c = scene(x, y); [255 - c[0], 255 - c[1], 255 - c[2]] });
    save_png(&base.join("checker.png"), 200, 150, &|x, y| if (x / 10 + y / 10) % 2 == 0 { [0, 0, 0] } else { [255, 255, 255] });
    // solid colors: completely different photos
    save_png(&base.join("black.png"), 200, 150, &|_, _| [0, 0, 0]);
    save_png(&base.join("white.png"), 200, 150, &|_, _| [255, 255, 255]);
    save_png(&base.join("red.png"), 200, 150, &|_, _| [255, 0, 0]);
    save_png(&base.join("blue.png"), 200, 150, &|_, _| [0, 0, 255]);

    let mut opts = dupe::ScanOptions::default(); opts.similarity = 90;
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    let res = dupe::find_duplicates(entries, dupe::ScanMode::SimilarPhoto, &opts, &cancel, &|_| {});
    for g in &res.groups {
        println!("group sim={:?} files={:?}", g.similarity, g.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>());
    }
    let group_of = |name: &str| res.groups.iter().position(|g| g.files.iter().any(|f| f.name == name));
    assert_eq!(group_of("orig.png"), group_of("small.png"));
    assert_eq!(group_of("orig.png"), group_of("bright.png"));
    assert_eq!(group_of("orig.png"), group_of("noisy.png"));
    assert_ne!(group_of("orig.png"), group_of("inverted.png"));
    assert_ne!(group_of("orig.png"), group_of("checker.png"));
    // solid black vs white must not be "similar"
    assert!(group_of("black.png").is_none() || group_of("black.png") != group_of("white.png"),
        "black grouped with white");
    assert!(group_of("red.png").is_none() || group_of("red.png") != group_of("blue.png"),
        "red grouped with blue");
    let _ = fs::remove_dir_all(&base);
}

// ------------------------------------------------------------ archives
fn run(cmd: &str, args: &[&str], cwd: &Path) {
    let out = std::process::Command::new(cmd).args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}
#[test]
fn archive_compare_limits() {
    let base = tmpdir("archive");
    let src = base.join("src"); fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a.txt"), "hello").unwrap();
    fs::write(src.join("sub/b.txt"), "world!!").unwrap();
    fs::write(src.join("same-size.txt"), "AAAA").unwrap();
    run("zip", &["-q", "-r", "../one.zip", "."], &src);
    run("tar", &["-cf", "../one.tar", "."], &src);
    run("tar", &["-czf", "../one.tar.gz", "."], &src);
    // second set: b changed size, same-size diff content, extra file
    fs::write(src.join("sub/b.txt"), "world!! longer").unwrap();
    fs::write(src.join("same-size.txt"), "BBBB").unwrap();
    fs::write(src.join("extra.txt"), "x").unwrap();
    run("zip", &["-q", "-r", "../two.zip", "."], &src);
    run("tar", &["-cf", "../two.tar", "."], &src);

    for (a, b) in [("one.zip", "two.zip"), ("one.tar", "two.tar"), ("one.zip", "two.tar")] {
        let res = compare::archive_compare(&base.join(a), &base.join(b)).unwrap();
        println!("{a} vs {b}: note={} entries={:?}", res.note,
            res.entries.iter().map(|e| (e.name.clone(), e.status)).collect::<Vec<_>>());
        let m: HashMap<_, _> = res.entries.iter().map(|e| (e.name.as_str(), e.status)).collect();
        assert_eq!(m["a.txt"], compare::Status::Same);
        assert_eq!(m["sub/b.txt"], compare::Status::Different);
        assert_eq!(m["extra.txt"], compare::Status::RightOnly);
        // documented limit: same size diff content reads Same
        assert_eq!(m["same-size.txt"], compare::Status::Same);
    }
    // compressed tar: explicit error
    let err = compare::archive_compare(&base.join("one.tar.gz"), &base.join("one.tar")).unwrap_err();
    println!("tar.gz error: {err}");
    // zip comment containing EOCD signature must not break parsing
    let commented = base.join("commented.zip");
    fs::copy(base.join("one.zip"), &commented).unwrap();
    {
        // append comment via python zipfile
        let script = format!("import zipfile; z=zipfile.ZipFile(r'{}','a'); z.comment=b'PK\\x05\\x06'+b'\\x00'*30; z.close()", commented.display());
        run("python3", &["-c", &script], &base);
    }
    let res = compare::archive_compare(&commented, &base.join("one.zip"));
    println!("commented zip: {:?}", res.as_ref().map(|r| r.entries.len()));
    let res = res.expect("EOCD signature in comment broke parse");
    assert!(res.entries.iter().all(|e| e.status == compare::Status::Same),
        "comment EOCD signature misparsed: {:?}", res.entries);
    // duplicate names inside one zip
    let dup = base.join("dup.zip");
    let script = format!("import zipfile; z=zipfile.ZipFile(r'{}','w'); z.writestr('a.txt','12345'); z.writestr('a.txt','1234567'); z.close()", dup.display());
    run("python3", &["-c", &script], &base);
    let res = compare::archive_compare(&dup, &base.join("one.zip")).unwrap();
    println!("dup-name zip entries: {:?}", res.entries.iter().map(|e| (e.name.clone(), e.left_size, e.left_count, e.status)).collect::<Vec<_>>());
    let dup_entry = res.entries.iter().find(|e| e.name == "a.txt").unwrap();
    assert_eq!(dup_entry.left_count, 2);
    assert_eq!(dup_entry.status, compare::Status::Different);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn archive_zip64_many_entries() {
    let base = tmpdir("zip64");
    // >65535 entries forces ZIP64 EOCD in python zipfile
    let script = format!(
        "import zipfile\nz=zipfile.ZipFile(r'{}/many.zip','w')\nfor i in range(70000): z.writestr(f'f{{i:05d}}.txt','x')\nz.close()\nz=zipfile.ZipFile(r'{}/many2.zip','w')\nfor i in range(70000): z.writestr(f'f{{i:05d}}.txt','x' if i else 'yy')\nz.close()\n",
        base.display(), base.display());
    run("python3", &["-c", &script], &base);
    let res = compare::archive_compare(&base.join("many.zip"), &base.join("many2.zip"));
    match &res {
        Ok(r) => {
            println!("zip64 entries={}", r.entries.len());
            assert_eq!(r.entries.len(), 70000);
            assert_eq!(r.entries.iter().filter(|e| e.status == compare::Status::Different).count(), 1);
        }
        Err(e) => panic!("ZIP64 archive rejected: {e}"),
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn collect_hardlink_hidden_protected() {
    let base = tmpdir("collectmisc");
    fs::create_dir_all(base.join("prot")).unwrap();
    fs::write(base.join("prot/keep.bin"), payload(1, 100)).unwrap();
    fs::write(base.join("copy.bin"), payload(1, 100)).unwrap();
    fs::hard_link(base.join("copy.bin"), base.join("hard.bin")).unwrap();
    fs::write(base.join(".hidden.bin"), payload(1, 100)).unwrap();
    let mut opts = dupe::ScanOptions::default();
    opts.protected_folders = vec![base.join("prot").to_string_lossy().into_owned()];
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    println!("collected: {:?}", entries.iter().map(|e| (e.name.clone(), e.protected)).collect::<Vec<_>>());
    assert_eq!(entries.len(), 2, "hardlink dedup + hidden excluded");
    let res = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    assert_eq!(res.groups.len(), 1);
    let sel = dupe::auto_select(&res.groups, dupe::KeepRule::Oldest, &opts);
    assert_eq!(sel.len(), 1);
    assert!(!sel[0].contains("prot"), "protected selected: {sel:?}");
    let _ = fs::remove_dir_all(&base);
}

