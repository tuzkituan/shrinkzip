//! Reading a zip whose tail has been cut away, and the sidecar that makes that possible.
//!
//! Before the first cut, the bytes after the last entry's data (the central directory, rewritten
//! for a split archive) are saved to `<zip>.shrinkzip` along with the output folder, the symlink
//! targets and the parts. Later reads go through [`Virtual`]: the parts as they are now, zeros
//! where they were cut, then the saved tail.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zip::ZipArchive;

use crate::parts::{self, Layout, Parts};
use crate::spanned;

/// 0.1.0: one file, its size implied by the tail.
const MAGIC_V1: &[u8; 8] = b"SHRZIP01";
/// Adds the parts and their sizes.
const MAGIC: &[u8; 8] = b"SHRZIP02";

/// What the sidecar holds besides the tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub out: PathBuf,
    /// Symlinks to create at the end: (path inside the output, target).
    pub links: Vec<(PathBuf, PathBuf)>,
}

pub fn sidecar_path(zip: &Path) -> PathBuf {
    let mut s = zip.as_os_str().to_owned();
    s.push(".shrinkzip");
    s.into()
}

/// The zip as it was before any cut, for [`ZipArchive`].
pub struct Virtual {
    parts: Parts,
    /// Where the saved tail starts in the original zip.
    tail_start: u64,
    tail: Vec<u8>,
    pos: u64,
}

impl Virtual {
    fn len(&self) -> u64 {
        self.tail_start + self.tail.len() as u64
    }
}

impl Read for Virtual {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = if self.pos >= self.tail_start {
            let at = (self.pos - self.tail_start) as usize;
            let n = buf.len().min(self.tail.len() - at);
            buf[..n].copy_from_slice(&self.tail[at..at + n]);
            n
        } else {
            // Past a cut the parts read as zeros: those bytes are never needed by a remaining entry.
            let max = buf.len().min((self.tail_start - self.pos) as usize);
            match self.parts.read_at(self.pos, &mut buf[..max])? {
                0 => {
                    buf[..max].fill(0);
                    max
                }
                n => n,
            }
        };
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Virtual {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = pos.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before start"))?;
        Ok(self.pos)
    }
}

/// An opened zip, fresh or part-way through.
pub struct Opened {
    pub archive: ZipArchive<Virtual>,
    /// The name the zip goes by (`name.zip`, also for a split one); the sidecar is named after it.
    pub zip: PathBuf,
    /// Shares open files with the archive's reader: cut through this.
    pub parts: Parts,
    /// Where the entries' data ends; everything from here on is the index.
    pub tail_start: u64,
    /// The index as read, for the sidecar.
    pub tail: Vec<u8>,
    /// The sidecar's contents when resuming.
    pub saved: Option<Saved>,
}

/// Opens a zip from any of its parts.
pub fn open(path: &Path) -> Result<Opened> {
    let (zip, layout) = parts::canonical(path);
    let side = sidecar_path(&zip);
    if side.exists() {
        let (saved, parts, tail_start, tail) = read_sidecar(&side, &zip)?;
        let v = Virtual {
            parts: parts.clone(),
            tail_start,
            tail: tail.clone(),
            pos: 0,
        };
        let archive = ZipArchive::new(v).context("the saved zip index is damaged")?;
        return Ok(Opened {
            archive,
            zip,
            parts,
            tail_start,
            tail,
            saved: Some(saved),
        });
    }
    let paths = parts::find(&zip, layout);
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        bail!("can't find {}", missing.display());
    }
    let parts = Parts::from_disk(paths).with_context(|| format!("can't open {}", path.display()))?;
    let total = parts.total();
    let (tail_start, tail) = if layout == Layout::Spanned {
        spanned::flatten(&parts)?
    } else {
        // First pass over the whole stream, to find where the entries' data ends.
        let whole = Virtual {
            parts: parts.clone(),
            tail_start: total,
            tail: Vec::new(),
            pos: 0,
        };
        let mut plain = ZipArchive::new(whole).with_context(|| {
            if layout == Layout::Joined {
                "not a zip file, it is damaged, or a part is missing"
            } else {
                "not a zip file, or it is damaged"
            }
        })?;
        let mut end = 0;
        for i in 0..plain.len() {
            let f = plain.by_index_raw(i)?;
            let data = f.data_start().context("entry without data offset")?;
            end = end.max(data + f.compressed_size());
        }
        if plain.is_empty() {
            end = total.min(plain.central_directory_start());
        }
        drop(plain);
        if end > total {
            bail!("the zip is cut short (an entry runs past the end of the file)");
        }
        let mut tail = vec![0; (total - end) as usize];
        let mut r = Virtual {
            parts: parts.clone(),
            tail_start: total,
            tail: Vec::new(),
            pos: end,
        };
        r.read_exact(&mut tail)?;
        (end, tail)
    };
    let v = Virtual {
        parts: parts.clone(),
        tail_start,
        tail: tail.clone(),
        pos: 0,
    };
    let archive = ZipArchive::new(v).context("not a zip file, or it is damaged")?;
    Ok(Opened {
        archive,
        zip,
        parts,
        tail_start,
        tail,
        saved: None,
    })
}

fn put(buf: &mut Vec<u8>, b: &[u8]) {
    buf.extend_from_slice(&(b.len() as u64).to_le_bytes());
    buf.extend_from_slice(b);
}

/// Writes the sidecar atomically and syncs it, before the zip is first cut.
pub fn write_sidecar(opened: &Opened, saved: &Saved) -> Result<()> {
    let mut buf = MAGIC.to_vec();
    buf.extend_from_slice(&opened.tail_start.to_le_bytes());
    put(&mut buf, saved.out.as_os_str().as_bytes());
    buf.extend_from_slice(&(saved.links.len() as u64).to_le_bytes());
    for (p, t) in &saved.links {
        put(&mut buf, p.as_os_str().as_bytes());
        put(&mut buf, t.as_os_str().as_bytes());
    }
    buf.extend_from_slice(&(opened.parts.paths.len() as u64).to_le_bytes());
    for (p, len) in opened.parts.paths.iter().zip(&opened.parts.lens) {
        put(&mut buf, p.as_os_str().as_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
    }
    put(&mut buf, &opened.tail);
    let side = sidecar_path(&opened.zip);
    let tmp = side.with_extension("shrinkzip-tmp");
    {
        let mut f = File::create(&tmp).with_context(|| format!("can't write {}", tmp.display()))?;
        io::Write::write_all(&mut f, &buf)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &side)?;
    sync_dir(&side)?;
    Ok(())
}

fn read_sidecar(side: &Path, zip: &Path) -> Result<(Saved, Parts, u64, Vec<u8>)> {
    let buf = fs::read(side).with_context(|| format!("can't read {}", side.display()))?;
    let mut r = Fields { buf: &buf, at: 0 };
    let magic = r.take(8)?;
    if magic != MAGIC && magic != MAGIC_V1 {
        bail!("{} is not a Shrinkzip file", side.display());
    }
    let tail_start = r.num()?;
    let out = r.path()?;
    let mut links = Vec::new();
    for _ in 0..r.num()? {
        links.push((r.path()?, r.path()?));
    }
    let (paths, lens) = if magic == MAGIC_V1 {
        (Vec::new(), Vec::new())
    } else {
        let (mut paths, mut lens) = (Vec::new(), Vec::new());
        for _ in 0..r.num()? {
            paths.push(r.path()?);
            lens.push(r.num()?);
        }
        (paths, lens)
    };
    let tail = r.bytes()?.to_vec();
    // A 0.1.0 sidecar: the zip itself, which ran up to the end of the tail.
    let parts = if magic == MAGIC_V1 {
        Parts::new(vec![zip.to_path_buf()], vec![tail_start + tail.len() as u64])
    } else {
        Parts::new(paths, lens)
    };
    Ok((Saved { out, links }, parts, tail_start, tail))
}

struct Fields<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .buf
            .get(self.at..self.at.saturating_add(n))
            .context("the sidecar file is damaged")?;
        self.at += n;
        Ok(s)
    }

    fn num(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.num()? as usize;
        self.take(n)
    }

    fn path(&mut self) -> Result<PathBuf> {
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(self.bytes()?)))
    }
}

/// Makes a rename or new file in `path`'s folder survive a crash.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => File::open(".")?.sync_all(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// A run stopped by 0.1.0 left a v1 sidecar: it must still resume.
    #[test]
    fn resumes_from_a_v1_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("old.zip");
        let mut w = zip::ZipWriter::new(File::create(&zip).unwrap());
        for i in 0..4u8 {
            w.start_file(format!("f{i}"), zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(&vec![i; 50_000]).unwrap();
        }
        w.finish().unwrap();

        // What 0.1.0 wrote, then its cut after the last file came out.
        let opened = open(&zip).unwrap();
        let out = tmp.path().join("out");
        let mut buf = MAGIC_V1.to_vec();
        buf.extend_from_slice(&opened.tail_start.to_le_bytes());
        put(&mut buf, out.as_os_str().as_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        put(&mut buf, &opened.tail);
        fs::write(sidecar_path(&zip), buf).unwrap();
        let plan = crate::inspect(&zip, None, true).unwrap();
        let last = plan.entries.last().unwrap();
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("f3"), vec![3u8; 50_000]).unwrap();
        File::options()
            .write(true)
            .open(&zip)
            .unwrap()
            .set_len(last.header_start)
            .unwrap();

        let plan = crate::inspect(&zip, None, true).unwrap();
        assert!(plan.resuming);
        assert_eq!(plan.out, out);
        assert_eq!(plan.remaining, 150_000);
        let r = crate::extract(&plan, None, &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(r, crate::Outcome::Done);
        for i in 0..4u8 {
            assert_eq!(fs::read(out.join(format!("f{i}"))).unwrap(), vec![i; 50_000]);
        }
        assert!(!zip.exists());
    }
}
