use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use shrinkzip_core::plan::check_password;
use shrinkzip_core::{Outcome, archive, extract, inspect};
use zip::AesMode;
use zip::write::{SimpleFileOptions, ZipWriter};

const FILES: [(&str, usize); 3] = [("a.bin", 300_000), ("dir/b.txt", 5_000), ("c.bin", 1 << 20)];

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

/// A zip with the files above, AES-protected with "secret", plus one plain file and a protected symlink.
fn make(dir: &Path) -> PathBuf {
    let path = dir.join("locked.zip");
    let mut w = ZipWriter::new(File::create(&path).unwrap());
    let locked = SimpleFileOptions::default().with_aes_encryption(AesMode::Aes256, "secret");
    for (i, (name, n)) in FILES.iter().enumerate() {
        w.start_file(*name, locked).unwrap();
        w.write_all(&data(*n, i as u8)).unwrap();
    }
    w.start_file("plain.txt", SimpleFileOptions::default()).unwrap();
    w.write_all(b"not secret").unwrap();
    w.add_symlink("link", "a.bin", locked).unwrap();
    w.finish().unwrap();
    path
}

#[test]
fn extracts_with_the_right_password() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = make(tmp.path());
    let plan = inspect(&zip, None, true).unwrap();
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(plan.encrypted, 3);
    assert!(!check_password(&plan, b"wrong").unwrap());
    assert!(check_password(&plan, b"secret").unwrap());

    let r = extract(&plan, Some(b"secret"), &AtomicBool::new(false), |_| {}).unwrap();
    assert_eq!(r, Outcome::Done);
    for (i, (name, n)) in FILES.iter().enumerate() {
        assert_eq!(fs::read(plan.out.join(name)).unwrap(), data(*n, i as u8), "{name}");
    }
    assert_eq!(fs::read(plan.out.join("plain.txt")).unwrap(), b"not secret");
    assert_eq!(fs::read_link(plan.out.join("link")).unwrap(), Path::new("a.bin"));
    assert!(!zip.exists());
}

#[test]
fn a_wrong_password_cuts_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = make(tmp.path());
    let before = fs::read(&zip).unwrap();
    let plan = inspect(&zip, None, true).unwrap();

    let err = extract(&plan, Some(b"wrong"), &AtomicBool::new(false), |_| {}).unwrap_err();
    assert!(format!("{err:#}").contains("wrong password"), "{err:#}");
    // The symlink is read before anything else, so the zip is untouched and no sidecar is left.
    assert_eq!(fs::read(&zip).unwrap(), before);
    assert!(!archive::sidecar_path(&zip).exists());
}

#[test]
fn resuming_needs_the_password_again() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = make(tmp.path());
    let plan = inspect(&zip, None, true).unwrap();
    let cancel = AtomicBool::new(false);
    let r = extract(&plan, Some(b"secret"), &cancel, |p| {
        if p.done_files >= 1 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(r, Outcome::Cancelled);
    // The password is never saved.
    let side = fs::read(archive::sidecar_path(&zip)).unwrap();
    assert!(!side.windows(6).any(|w| w == b"secret"));

    let plan = inspect(&zip, None, true).unwrap();
    assert!(plan.resuming);
    assert!(plan.encrypted > 0);
    assert!(extract(&plan, None, &AtomicBool::new(false), |_| {}).is_err());
    let plan = inspect(&zip, None, true).unwrap();
    assert_eq!(
        extract(&plan, Some(b"secret"), &AtomicBool::new(false), |_| {}).unwrap(),
        Outcome::Done
    );
    for (i, (name, n)) in FILES.iter().enumerate() {
        assert_eq!(fs::read(plan.out.join(name)).unwrap(), data(*n, i as u8), "{name}");
    }
}
