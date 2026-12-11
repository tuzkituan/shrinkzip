//! Reading a zip whose tail has been cut away, and the sidecar that makes that possible.
//!
//! Before the first cut, the bytes after the last entry's data (the central directory) are saved
//! to `<zip>.shrinkzip` along with the output folder and symlink targets. Later reads go through
//! [`Virtual`]: the zip as it is now, zeros where it was cut, then the saved tail.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zip::ZipArchive;

const MAGIC: &[u8; 8] = b"SHRZIP01";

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
    file: File,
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
            let max = buf.len().min((self.tail_start - self.pos) as usize);
            self.file.seek(SeekFrom::Start(self.pos))?;
            match self.file.read(&mut buf[..max])? {
                // Past the cut: these bytes are gone and never read for a remaining entry.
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
    /// Where the entries' data ends; everything from here on is the index.
    pub tail_start: u64,
    /// The sidecar's contents when resuming.
    pub saved: Option<Saved>,
}

pub fn open(zip: &Path) -> Result<Opened> {
    let side = sidecar_path(zip);
    if side.exists() {
        let (saved, tail_start, tail) = read_sidecar(&side)?;
        let file = File::open(zip).with_context(|| format!("can't open {}", zip.display()))?;
        let v = Virtual {
            file,
            tail_start,
            tail,
            pos: 0,
        };
        let archive = ZipArchive::new(v).context("the saved zip index is damaged")?;
        return Ok(Opened {
            archive,
            tail_start,
            saved: Some(saved),
        });
    }
    let mut file = File::open(zip).with_context(|| format!("can't open {}", zip.display()))?;
    let len = file.metadata()?.len();
    // First pass on the plain file, to find where the entries' data ends.
    let mut plain = ZipArchive::new(&mut file).context("not a zip file, or it is damaged")?;
    let mut end = 0;
    for i in 0..plain.len() {
        let f = plain.by_index_raw(i)?;
        let data = f.data_start().context("entry without data offset")?;
        end = end.max(data + f.compressed_size());
    }
    if plain.is_empty() {
        end = len.min(plain.central_directory_start());
    }
    drop(plain);
    if end > len {
        bail!("the zip is cut short (an entry runs past the end of the file)");
    }
    let mut tail = vec![0; (len - end) as usize];
    file.seek(SeekFrom::Start(end))?;
    file.read_exact(&mut tail)?;
    let v = Virtual {
        file,
        tail_start: end,
        tail,
        pos: 0,
    };
    let archive = ZipArchive::new(v)?;
    Ok(Opened {
        archive,
        tail_start: end,
        saved: None,
    })
}

fn put(buf: &mut Vec<u8>, b: &[u8]) {
    buf.extend_from_slice(&(b.len() as u64).to_le_bytes());
    buf.extend_from_slice(b);
}

/// Writes the sidecar atomically and syncs it, before the zip is first cut.
pub fn write_sidecar(zip: &Path, saved: &Saved, tail_start: u64) -> Result<()> {
    let mut tail = Vec::new();
    let mut f = File::open(zip)?;
    f.seek(SeekFrom::Start(tail_start))?;
    f.read_to_end(&mut tail)?;
    let mut buf = MAGIC.to_vec();
    buf.extend_from_slice(&tail_start.to_le_bytes());
    put(&mut buf, saved.out.as_os_str().as_bytes());
    buf.extend_from_slice(&(saved.links.len() as u64).to_le_bytes());
    for (p, t) in &saved.links {
        put(&mut buf, p.as_os_str().as_bytes());
        put(&mut buf, t.as_os_str().as_bytes());
    }
    put(&mut buf, &tail);
    let side = sidecar_path(zip);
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

fn read_sidecar(side: &Path) -> Result<(Saved, u64, Vec<u8>)> {
    let buf = fs::read(side).with_context(|| format!("can't read {}", side.display()))?;
    let mut r = Fields { buf: &buf, at: 0 };
    if r.take(8)? != MAGIC {
        bail!("{} is not a Shrinkzip file", side.display());
    }
    let tail_start = r.num()?;
    let out = r.path()?;
    let mut links = Vec::new();
    for _ in 0..r.num()? {
        links.push((r.path()?, r.path()?));
    }
    let tail = r.bytes()?.to_vec();
    Ok((Saved { out, links }, tail_start, tail))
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
