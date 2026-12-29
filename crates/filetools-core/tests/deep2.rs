//! Deep probes round 2.
use filetools_core::{compare, dupe, renamer};
use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Once;

static INIT: Once = Once::new();
fn tmpdir(name: &str) -> PathBuf {
    INIT.call_once(|| {
        let base = std::env::temp_dir().join(format!("omafiletools-deep2-xdg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("data")).unwrap();
        fs::create_dir_all(base.join("cache")).unwrap();
        std::env::set_var("XDG_DATA_HOME", base.join("data"));
        std::env::set_var("XDG_CACHE_HOME", base.join("cache"));
    });
    let dir = std::env::temp_dir().join(format!("omafiletools-deep2-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}
fn set_mtime(path: &Path, secs: i64, nanos: i64) {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let times = [libc::timespec { tv_sec: secs, tv_nsec: nanos }; 2];
    assert_eq!(unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), 0) }, 0);
}
fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(1);
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 32) as u8 }).collect()
}
fn cmp(l: &Path, r: &Path, crit: compare::Criterion) -> compare::CompareResult {
    compare::compare_folders(l, r, crit, &[], &AtomicBool::new(false), &|_, _, _| {}).unwrap()
}

#[test]
fn cache_stale_sample_equal_compare_and_dupe() {
    // 1MiB files differing outside sample windows: sample equal -> full
    // hash computed and cached. Then rewrite in place to match, restore
    // mtime to same second (nanos differ). Stale cache => wrong answer.
    let base = tmpdir("cachestale2");
    let (l, r) = (base.join("L"), base.join("R"));
    fs::create_dir_all(&l).unwrap(); fs::create_dir_all(&r).unwrap();
    let a = payload(7, 1024 * 1024);
    let mut b = a.clone(); b[200_000] ^= 0xFF;
    fs::write(l.join("f.bin"), &a).unwrap();
    fs::write(r.join("f.bin"), &b).unwrap();
    set_mtime(&l.join("f.bin"), 1_600_000_000, 111_000_000);
    set_mtime(&r.join("f.bin"), 1_600_200_000, 222_000_000);
    let res = cmp(&l, &r, compare::Criterion::Hash);
    assert_eq!(res.entries[0].status, compare::Status::Different);
    fs::write(r.join("f.bin"), &a).unwrap();
    set_mtime(&r.join("f.bin"), 1_600_200_000, 999_000_000);
    let res = cmp(&l, &r, compare::Criterion::Hash);
    println!("after rewrite compare: {:?}", res.entries[0].status);
    assert_eq!(res.entries[0].status, compare::Status::Same, "stale hash cache (compare)");

    // dupe: two copies cached, then one rewritten in place (same size,
    // mtime second restored) -> must drop out of the group.
    let d = base.join("D"); fs::create_dir_all(&d).unwrap();
    fs::write(d.join("x.bin"), &a).unwrap();
    fs::write(d.join("y.bin"), &a).unwrap();
    set_mtime(&d.join("x.bin"), 1_600_000_000, 111_000_000);
    set_mtime(&d.join("y.bin"), 1_600_000_000, 222_000_000);
    let opts = dupe::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let scan = |d: &Path| {
        let (e, _) = dupe::collect(&[d.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
        dupe::find_duplicates(e, dupe::ScanMode::Hash, &opts, &cancel, &|_| {})
    };
    assert_eq!(scan(&d).groups.len(), 1);
    fs::write(d.join("y.bin"), &b).unwrap();
    set_mtime(&d.join("y.bin"), 1_600_000_000, 999_000_000);
    let res = scan(&d);
    println!("after rewrite dupe groups={}", res.groups.len());
    assert_eq!(res.groups.len(), 0, "stale hash cache (dupe) groups different files");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn compare_symlink_nonutf8_dirfile() {
    let base = tmpdir("cmplink");
    let (l, r) = (base.join("L"), base.join("R"));
    fs::create_dir_all(&l).unwrap(); fs::create_dir_all(&r).unwrap();
    fs::write(l.join("real.txt"), "content").unwrap();
    std::os::unix::fs::symlink("real.txt", l.join("link.txt")).unwrap();
    fs::write(r.join("real.txt"), "content").unwrap();
    fs::write(r.join("link.txt"), "content").unwrap();
    std::os::unix::fs::symlink("nope", l.join("broken.txt")).unwrap();
    std::os::unix::fs::symlink("nope", r.join("broken.txt")).unwrap();
    fs::create_dir_all(l.join("thing")).unwrap();
    fs::write(r.join("thing"), "file").unwrap();
    // non-UTF8 names, same bytes both sides + one differing pair
    let bad = std::ffi::OsStr::from_bytes(b"bad-\xff.txt");
    fs::write(l.join(bad), "same").unwrap();
    fs::write(r.join(bad), "same").unwrap();
    let bad2 = std::ffi::OsStr::from_bytes(b"bad-\xfe.txt");
    fs::write(l.join(bad2), "left!").unwrap();
    fs::write(r.join(bad2), "right").unwrap();
    set_mtime(&l.join(bad), 1_600_000_000, 0); set_mtime(&r.join(bad), 1_600_100_000, 0);
    set_mtime(&l.join(bad2), 1_600_000_000, 0); set_mtime(&r.join(bad2), 1_600_100_000, 0);
    let res = cmp(&l, &r, compare::Criterion::Hash);
    for e in &res.entries { println!("{:?} {:?} note={:?}", e.rel, e.status, e.note); }
    let m: HashMap<_, _> = res.entries.iter().map(|e| (e.rel.clone(), e.status)).collect();
    assert_eq!(m["real.txt"], compare::Status::Same);
    assert_eq!(m["thing"], compare::Status::Different);
    // two distinct non-UTF8 files must remain two entries, hashed
    // against their own counterparts (same -> Same, diff -> Different)
    let bad: Vec<_> = res.entries.iter().filter(|e| e.rel.starts_with("bad-")).collect();
    assert_eq!(bad.len(), 2);
    assert_eq!(bad.iter().filter(|e| e.status == compare::Status::Same).count(), 1, "{bad:?}");
    assert_eq!(bad.iter().filter(|e| e.status == compare::Status::Different).count(), 1);
    assert_eq!(m["broken.txt"], compare::Status::Same, "identical broken links");
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rename_title_and_misc() {
    let entry = |name: &str| renamer::Entry { path: format!("/nonexistent-deep/{name}"),
        name: name.into(), folder: "/nonexistent-deep".into(), modified: 1_700_000_000,
        ..Default::default() };
    let names = |e: &[renamer::Entry], r: &renamer::Rules| {
        renamer::preview(e, r).iter().map(|x| x.new_name.clone()).collect::<Vec<_>>()
    };
    let mut r = renamer::Rules::default(); r.case_mode = "title".into();
    println!("title: {:?}", names(&[entry("my_file-name test.jpg")], &r));
    assert_eq!(names(&[entry("my_file-name test.jpg")], &r), ["My_File-Name Test.jpg"],
        "title case destroyed separators");
    // template ext in middle
    let mut r = renamer::Rules::default(); r.template = "{ext}_{name}".into();
    println!("ext-middle: {:?}", names(&[entry("a.jpg")], &r));
    // bulk preview/apply/undo 5000
    let base = tmpdir("rnbulk");
    for i in 0..5000 { fs::write(base.join(format!("f{i:04}.txt")), format!("{i}")).unwrap(); }
    let entries = renamer::collect(&[base.to_string_lossy().into_owned()], false);
    let files: Vec<_> = entries.into_iter().filter(|e| !e.is_dir).collect();
    assert_eq!(files.len(), 5000);
    let mut r = renamer::Rules::default();
    r.number_digits = 5; r.template = "IMG_{counter}".into();
    let t = std::time::Instant::now();
    let rows = renamer::preview(&files, &r);
    println!("preview 5000: {:?}", t.elapsed());
    assert!(rows.iter().all(|x| !x.conflict && x.error.is_empty()));
    let t = std::time::Instant::now();
    let res = renamer::apply(&rows, |_, _, _| {});
    println!("apply 5000: {:?} done={}", t.elapsed(), res.done);
    assert_eq!(res.done, 5000);
    assert!(base.join("IMG_00001.txt").exists() && base.join("IMG_05000.txt").exists());
    let undo = renamer::undo(&res.pairs, |_, _, _| {});
    assert_eq!(undo.done, 5000, "{:?}", &undo.errors[..undo.errors.len().min(3)]);
    assert!(base.join("f0000.txt").exists());
    // undo again: must fail cleanly, not overwrite
    let undo2 = renamer::undo(&res.pairs, |_, _, _| {});
    println!("second undo done={} failed={}", undo2.done, undo2.failed);
    assert_eq!(undo2.done, 0);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dupe_keep_rules_and_move_undo() {
    let base = tmpdir("keepmove");
    fs::create_dir_all(base.join("a")).unwrap(); fs::create_dir_all(base.join("b")).unwrap();
    fs::write(base.join("a/photo (1).jpg"), payload(1, 100)).unwrap();
    fs::write(base.join("b/photo.jpg"), payload(1, 100)).unwrap();
    set_mtime(&base.join("a/photo (1).jpg"), 1_600_000_000, 0);
    set_mtime(&base.join("b/photo.jpg"), 1_600_100_000, 0);
    let opts = dupe::ScanOptions::default();
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
    let res = dupe::find_duplicates(entries, dupe::ScanMode::Hash, &opts, &cancel, &|_| {});
    assert_eq!(res.groups.len(), 1);
    let g = &res.groups[0];
    for (rule, want_suffix) in [
        (dupe::KeepRule::Oldest, "photo (1).jpg"),
        (dupe::KeepRule::Newest, "b/photo.jpg"),
        (dupe::KeepRule::OriginalName, "b/photo.jpg"),
        (dupe::KeepRule::ShortestPath, "b/photo.jpg"),
    ] {
        let keep = &g.files[dupe::keep_index(&g.files, rule, &opts)];
        println!("{rule:?} keeps {}", keep.path);
        assert!(keep.path.ends_with(want_suffix), "{rule:?} kept {}", keep.path);
    }
    // move + undo via history pairs shape (src, dest)
    let dest = base.join("moved");
    let victim = g.files[0].path.clone();
    let op = dupe::move_files(&[victim.clone()], &dest.to_string_lossy(), &cancel, &|_| {});
    assert_eq!(op.done, 1, "{:?}", op.failed);
    let moved = dest.join(Path::new(&victim).file_name().unwrap());
    assert!(moved.exists() && !Path::new(&victim).exists());
    let pairs = vec![(victim.clone(), moved.to_string_lossy().into_owned())];
    let undo = renamer::undo(&pairs, |_, _, _| {});
    assert_eq!(undo.done, 1, "{:?}", undo.errors);
    assert!(Path::new(&victim).exists());
    // move collision numbering
    fs::write(dest.join("photo.jpg"), "existing").unwrap();
    let op = dupe::move_files(&[base.join("b/photo.jpg").to_string_lossy().into_owned()],
        &dest.to_string_lossy(), &cancel, &|_| {});
    assert_eq!(op.done, 1);
    assert!(dest.join("photo (2).jpg").exists());
    assert_eq!(fs::read_to_string(dest.join("photo.jpg")).unwrap(), "existing");
    let _ = fs::remove_dir_all(&base);
}

fn run(cmd: &str, args: &[&str], cwd: &Path) {
    let out = std::process::Command::new(cmd).args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "{cmd} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn archive_tar_longname_zip64_entry_truncated() {
    let base = tmpdir("arch2");
    let src = base.join("src");
    let long_dir = src.join("a".repeat(60)).join("b".repeat(60));
    fs::create_dir_all(&long_dir).unwrap();
    fs::write(long_dir.join("deep.txt"), "deep").unwrap();
    fs::write(src.join("x.txt"), "x").unwrap();
    run("tar", &["--format=gnu", "-cf", "../gnu.tar", "."], &src);
    run("tar", &["--format=pax", "-cf", "../pax.tar", "."], &src);
    run("tar", &["--format=ustar", "-cf", "../ustar.tar", "."], &src);
    for f in ["gnu.tar", "pax.tar", "ustar.tar"] {
        let res = compare::archive_compare(&base.join(f), &base.join("gnu.tar")).unwrap();
        println!("{f}: {:?}", res.entries.iter().map(|e| (e.name.clone(), e.status)).collect::<Vec<_>>());
        assert!(res.entries.iter().any(|e| e.name.ends_with("deep.txt") && e.status == compare::Status::Same), "{f}");
    }
    // per-entry ZIP64 extra (force_zip64) with normal EOCD
    let script = format!(
        "import zipfile\nz=zipfile.ZipFile(r'{}/z64e.zip','w')\nwith z.open('big.bin','w',force_zip64=True) as f: f.write(b'x'*100)\nz.writestr('a.txt','hi')\nz.close()\n", base.display());
    run("python3", &["-c", &script], &base);
    let script2 = format!(
        "import zipfile\nz=zipfile.ZipFile(r'{}/z64e2.zip','w')\nz.writestr('big.bin',b'x'*100)\nz.writestr('a.txt','hi!')\nz.close()\n", base.display());
    run("python3", &["-c", &script2], &base);
    let res = compare::archive_compare(&base.join("z64e.zip"), &base.join("z64e2.zip")).unwrap();
    println!("zip64-entry: {:?}", res.entries.iter().map(|e| (e.name.clone(), e.left_size, e.status)).collect::<Vec<_>>());
    assert!(res.entries.iter().any(|e| e.name == "big.bin" && e.status == compare::Status::Same));
    // truncated zip / tar must error, not silently partial-compare
    let full = fs::read(base.join("z64e2.zip")).unwrap();
    fs::write(base.join("trunc.zip"), &full[..full.len() - 30]).unwrap();
    println!("trunc zip: {:?}", compare::archive_compare(&base.join("trunc.zip"), &base.join("z64e2.zip")).map(|r| r.entries.len()));
    let tar_full = fs::read(base.join("gnu.tar")).unwrap();
    fs::write(base.join("trunc.tar"), &tar_full[..700]).unwrap();
    let trunc = compare::archive_compare(&base.join("trunc.tar"), &base.join("gnu.tar"));
    println!("trunc tar: {:?}", trunc.as_ref().map(|r| r.entries.len()));
    assert!(trunc.is_err(), "truncated tar silently partial-compared");
    // xz/bz2/zst errors explicit
    run("tar", &["-cJf", "../one.tar.xz", "."], &src);
    println!("tar.xz: {:?}", compare::archive_compare(&base.join("one.tar.xz"), &base.join("gnu.tar")).err());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn similar_thresholds_and_formats() {
    let base = tmpdir("sim2");
    let scene = |x: u32, y: u32| -> [u8; 3] {
        let v = ((x * 255 / 200) as i32 + ((y as i32 - 75).abs())).clamp(0, 255) as u8;
        [v, 255 - v, 128]
    };
    let mut img = image::RgbImage::new(200, 150);
    for y in 0..150 { for x in 0..200 { img.put_pixel(x, y, image::Rgb(scene(x, y))); } }
    img.save(base.join("a.png")).unwrap();
    img.save(base.join("a.bmp")).unwrap();
    // rotated 90
    let rot = image::imageops::rotate90(&img);
    rot.save(base.join("rot.png")).unwrap();
    // cropped 10% then same canvas size via resize back
    let cropped = image::imageops::crop_imm(&img, 10, 8, 180, 134).to_image();
    image::imageops::resize(&cropped, 200, 150, image::imageops::FilterType::Triangle)
        .save(base.join("crop.png")).unwrap();
    for sim in [100u32, 90, 80] {
        let mut opts = dupe::ScanOptions::default(); opts.similarity = sim;
        let cancel = AtomicBool::new(false);
        let (entries, _) = dupe::collect(&[base.to_string_lossy().into_owned()], &opts, &cancel, &|_| {});
        let res = dupe::find_duplicates(entries, dupe::ScanMode::SimilarPhoto, &opts, &cancel, &|_| {});
        println!("sim={sim}: {:?}", res.groups.iter()
            .map(|g| (g.similarity, g.files.iter().map(|f| f.name.clone()).collect::<Vec<_>>()))
            .collect::<Vec<_>>());
        if sim == 90 {
            let grp = |n: &str| res.groups.iter().position(|g| g.files.iter().any(|f| f.name == n));
            assert_eq!(grp("a.png"), grp("a.bmp"), "same pixels diff format");
            assert_eq!(grp("a.png"), grp("crop.png"), "slight crop");
        }
    }
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rename_undo_nested_root_and_subfolders() {
    // Real-file probe: renaming a folder tree (root + subfolders +
    // children) applied fine but undo lost the children of renamed
    // subfolders (prefix was rewritten only once).
    let base = tmpdir("rnundo");
    let root = base.join("tree");
    for sub in ["2024", "2025", "옛폴더"] {
        fs::create_dir_all(root.join(sub)).unwrap();
        fs::write(root.join(sub).join("report.txt"), format!("{sub} 내용")).unwrap();
    }
    fs::write(root.join("top.txt"), "top").unwrap();
    let entries = renamer::collect(&[root.to_string_lossy().into_owned()], true);
    let mut rules = renamer::Rules::default();
    rules.prefix = "2026-".into();
    let rows = renamer::preview(&entries, &rules);
    let applied = renamer::apply(&rows, |_, _, _| {});
    assert_eq!(applied.failed, 0, "{:?}", applied.errors);
    assert!(base.join("2026-tree/2026-2024/2026-report.txt").exists());
    let undone = renamer::undo(&applied.pairs, |_, _, _| {});
    assert_eq!(undone.failed, 0, "{:?}", undone.errors);
    assert_eq!(undone.done, applied.done);
    for sub in ["2024", "2025", "옛폴더"] {
        assert_eq!(
            fs::read_to_string(root.join(sub).join("report.txt")).unwrap(),
            format!("{sub} 내용")
        );
    }
    assert!(root.join("top.txt").exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn similar_photo_exif_orientation_and_alpha() {
    // Phone photo: pixels sideways + EXIF Orientation=8 must group with
    // the baked (gallery-export) version. Transparent logo must group
    // with its on-white version.
    let base = tmpdir("exifsim");
    let mut img = image::RgbImage::new(240, 160);
    for y in 0..160 {
        for x in 0..240 {
            let v = ((x * 255 / 240) as i32 + ((y as i32 - 80).abs())).clamp(0, 255) as u8;
            img.put_pixel(x, y, image::Rgb([v, 255 - v, (x + y) as u8]));
        }
    }
    img.save(base.join("baked.jpg")).unwrap();
    // sideways pixels (rotate90 CW) + Orientation=8 (display = rotate CCW)
    let sideways = image::imageops::rotate90(&img);
    let mut jpeg: Vec<u8> = Vec::new();
    image::DynamicImage::ImageRgb8(sideways)
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    // Insert APP1 Exif segment right after SOI: little-endian TIFF,
    // IFD0 with one Orientation(0x0112) SHORT entry = 8.
    let mut tiff: Vec<u8> = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&8u16.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    let mut app1: Vec<u8> = Vec::new();
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut with_exif: Vec<u8> = Vec::new();
    with_exif.extend_from_slice(&jpeg[..2]);
    with_exif.extend_from_slice(&[0xFF, 0xE1]);
    with_exif.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    with_exif.extend_from_slice(&app1);
    with_exif.extend_from_slice(&jpeg[2..]);
    fs::write(base.join("phone.jpg"), &with_exif).unwrap();
    // transparent logo vs on-white
    let mut logo = image::RgbaImage::new(200, 120);
    for y in 0..120 {
        for x in 0..200 {
            let inside = (30..170).contains(&x) && (25..95).contains(&y);
            logo.put_pixel(
                x,
                y,
                if inside {
                    image::Rgba([200, 40, 40, 255])
                } else {
                    image::Rgba([0, 0, 0, 0])
                },
            );
        }
    }
    logo.save(base.join("logo-alpha.png")).unwrap();
    let mut white = image::RgbImage::from_pixel(200, 120, image::Rgb([255, 255, 255]));
    for y in 25..95 {
        for x in 30..170 {
            white.put_pixel(x, y, image::Rgb([200, 40, 40]));
        }
    }
    white.save(base.join("logo-white.jpg")).unwrap();

    let mut opts = dupe::ScanOptions::default();
    opts.similarity = 90;
    let cancel = AtomicBool::new(false);
    let (entries, _) = dupe::collect(
        &[base.to_string_lossy().into_owned()],
        &opts,
        &cancel,
        &|_| {},
    );
    let res = dupe::find_duplicates(entries, dupe::ScanMode::SimilarPhoto, &opts, &cancel, &|_| {});
    let grp = |n: &str| {
        res.groups
            .iter()
            .position(|g| g.files.iter().any(|f| f.name == n))
    };
    assert!(grp("baked.jpg").is_some(), "groups: {:?}", res.groups.len());
    assert_eq!(grp("baked.jpg"), grp("phone.jpg"), "EXIF orientation");
    assert_eq!(grp("logo-alpha.png"), grp("logo-white.jpg"), "alpha flatten");
    // image compare also honours orientation
    let ic = compare::image_compare(&base.join("baked.jpg"), &base.join("phone.jpg"));
    assert_eq!((ic.left_w, ic.left_h), (ic.right_w, ic.right_h), "{}", ic.note);
    assert!(ic.pixel_diff_ratio.unwrap_or(1.0) < 0.2, "{:?}", ic.pixel_diff_ratio);
    let _ = fs::remove_dir_all(&base);
}
