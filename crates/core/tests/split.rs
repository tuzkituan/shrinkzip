use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use shrinkzip_core::{Outcome, archive, extract, inspect};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

fn noise(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 16) as u8
        })
        .collect()
}

fn sample() -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = (0..6)
        .map(|i| (format!("data/f{i}.bin"), noise(700_000 + i * 90_000, i as u32)))
        .collect();
    v.push(("notes.txt".into(), b"line\n".repeat(50_000)));
    v.push(("empty".into(), Vec::new()));
    v
}

fn write_tree(dir: &Path, files: &[(String, Vec<u8>)]) {
    for (name, data) in files {
        let p = dir.join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }
}

fn check(out: &Path, files: &[(String, Vec<u8>)]) {
    for (name, data) in files {
        assert_eq!(&fs::read(out.join(name)).unwrap(), data, "{name} differs");
    }
}

/// `name.zip.001` … made by cutting a zip into `n` pieces.
fn joined(dir: &Path, files: &[(String, Vec<u8>)], n: usize) -> Vec<PathBuf> {
    let mut w = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (i, (name, data)) in files.iter().enumerate() {
        let m = if i % 2 == 0 {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        w.start_file(name.as_str(), SimpleFileOptions::default().compression_method(m))
            .unwrap();
        w.write_all(data).unwrap();
    }
    let bytes = w.finish().unwrap().into_inner();
    let size = bytes.len().div_ceil(n);
    bytes
        .chunks(size)
        .enumerate()
        .map(|(i, c)| {
            let p = dir.join(format!("pack.zip.{:03}", i + 1));
            File::create(&p).unwrap().write_all(c).unwrap();
            p
        })
        .collect()
}

fn existing(paths: &[PathBuf]) -> usize {
    paths.iter().filter(|p| p.exists()).count()
}

#[test]
fn joined_parts_are_used_up_one_by_one() {
    let tmp = tempfile::tempdir().unwrap();
    let files = sample();
    let paths = joined(tmp.path(), &files, 4);
    let original: u64 = paths.iter().map(|p| fs::metadata(p).unwrap().len()).sum();

    // Any part finds the rest.
    let plan = inspect(&paths[2], None, true).unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.zip, tmp.path().join("pack.zip"));
    assert_eq!(plan.parts, paths);
    assert_eq!(plan.zip_len, original);
    assert_eq!(plan.out, tmp.path().join("pack"));

    let (mut fewest, mut peak) = (paths.len(), 0);
    let out = plan.out.clone();
    let r = extract(&plan, None, &AtomicBool::new(false), |p| {
        if p.done_files < p.files {
            fewest = fewest.min(existing(&paths));
        }
        let parts: u64 = paths.iter().filter_map(|x| fs::metadata(x).ok()).map(|m| m.len()).sum();
        let used: u64 = files
            .iter()
            .filter_map(|(n, _)| fs::metadata(out.join(n)).ok())
            .map(|m| m.len())
            .sum();
        peak = peak.max(parts + used);
    })
    .unwrap();
    assert_eq!(r, Outcome::Done);
    assert!(
        fewest < paths.len(),
        "parts should be deleted while files are still coming out"
    );
    assert_eq!(existing(&paths), 0);
    assert!(!archive::sidecar_path(&plan.zip).exists());
    check(&out, &files);
    assert!(
        peak <= original + plan.largest,
        "peak {peak} > {original} + {}",
        plan.largest
    );
}

#[test]
fn joined_parts_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let files = sample();
    let paths = joined(tmp.path(), &files, 3);
    let plan = inspect(&paths[0], None, true).unwrap();
    let cancel = AtomicBool::new(false);
    let r = extract(&plan, None, &cancel, |p| {
        if p.done_files >= 4 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(r, Outcome::Cancelled);
    assert!(existing(&paths) < 3);

    // Reopened by its name, which is no file on disk.
    let plan = inspect(&tmp.path().join("pack.zip"), None, true).unwrap();
    assert!(plan.resuming);
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(
        extract(&plan, None, &AtomicBool::new(false), |_| {}).unwrap(),
        Outcome::Done
    );
    assert_eq!(existing(&paths), 0);
    check(&plan.out, &files);
}

/// Info-ZIP's split archives: `name.z01` … `name.zip`. Skipped without the `zip` command.
fn spanned(extra: &[&str]) {
    if Command::new("zip").arg("-v").output().is_err() {
        eprintln!("zip not installed; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let files = sample();
    let src = tmp.path().join("src");
    write_tree(&src, &files);
    let st = Command::new("zip")
        .current_dir(&src)
        .args(["-q", "-r", "-s", "1m"])
        .args(extra)
        .arg("../split.zip")
        .arg(".")
        .status()
        .unwrap();
    assert!(st.success());
    let paths: Vec<PathBuf> = {
        let mut v: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("split."))
            .collect();
        v.sort_by_key(|p| p.extension().unwrap() == "zip");
        v
    };
    assert!(paths.len() >= 3, "{paths:?}");

    let plan = inspect(&paths[1], Some(&tmp.path().join("out")), true).unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.parts.len(), paths.len());
    assert_eq!(plan.files, files.len());
    let cancel = AtomicBool::new(false);
    let r = extract(&plan, None, &cancel, |p| {
        if p.done_files >= 3 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(r, Outcome::Cancelled);
    assert!(!tmp.path().join("split.zip").exists(), "the last part goes first");

    let plan = inspect(&paths[0], None, true).unwrap();
    assert!(plan.resuming);
    assert_eq!(
        extract(&plan, None, &AtomicBool::new(false), |_| {}).unwrap(),
        Outcome::Done
    );
    assert_eq!(existing(&paths), 0);
    check(&tmp.path().join("out"), &files);
}

#[test]
fn spanned_parts() {
    spanned(&[]);
}

#[test]
fn spanned_zip64_parts() {
    // -fz writes zip64 fields, so their offsets get rewritten too.
    spanned(&["-fz"]);
}
