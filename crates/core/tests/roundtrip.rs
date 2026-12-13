use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use shrinkzip_core::{Outcome, archive, extract, inspect};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

/// (name, contents); a trailing `/` makes a folder.
fn sample() -> Vec<(&'static str, Vec<u8>)> {
    let noise = |n: usize, seed: u32| {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 16) as u8
            })
            .collect::<Vec<u8>>()
    };
    vec![
        ("docs/", vec![]),
        ("docs/readme.txt", b"hello\n".repeat(1000)),
        ("docs/empty.txt", vec![]),
        ("empty-dir/", vec![]),
        ("media/big1.bin", noise(5 << 20, 1)),
        ("media/big2.bin", noise(3 << 20, 2)),
        ("media/deep/nested/tiny.bin", noise(17, 3)),
        ("tiếng việt/ảnh.txt", "xin chào".as_bytes().to_vec()),
        ("zeros.bin", vec![0; 4 << 20]),
    ]
}

fn make_zip(dir: &Path, entries: &[(&str, Vec<u8>)]) -> PathBuf {
    let path = dir.join("test.zip");
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    for (i, (name, data)) in entries.iter().enumerate() {
        if let Some(d) = name.strip_suffix('/') {
            w.add_directory(d, SimpleFileOptions::default()).unwrap();
            continue;
        }
        let method = if i % 2 == 0 {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let opts = SimpleFileOptions::default()
            .compression_method(method)
            .unix_permissions(0o640)
            .large_file(true);
        w.start_file(*name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    w.add_symlink("link-to-readme", "docs/readme.txt", SimpleFileOptions::default())
        .unwrap();
    w.finish().unwrap();
    path
}

fn check_tree(out: &Path, entries: &[(&str, Vec<u8>)]) {
    for (name, data) in entries {
        let p = out.join(name);
        if name.ends_with('/') {
            assert!(p.is_dir(), "{name} missing");
        } else {
            assert_eq!(&fs::read(&p).unwrap(), data, "{name} differs");
        }
    }
    let link = out.join("link-to-readme");
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("docs/readme.txt"));
    let mode = fs::metadata(out.join("media/big1.bin")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
        0o640
    );
}

fn used(dir: &Path) -> u64 {
    let mut n = 0;
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let m = fs::symlink_metadata(e.path()).unwrap();
        if m.is_dir() {
            n += used(&e.path());
        } else if m.is_file() {
            n += m.len();
        }
    }
    n
}

#[test]
fn extracts_everything_and_consumes_the_zip() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = sample();
    let zip = make_zip(tmp.path(), &entries);
    let original = fs::metadata(&zip).unwrap().len();

    let plan = inspect(&zip, None, true).unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert!(!plan.resuming);
    assert_eq!(plan.out, tmp.path().join("test"));
    let largest = plan.largest;
    assert_eq!(largest, 5 << 20);

    let mut peak = 0;
    let out = plan.out.clone();
    let r = extract(&plan, None, &AtomicBool::new(false), |p| {
        // What the zip and the output take together, at every step.
        peak = peak.max(p.zip_len + used(&out));
    })
    .unwrap();
    assert_eq!(r, Outcome::Done);
    assert!(!zip.exists());
    assert!(!archive::sidecar_path(&zip).exists());
    check_tree(&out, &entries);
    assert!(peak <= original + largest, "peak {peak} > {original} + {largest}");
}

#[test]
fn keeps_the_zip_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = sample();
    let zip = make_zip(tmp.path(), &entries);
    let before = fs::read(&zip).unwrap();
    // A read-only zip is fine when nothing is cut.
    let mut perms = fs::metadata(&zip).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&zip, perms).unwrap();

    let plan = inspect(&zip, None, false).unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert!(!plan.shrink);
    let r = extract(&plan, None, &AtomicBool::new(false), |p| {
        assert_eq!(p.zip_len, before.len() as u64);
        assert!(!archive::sidecar_path(&zip).exists());
    })
    .unwrap();
    assert_eq!(r, Outcome::Done);
    assert_eq!(fs::read(&zip).unwrap(), before);
    assert!(!archive::sidecar_path(&zip).exists());
    check_tree(&plan.out, &entries);
}

#[test]
fn resumes_after_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = sample();
    let zip = make_zip(tmp.path(), &entries);
    let original = fs::metadata(&zip).unwrap().len();

    let plan = inspect(&zip, Some(&tmp.path().join("out")), true).unwrap();
    let cancel = AtomicBool::new(false);
    let r = extract(&plan, None, &cancel, |p| {
        // Stop part-way: two files out, and inside the third.
        if p.done_files >= 2 && p.done_bytes > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(r, Outcome::Cancelled);
    let len = fs::metadata(&zip).unwrap().len();
    assert!(len < original, "the zip should have shrunk");
    assert!(archive::sidecar_path(&zip).exists());

    // A new run picks the folder up from the sidecar, whatever it is given, and keeps shrinking.
    let plan = inspect(&zip, Some(&tmp.path().join("elsewhere")), false).unwrap();
    assert!(plan.resuming);
    assert!(plan.shrink);
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.out, tmp.path().join("out"));
    assert!(plan.remaining < plan.total);
    let r = extract(&plan, None, &AtomicBool::new(false), |_| {}).unwrap();
    assert_eq!(r, Outcome::Done);
    assert!(!zip.exists());
    check_tree(&tmp.path().join("out"), &entries);
    assert!(!tmp.path().join("elsewhere").exists());
}

#[test]
fn refuses_names_outside_the_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("evil.zip");
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    w.start_file("../escape.txt", SimpleFileOptions::default()).unwrap();
    w.write_all(b"x").unwrap();
    w.finish().unwrap();

    let plan = inspect(&path, None, true).unwrap();
    assert!(
        plan.problems.iter().any(|p| p.contains("outside")),
        "{:?}",
        plan.problems
    );
    assert!(extract(&plan, None, &AtomicBool::new(false), |_| {}).is_err());
    assert!(fs::metadata(&path).unwrap().len() > 0);
    assert!(!archive::sidecar_path(&path).exists());
}

#[test]
fn refuses_a_full_output_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = make_zip(tmp.path(), &sample());
    let out = tmp.path().join("test");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("keep.txt"), b"mine").unwrap();
    let plan = inspect(&zip, None, true).unwrap();
    assert!(
        plan.problems.iter().any(|p| p.contains("isn't empty")),
        "{:?}",
        plan.problems
    );
}

#[test]
fn refuses_a_damaged_entry_without_losing_others() {
    let tmp = tempfile::tempdir().unwrap();
    let entries = sample();
    let zip = make_zip(tmp.path(), &entries);
    // Flip a byte inside the stored "zeros.bin" data (the last file written before the link).
    let mut bytes = fs::read(&zip).unwrap();
    let at = bytes.windows(9).position(|w| w == b"zeros.bin").unwrap();
    let at = at + 1000; // well into its data, past the local header
    let at = (at..bytes.len()).find(|&i| bytes[i] == 0).unwrap();
    bytes[at] = 1;
    fs::write(&zip, &bytes).unwrap();

    let plan = inspect(&zip, None, true).unwrap();
    let err = extract(&plan, None, &AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(format!("{err:#}").contains("zeros.bin"), "{err:#}");
    // Nothing past the damaged file was cut, so the rest can still be read.
    let plan = inspect(&zip, None, true).unwrap();
    assert!(plan.resuming);
    assert!(!plan.out.join("zeros.bin").exists());
}
