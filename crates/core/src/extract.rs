//! The run: unpack entries first to last, or, when shrinking, last to first, cutting the zip back
//! after each one.

use std::ffi::OsStr;
use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use zip::read::ZipReadOptions;

use crate::MARGIN;
use crate::archive::{self, Opened, Saved};
use crate::plan::{Entry, Kind, Plan, size, space};

const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub done_files: usize,
    pub files: usize,
    pub done_bytes: u64,
    pub bytes: u64,
    /// The file being unpacked, its size and how much of it is out.
    pub current: PathBuf,
    pub file_size: u64,
    pub file_done: u64,
    /// The zip's size now.
    pub zip_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Everything is out; when shrinking, the zip and the sidecar are gone.
    Done,
    /// Stopped between files; when shrinking, running again resumes.
    Cancelled,
}

/// Runs `plan` (which must have no problems). `password` is needed when `plan.encrypted > 0`.
/// `progress` is called after each file and every few MB.
pub fn extract(
    plan: &Plan,
    password: Option<&[u8]>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&Progress),
) -> Result<Outcome> {
    if let Some(p) = plan.problems.first() {
        bail!("can't start: {p}");
    }
    let mut opened = archive::open(&plan.zip)?;
    let opts = || ZipReadOptions::new().password(password);
    let read_err = |e: &Entry| format!("can't read {} from the zip (wrong password?)", e.path.display());
    fs::create_dir_all(&plan.out).with_context(|| format!("can't create {}", plan.out.display()))?;
    let links = match opened.saved.take() {
        Some(saved) => saved.links,
        None => {
            // Symlink targets live in the zip; read them all before the first cut.
            // Keeping the zip, they are read here too: links are made last either way.
            let mut links = Vec::new();
            for e in plan.entries.iter().filter(|e| e.kind == Kind::Link) {
                let mut target = Vec::new();
                opened
                    .archive
                    .by_index_with_options(e.index, opts())
                    .and_then(|mut f| Ok(f.read_to_end(&mut target)?))
                    .with_context(|| read_err(e))?;
                links.push((e.path.clone(), PathBuf::from(OsStr::from_bytes(&target))));
            }
            if plan.shrink {
                let saved = Saved {
                    out: plan.out.clone(),
                    links: links.clone(),
                };
                archive::write_sidecar(&opened, &saved)?;
            }
            links
        }
    };
    let Opened { mut archive, parts, .. } = opened;
    for e in &plan.entries {
        let dir = match e.kind {
            Kind::Dir => Some(e.path.as_path()),
            _ => e.path.parent(),
        };
        if let Some(d) = dir {
            fs::create_dir_all(plan.out.join(d))?;
        }
    }

    let mut p = Progress {
        files: plan.files,
        bytes: plan.total,
        done_bytes: plan.total - plan.remaining,
        zip_len: plan.zip_len,
        ..Progress::default()
    };
    p.done_files = plan
        .entries
        .iter()
        .filter(|e| e.kind == Kind::File && !plan.is_left(e))
        .count();
    let mut buf = vec![0; CHUNK];
    let mut todo: Vec<&Entry> = plan.entries.iter().filter(|e| plan.is_left(e)).collect();
    if plan.shrink {
        todo.reverse();
    }
    for e in todo {
        if cancel.load(Ordering::Relaxed) {
            return Ok(Outcome::Cancelled);
        }
        if e.kind == Kind::File {
            p.current = e.path.clone();
            p.file_size = e.size;
            p.file_done = 0;
            progress(&p);
            let target = plan.out.join(&e.path);
            let mut part = target.clone().into_os_string();
            part.push(".part");
            let part = PathBuf::from(part);
            // Other programs may have used space since the run started: stop before the disk fills.
            let (free, _) = space(&plan.out)?;
            let reused = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
            if free + reused < e.size + MARGIN {
                bail!(
                    "not enough free space for {} (needs {}, {} is free). Free up some space, then resume.",
                    e.path.display(),
                    size(e.size + MARGIN),
                    size(free + reused)
                );
            }
            let mut out = File::create(&part).with_context(|| format!("can't create {}", part.display()))?;
            let mut src = archive
                .by_index_with_options(e.index, opts())
                .with_context(|| read_err(e))?;
            let (mut written, mut since) = (0u64, 0usize);
            loop {
                if cancel.load(Ordering::Relaxed) {
                    drop(out);
                    let _ = fs::remove_file(&part);
                    return Ok(Outcome::Cancelled);
                }
                // The reader checks the CRC once it reaches the end.
                let n = src
                    .read(&mut buf)
                    .with_context(|| format!("{} is damaged in the zip", e.path.display()))?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])
                    .with_context(|| format!("can't write {}", part.display()))?;
                written += n as u64;
                p.done_bytes += n as u64;
                p.file_done = written;
                since += n;
                if since >= 8 * CHUNK {
                    since = 0;
                    progress(&p);
                }
            }
            drop(src);
            if written != e.size {
                bail!("{} unpacked to {written} bytes instead of {}", e.path.display(), e.size);
            }
            if let Some(mode) = e.mode {
                out.set_permissions(Permissions::from_mode(mode & 0o777))?;
            }
            if let Some(t) = e.mtime.and_then(to_system_time) {
                let _ = out.set_modified(t);
            }
            out.sync_all()?;
            drop(out);
            fs::rename(&part, &target)?;
            archive::sync_dir(&target)?;
            p.done_files += 1;
        }
        // The file is safely on disk: give its space back.
        if plan.shrink {
            parts.cut(e.header_start)?;
            p.zip_len = e.header_start;
        }
        progress(&p);
    }

    for (path, target) in &links {
        let at = plan.out.join(path);
        if fs::symlink_metadata(&at).is_err() {
            std::os::unix::fs::symlink(target, &at).with_context(|| format!("can't create link {}", at.display()))?;
        }
    }
    drop(archive);
    if plan.shrink {
        parts.cut(0)?;
        fs::remove_file(archive::sidecar_path(&plan.zip))?;
        archive::sync_dir(&plan.zip)?;
        p.zip_len = 0;
    }
    p.current = PathBuf::new();
    progress(&p);
    Ok(Outcome::Done)
}

/// Zip times are local wall-clock times.
fn to_system_time(t: zip::DateTime) -> Option<SystemTime> {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = t.year() as i32 - 1900;
    tm.tm_mon = t.month() as i32 - 1;
    tm.tm_mday = t.day() as i32;
    tm.tm_hour = t.hour() as i32;
    tm.tm_min = t.minute() as i32;
    tm.tm_sec = t.second() as i32;
    tm.tm_isdst = -1;
    let secs = unsafe { libc::mktime(&mut tm) };
    (secs >= 0).then(|| UNIX_EPOCH + Duration::from_secs(secs as u64))
}
