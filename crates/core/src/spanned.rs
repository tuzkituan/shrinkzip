//! Rewrites the index of a split archive (`name.z01` … `name.zip`) for the parts read as one stream.
//!
//! In such an archive every offset counts from the start of the part it points into, and records
//! name that part by number. The zip crate refuses them. Here each entry's offset becomes an offset
//! in the joined stream and every part number becomes 0, so the result reads as a plain zip64 zip.

use anyhow::{Context, Result, bail, ensure};

use crate::parts::Parts;

const CDH: u64 = 0x0201_4b50;
const EOCD: u64 = 0x0605_4b50;
const LOC64: u64 = 0x0706_4b50;
const EOCD64: u64 = 0x0606_4b50;
const MAX16: u64 = 0xFFFF;
const MAX32: u64 = 0xFFFF_FFFF;

fn read(parts: &Parts, pos: u64, n: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0; n];
    let mut at = 0;
    while at < n {
        let got = parts.read_at(pos + at as u64, &mut buf[at..])?;
        ensure!(got > 0, "the split zip ends early");
        at += got;
    }
    Ok(buf)
}

fn u16_at(b: &[u8], at: usize) -> u64 {
    u16::from_le_bytes([b[at], b[at + 1]]) as u64
}

fn u32_at(b: &[u8], at: usize) -> u64 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as u64
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Where the index starts in the joined stream, and the rewritten index (directory and end records).
pub fn flatten(parts: &Parts) -> Result<(u64, Vec<u8>)> {
    let last = parts.paths.len() - 1;
    let disk_start = |d: u64| -> Result<u64> {
        ensure!(
            (d as usize) <= last,
            "the split zip refers to part {} of {}",
            d + 1,
            last + 1
        );
        Ok(parts.start(d as usize))
    };

    // The end record sits at the end of the last part, before a comment of up to 64 KB.
    let total = parts.total();
    let window = (parts.lens[last]).min(22 + 0xFFFF);
    let tail = read(parts, total - window, window as usize)?;
    let eocd = (0..=tail.len().saturating_sub(22))
        .rev()
        .find(|&i| u32_at(&tail, i) == EOCD)
        .context("not a zip file: no end record in the last part")?;
    let e = &tail[eocd..];
    let (mut cd_disk, mut entries, mut cd_size, mut cd_off) =
        (u16_at(e, 6), u16_at(e, 10), u32_at(e, 12), u32_at(e, 16));
    if cd_disk == MAX16 || entries == MAX16 || cd_size == MAX32 || cd_off == MAX32 {
        let loc_pos = total - window + eocd as u64 - 20;
        let loc = read(parts, loc_pos, 20)?;
        ensure!(u32_at(&loc, 0) == LOC64, "the zip64 end record is missing");
        let e64_pos = disk_start(u32_at(&loc, 4))? + u64_at(&loc, 8);
        let e64 = read(parts, e64_pos, 56)?;
        ensure!(u32_at(&e64, 0) == EOCD64, "the zip64 end record is damaged");
        cd_disk = u32_at(&e64, 20);
        entries = u64_at(&e64, 32);
        cd_size = u64_at(&e64, 40);
        cd_off = u64_at(&e64, 48);
    }
    let cd_start = disk_start(cd_disk)? + cd_off;
    let cd = read(parts, cd_start, cd_size as usize)?;

    let mut out = Vec::with_capacity(cd.len() + 256);
    let mut at = 0;
    let mut n = 0u64;
    while at + 46 <= cd.len() && u32_at(&cd, at) == CDH {
        let h = &cd[at..];
        let (name_len, extra_len, comment_len) =
            (u16_at(h, 28) as usize, u16_at(h, 30) as usize, u16_at(h, 32) as usize);
        let len = 46 + name_len + extra_len + comment_len;
        ensure!(at + len <= cd.len(), "the zip index is damaged");
        let (mut csize, mut usize_, mut offset, mut disk) =
            (u32_at(h, 20), u32_at(h, 24), u32_at(h, 42), u16_at(h, 34));
        // Keep every extra field but the zip64 one, whose values are read here and written anew.
        let mut extras = Vec::new();
        let mut x = &h[46 + name_len..46 + name_len + extra_len];
        while x.len() >= 4 {
            let (id, size) = (u16_at(x, 0), u16_at(x, 2) as usize);
            let body = x.get(4..4 + size).context("the zip index is damaged")?;
            if id == 1 {
                let mut v = body;
                let mut next = |cond: bool, width: usize| -> Option<u64> {
                    if !cond || v.len() < width {
                        return None;
                    }
                    let r = if width == 8 { u64_at(v, 0) } else { u32_at(v, 0) };
                    v = &v[width..];
                    Some(r)
                };
                usize_ = next(usize_ == MAX32, 8).unwrap_or(usize_);
                csize = next(csize == MAX32, 8).unwrap_or(csize);
                offset = next(offset == MAX32, 8).unwrap_or(offset);
                disk = next(disk == MAX16, 4).unwrap_or(disk);
            } else {
                extras.extend_from_slice(&x[..4 + size]);
            }
            x = &x[4 + size..];
        }
        let abs = disk_start(disk)? + offset;

        let mut z64 = Vec::new();
        let mut field = |v: u64| -> u32 {
            if v >= MAX32 {
                z64.extend_from_slice(&v.to_le_bytes());
                MAX32 as u32
            } else {
                v as u32
            }
        };
        let (u, c, o) = (field(usize_), field(csize), field(abs));
        if !z64.is_empty() {
            let mut f = vec![1, 0];
            f.extend_from_slice(&(z64.len() as u16).to_le_bytes());
            f.extend_from_slice(&z64);
            extras.splice(0..0, f);
        }
        ensure!(extras.len() <= 0xFFFF, "the zip index is damaged");
        let mut rec = h[..46].to_vec();
        rec[20..24].copy_from_slice(&c.to_le_bytes());
        rec[24..28].copy_from_slice(&u.to_le_bytes());
        rec[30..32].copy_from_slice(&(extras.len() as u16).to_le_bytes());
        rec[34..36].copy_from_slice(&0u16.to_le_bytes());
        rec[42..46].copy_from_slice(&o.to_le_bytes());
        out.extend_from_slice(&rec);
        out.extend_from_slice(&h[46..46 + name_len]);
        out.extend_from_slice(&extras);
        out.extend_from_slice(&h[46 + name_len + extra_len..len]);
        at += len;
        n += 1;
    }
    if n != entries {
        bail!("the zip index lists {entries} files but holds {n}");
    }

    // zip64 end record, its locator and the classic end record, all on part 0.
    let new_size = out.len() as u64;
    let e64_pos = cd_start + new_size;
    out.extend_from_slice(&(EOCD64 as u32).to_le_bytes());
    out.extend_from_slice(&44u64.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&new_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&(LOC64 as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&e64_pos.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(EOCD as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    let n16 = n.min(MAX16) as u16;
    out.extend_from_slice(&n16.to_le_bytes());
    out.extend_from_slice(&n16.to_le_bytes());
    out.extend_from_slice(&(new_size.min(MAX32) as u32).to_le_bytes());
    out.extend_from_slice(&(cd_start.min(MAX32) as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok((cd_start, out))
}
