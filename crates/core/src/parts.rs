//! A zip in one file or split over several, read as one stream and cut back from the end.
//!
//! Two kinds of split are found from any of their parts:
//! - `name.zip.001`, `.002`, …: the zip cut into pieces byte by byte (7-Zip, HJSplit).
//! - `name.z01`, `.z02`, …, `name.zip`: a split archive (Info-ZIP `-s`, WinZip), whose offsets count
//!   from the start of each part; `spanned.rs` rewrites its index for one stream.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Single,
    /// `name.zip.001`, `.002`, …
    Joined,
    /// `name.z01`, `.z02`, …, `name.zip`
    Spanned,
}

/// The name the archive goes by (`name.zip`, whichever part was picked) and its layout.
pub fn canonical(path: &Path) -> (PathBuf, Layout) {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    // name.zip.001
    if let Some((base, num)) = name.rsplit_once('.')
        && num.len() == 3
        && num.bytes().all(|b| b.is_ascii_digit())
        && base.to_ascii_lowercase().ends_with(".zip")
    {
        return (path.with_file_name(base), Layout::Joined);
    }
    // name.z01
    if let Some((stem, ext)) = lower.rsplit_once('.')
        && ext.len() >= 3
        && ext.starts_with('z')
        && ext[1..].bytes().all(|b| b.is_ascii_digit())
    {
        let (stem, orig_ext) = (&name[..stem.len()], &name[stem.len() + 1..]);
        let zip = if orig_ext.starts_with('Z') { "ZIP" } else { "zip" };
        return (path.with_file_name(format!("{stem}.{zip}")), Layout::Spanned);
    }
    // name.zip, the last part of a split archive or the name of a joined one
    if lower.ends_with(".zip") {
        let stem = &name[..name.len() - 4];
        if spanned_part(path, stem, 1).is_some() {
            return (path.to_path_buf(), Layout::Spanned);
        }
        if !path.exists() && path.with_file_name(format!("{name}.001")).exists() {
            return (path.to_path_buf(), Layout::Joined);
        }
    }
    (path.to_path_buf(), Layout::Single)
}

fn spanned_part(zip: &Path, stem: &str, n: usize) -> Option<PathBuf> {
    ["z", "Z"]
        .iter()
        .map(|z| zip.with_file_name(format!("{stem}.{z}{n:02}")))
        .find(|p| p.exists())
}

/// The parts on disk, in order. Stops at the first gap.
pub fn find(canonical: &Path, layout: Layout) -> Vec<PathBuf> {
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match layout {
        Layout::Single => vec![canonical.to_path_buf()],
        Layout::Joined => (1..)
            .map(|i| canonical.with_file_name(format!("{name}.{i:03}")))
            .take_while(|p| p.exists())
            .collect(),
        Layout::Spanned => {
            let stem = &name[..name.len().saturating_sub(4)];
            let mut v: Vec<PathBuf> = (1..).map_while(|i| spanned_part(canonical, stem, i)).collect();
            v.push(canonical.to_path_buf());
            v
        }
    }
}

/// The parts with their original sizes. Clones share open files, so a cut also closes the reader's
/// handle on a deleted part: an open handle would keep its space in use.
#[derive(Debug, Clone)]
pub struct Parts {
    pub paths: Vec<PathBuf>,
    /// Sizes before any cut.
    pub lens: Vec<u64>,
    starts: Vec<u64>,
    files: Arc<Mutex<Vec<Option<File>>>>,
}

impl Parts {
    pub fn new(paths: Vec<PathBuf>, lens: Vec<u64>) -> Self {
        let mut starts = Vec::with_capacity(lens.len());
        let mut at = 0;
        for l in &lens {
            starts.push(at);
            at += l;
        }
        let files = Arc::new(Mutex::new(paths.iter().map(|_| None).collect()));
        Parts {
            paths,
            lens,
            starts,
            files,
        }
    }

    pub fn from_disk(paths: Vec<PathBuf>) -> io::Result<Self> {
        let lens = paths
            .iter()
            .map(|p| fs::metadata(p).map(|m| m.len()))
            .collect::<io::Result<_>>()?;
        Ok(Self::new(paths, lens))
    }

    pub fn total(&self) -> u64 {
        self.starts.last().map_or(0, |s| s + self.lens[self.lens.len() - 1])
    }

    /// Where part `i` starts in the joined stream.
    pub fn start(&self, i: usize) -> u64 {
        self.starts[i]
    }

    /// The length of what is left: everything up to the first part that has been cut.
    pub fn current_len(&self) -> u64 {
        for (i, p) in self.paths.iter().enumerate() {
            let len = fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            if len < self.lens[i] {
                return self.starts[i] + len;
            }
        }
        self.total()
    }

    /// Reads from one part at `pos`. Bytes already cut read as zeros.
    pub fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        if pos >= self.total() || buf.is_empty() {
            return Ok(0);
        }
        let i = self.starts.partition_point(|&s| s <= pos) - 1;
        let max = buf.len().min((self.starts[i] + self.lens[i] - pos) as usize);
        let buf = &mut buf[..max];
        let mut files = self.files.lock().unwrap();
        if files[i].is_none() {
            match File::open(&self.paths[i]) {
                Ok(f) => files[i] = Some(f),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    buf.fill(0);
                    return Ok(max);
                }
                Err(e) => return Err(e),
            }
        }
        let f = files[i].as_mut().unwrap();
        f.seek(SeekFrom::Start(pos - self.starts[i]))?;
        match f.read(buf)? {
            0 => {
                buf.fill(0);
                Ok(max)
            }
            n => Ok(n),
        }
    }

    /// Cuts the joined stream back to `pos`: later parts are deleted, the one holding `pos` truncated.
    pub fn cut(&self, pos: u64) -> io::Result<()> {
        let mut files = self.files.lock().unwrap();
        for i in (0..self.paths.len()).rev() {
            let (start, end) = (self.starts[i], self.starts[i] + self.lens[i]);
            if end <= pos {
                break;
            }
            if start >= pos {
                files[i] = None;
                match fs::remove_file(&self.paths[i]) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            } else {
                let f = OpenOptions::new().write(true).open(&self.paths[i])?;
                if f.metadata()?.len() > pos - start {
                    f.set_len(pos - start)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_every_kind_of_part() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        for f in ["a.zip.001", "a.zip.002", "b.z01", "b.z02", "b.zip", "c.zip"] {
            fs::write(d.join(f), b"x").unwrap();
        }
        assert_eq!(canonical(&d.join("a.zip.002")), (d.join("a.zip"), Layout::Joined));
        assert_eq!(canonical(&d.join("a.zip")), (d.join("a.zip"), Layout::Joined));
        assert_eq!(
            find(&d.join("a.zip"), Layout::Joined),
            vec![d.join("a.zip.001"), d.join("a.zip.002")]
        );
        assert_eq!(canonical(&d.join("b.z02")), (d.join("b.zip"), Layout::Spanned));
        assert_eq!(canonical(&d.join("b.zip")), (d.join("b.zip"), Layout::Spanned));
        assert_eq!(
            find(&d.join("b.zip"), Layout::Spanned),
            vec![d.join("b.z01"), d.join("b.z02"), d.join("b.zip")]
        );
        assert_eq!(canonical(&d.join("c.zip")), (d.join("c.zip"), Layout::Single));
    }

    #[test]
    fn cuts_across_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (1..=3).map(|i| tmp.path().join(format!("p{i}"))).collect();
        for p in &paths {
            fs::write(p, [7u8; 10]).unwrap();
        }
        let parts = Parts::from_disk(paths.clone()).unwrap();
        let mut b = [0u8; 4];
        assert_eq!(parts.read_at(8, &mut b).unwrap(), 2, "a read stops at the part's end");
        parts.cut(15).unwrap();
        assert!(!paths[2].exists());
        assert_eq!(fs::metadata(&paths[1]).unwrap().len(), 5);
        assert_eq!(parts.current_len(), 15);
        assert_eq!(parts.read_at(16, &mut b).unwrap(), 4);
        assert_eq!(b, [0; 4], "cut bytes read as zeros");
        parts.cut(10).unwrap();
        assert!(!paths[1].exists());
        assert_eq!(parts.current_len(), 10);
        parts.cut(0).unwrap();
        assert!(paths.iter().all(|p| !p.exists()));
    }
}
