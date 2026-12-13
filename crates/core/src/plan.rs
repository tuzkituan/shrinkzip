//! Opening a zip and checking, before anything is touched, that it can be extracted.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::MARGIN;
use crate::archive::{self, Opened};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Link,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub index: usize,
    /// Relative to the output folder.
    pub path: PathBuf,
    pub kind: Kind,
    pub header_start: u64,
    pub size: u64,
    pub mode: Option<u32>,
    pub mtime: Option<zip::DateTime>,
    pub encrypted: bool,
}

#[derive(Debug, Clone)]
pub struct Plan {
    /// The name the zip goes by: `name.zip`, also when it is split.
    pub zip: PathBuf,
    /// Its files: just the zip, or every part of a split one.
    pub parts: Vec<PathBuf>,
    pub out: PathBuf,
    /// The zip's size now.
    pub zip_len: u64,
    /// Every entry, in the order they sit in the zip.
    pub entries: Vec<Entry>,
    /// Symlinks to create once everything else is out, when resuming. A fresh run reads them itself,
    /// as they may need the password.
    pub links: Vec<(PathBuf, PathBuf)>,
    /// A sidecar was found: an earlier run stopped part-way.
    pub resuming: bool,
    /// Cut the zip back as the files come out and delete it at the end. Always on when resuming.
    pub shrink: bool,
    pub files: usize,
    /// Password-protected entries still in the zip: the run needs the password.
    pub encrypted: usize,
    /// Unpacked size of all files.
    pub total: u64,
    /// Unpacked size of the files still in the zip.
    pub remaining: u64,
    /// The biggest file still in the zip: the space the run needs at its peak.
    pub largest: u64,
    /// Free space where the files go.
    pub free: u64,
    /// The output is on the zip's disk, so cutting the zip frees room for it.
    pub same_fs: bool,
    /// Reasons not to start. Empty means good to go.
    pub problems: Vec<String>,
}

impl Plan {
    /// Entries still in the zip.
    pub fn is_left(&self, e: &Entry) -> bool {
        e.header_start < self.zip_len
    }
}

/// Whether `password` opens the zip's password-protected entries. AES checks it exactly; the older
/// ZipCrypto lets about 1 wrong password in 256 through, which the CRC check then stops before
/// anything is cut.
pub fn check_password(plan: &Plan, password: &[u8]) -> Result<bool> {
    let Some(e) = plan.entries.iter().rev().find(|e| e.encrypted && plan.is_left(e)) else {
        return Ok(true);
    };
    let mut archive = archive::open(&plan.zip)?.archive;
    let opts = zip::read::ZipReadOptions::new().password(Some(password));
    match archive.by_index_with_options(e.index, opts) {
        Ok(_) => Ok(true),
        Err(zip::result::ZipError::InvalidPassword) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// The folder the files go to when the user picks none: next to the zip, named after it.
pub fn default_out(zip: &Path) -> PathBuf {
    let stem = zip
        .file_stem()
        .map(|s| s.to_owned())
        .unwrap_or_else(|| "extracted".into());
    zip.with_file_name(stem)
}

/// Reads the zip's index and checks it for a run that keeps the zip or, with `shrink`, uses it up.
/// `out` and `shrink` are ignored when resuming (the sidecar has the folder; the zip is cut already).
pub fn inspect(zip: &Path, out: Option<&Path>, shrink: bool) -> Result<Plan> {
    let Opened {
        mut archive,
        saved,
        zip: name,
        parts,
        ..
    } = archive::open(zip)?;
    let zip = name.as_path();
    let zip_len = parts.current_len();
    let resuming = saved.is_some();
    let shrink = shrink || resuming;
    let out = match &saved {
        Some(s) => s.out.clone(),
        None => out.map(Path::to_path_buf).unwrap_or_else(|| default_out(zip)),
    };
    let mut problems = Vec::new();
    let mut entries = Vec::new();
    let links = saved.map(|s| s.links).unwrap_or_default();
    let mut names = HashSet::new();
    let mut ends = Vec::new();
    let (mut unsafe_names, mut dupes) = (Vec::new(), 0);
    for i in 0..archive.len() {
        // Metadata only: the local headers of entries already done are gone.
        let f = archive.by_index_data(i)?;
        let Some(path) = f.enclosed_name() else {
            unsafe_names.push(f.name().map(|n| n.into_owned()).unwrap_or_default());
            continue;
        };
        if !names.insert(path.clone()) {
            dupes += 1;
        }
        let kind = if f.is_dir() {
            Kind::Dir
        } else if f.is_symlink() {
            Kind::Link
        } else {
            Kind::File
        };
        let e = Entry {
            index: i,
            path,
            kind,
            header_start: f.header_start(),
            size: f.size(),
            mode: f.unix_mode(),
            mtime: f.last_modified(),
            encrypted: f.encrypted(),
        };
        let compressed = f.compressed_size();
        if e.header_start < zip_len {
            let data = archive.by_index_raw(i)?.data_start().unwrap_or(e.header_start);
            ends.push((e.header_start, data + compressed));
        }
        entries.push(e);
    }
    entries.sort_by_key(|e| e.header_start);
    ends.sort();

    if let Some(n) = unsafe_names.first() {
        problems.push(format!(
            "{} names point outside the folder, e.g. \u{201c}{n}\u{201d}",
            unsafe_names.len()
        ));
    }
    if dupes > 0 {
        problems.push(format!("{dupes} names appear more than once"));
    }
    // Cutting at one entry's header must not cut data an earlier entry still needs.
    if shrink && ends.windows(2).any(|w| w[0].1 > w[1].0) {
        problems.push("entries overlap inside the zip, so it can't be cut piece by piece".into());
    }
    if shrink
        && parts
            .paths
            .iter()
            .filter(|p| p.exists())
            .any(|p| OpenOptions::new().write(true).open(p).is_err())
    {
        problems.push("the zip is read-only, so it can't be shrunk".into());
    }
    if !resuming && fs::read_dir(&out).is_ok_and(|mut d| d.next().is_some()) {
        problems.push(format!("{} isn't empty", out.display()));
    }

    let mut plan = Plan {
        zip: zip.to_path_buf(),
        parts: parts.paths.clone(),
        out,
        zip_len,
        entries,
        links,
        resuming,
        shrink,
        files: 0,
        encrypted: 0,
        total: 0,
        remaining: 0,
        largest: 0,
        free: 0,
        same_fs: false,
        problems,
    };
    for e in plan.entries.iter().filter(|e| e.kind == Kind::File) {
        plan.files += 1;
        plan.total += e.size;
        if plan.is_left(e) {
            plan.encrypted += e.encrypted as usize;
            plan.remaining += e.size;
            plan.largest = plan.largest.max(e.size);
        }
    }
    let (free, dev) = space(&plan.out)?;
    plan.free = free;
    let first = parts.paths.iter().find(|p| p.exists()).unwrap_or(&parts.paths[0]);
    plan.same_fs = fs::metadata(first).is_ok_and(|m| m.dev() == dev);
    let room = free + if plan.same_fs { zip_len } else { 0 };
    if !shrink {
        if free < plan.remaining + MARGIN {
            plan.problems.push(format!(
                "the files need {} free, only {} is",
                size(plan.remaining + MARGIN),
                size(free)
            ));
        }
    } else if free < plan.largest + MARGIN {
        plan.problems.push(format!(
            "the biggest file needs {} free, only {} is",
            size(plan.largest + MARGIN),
            size(free)
        ));
    } else if room < plan.remaining + MARGIN {
        plan.problems.push(format!(
            "the files need {}, only {} will be free",
            size(plan.remaining + MARGIN),
            size(room)
        ));
    }
    Ok(plan)
}

/// Free bytes and device of `path`, or of its nearest folder that exists.
pub(crate) fn space(path: &Path) -> Result<(u64, u64)> {
    let dir = path.ancestors().find(|p| p.is_dir()).unwrap_or(Path::new("."));
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let c = CString::new(dir.as_os_str().as_bytes())?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error()).context("can't read free space");
    }
    Ok((st.f_bavail as u64 * st.f_frsize as u64, fs::metadata(dir)?.dev()))
}

/// "1.4 GB" style sizes.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "kB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} bytes")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}
