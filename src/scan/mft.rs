//! Direct NTFS Master File Table reader (Windows, administrator rights required).
//!
//! Instead of asking the file system for every directory, we read the volume's
//! `$MFT` sequentially in large chunks and parse each 1 KiB file record
//! ourselves. One sequential pass over the MFT is far cheaper than millions of
//! directory enumerations, which makes whole-drive scans a matter of seconds.
//!
//! Only the information we need is extracted: in-use/directory flags, the best
//! `$FILE_NAME` (Win32 over POSIX over DOS) with its parent reference, and the
//! size of the unnamed `$DATA` stream. Extension records (used when a file's
//! attributes overflow its base record) are folded into their base record.

use super::Progress;
use crate::tree::{Node, Tree};
use rayon::prelude::*;
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::{Component, Path};
use std::sync::atomic::Ordering;
use std::sync::mpsc::sync_channel;

const ROOT_RECORD: usize = 5;
const CHUNK: usize = 8 << 20;
const REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

const F_IN_USE: u8 = 1;
const F_DIR: u8 = 2;

#[derive(Default)]
struct Rec {
    name: Option<Box<str>>,
    /// Parent directory reference (record number in the low 48 bits, sequence in the high 16).
    parent: u64,
    seq: u16,
    size: u64,
    /// Quality of `name`: 3 = Win32, 2 = POSIX, 1 = DOS 8.3, 0 = none.
    rank: u8,
    flags: u8,
}

/// Attributes found in an extension record, to be merged into its base record.
struct Ext {
    base: usize,
    name: Option<(Box<str>, u64, u8)>,
    size: Option<u64>,
}

struct Parsed {
    base: u64,
    seq: u16,
    flags: u8,
    name: Option<(Box<str>, u64, u8)>,
    size: Option<u64>,
}

pub fn scan(path: &Path, progress: &Progress) -> Result<Tree, String> {
    let (mut letter, mut rest) = split_drive_path(path).ok_or("not a local drive-letter path")?;
    // A SUBST drive is a folder on another drive: read that drive's MFT instead.
    // `path` stays as given, so the tree still shows the SUBST letter.
    for _ in 0..8 {
        let Some(target) = subst_target(letter)? else { break };
        let (l, mut r) = split_drive_path(&target).ok_or("SUBST target is not a local drive-letter path")?;
        r.append(&mut rest);
        (letter, rest) = (l, r);
    }

    let vol = File::open(format!(r"\\.\{letter}:"))
        .map_err(|e| format!("cannot open volume {letter}: (administrator rights needed): {e}"))?;

    // Boot sector.
    let mut boot = vec![0u8; 4096];
    read_exact_at(&vol, &mut boot, 0).map_err(|e| format!("cannot read boot sector: {e}"))?;
    if &boot[3..11] != b"NTFS    " {
        return Err("volume is not NTFS".into());
    }
    let bytes_per_sector = le16(&boot, 0x0B) as u64;
    let spc_raw = boot[0x0D];
    let sectors_per_cluster = if spc_raw <= 0x80 { spc_raw as u64 } else { 1u64 << (256 - spc_raw as u32) };
    let cluster = bytes_per_sector * sectors_per_cluster;
    let mft_lcn = le64(&boot, 0x30);
    let cpr = boot[0x40] as i8;
    let rec_size = if cpr > 0 { cpr as u64 * cluster } else { 1u64 << (-(cpr as i32)) } as usize;
    if cluster == 0 || rec_size < 256 || !CHUNK.is_multiple_of(rec_size) || !(CHUNK as u64).is_multiple_of(cluster) {
        return Err(format!("unsupported NTFS geometry (cluster {cluster}, record {rec_size})"));
    }

    // Record 0 is $MFT itself; its unnamed $DATA run list tells us where the table lives.
    let first_len = (rec_size as u64).div_ceil(cluster) * cluster;
    let mut rec0 = vec![0u8; first_len as usize];
    read_exact_at(&vol, &mut rec0, mft_lcn * cluster).map_err(|e| format!("cannot read $MFT: {e}"))?;
    let rec0 = &mut rec0[..rec_size];
    if &rec0[0..4] != b"FILE" || apply_fixup(rec0).is_none() {
        return Err("$MFT record is corrupt".into());
    }
    let (runs, mft_size) = mft_data_runs(rec0, cluster).ok_or("cannot locate $MFT data runs")?;
    let mapped: u64 = runs.iter().map(|r| r.len).sum();
    if mapped < mft_size {
        return Err("$MFT is too fragmented (attribute list not supported)".into());
    }

    let n = (mft_size / rec_size as u64) as usize;
    progress.mft_total.store(n as u64, Ordering::Relaxed);
    let mut recs: Vec<Rec> = Vec::with_capacity(n);
    recs.resize_with(n, Rec::default);
    let mut exts: Vec<Ext> = Vec::new();

    // Read on one thread, parse on the rayon pool, two buffers in flight.
    let total_bytes = (n as u64 * rec_size as u64).div_ceil(cluster) * cluster;
    let stream = Stream { runs, cluster };
    let read_result: Result<(), String> = std::thread::scope(|s| {
        let (tx, rx) = sync_channel::<std::io::Result<(u64, Vec<u8>)>>(2);
        let (ret_tx, ret_rx) = sync_channel::<Vec<u8>>(3);
        for _ in 0..3 {
            ret_tx.send(vec![0u8; CHUNK]).unwrap();
        }
        let vol = &vol;
        let stream = &stream;
        s.spawn(move || {
            let mut off = 0u64;
            while off < total_bytes {
                if progress.cancelled() {
                    break;
                }
                let Ok(mut buf) = ret_rx.recv() else { break };
                let len = (CHUNK as u64).min(total_bytes - off) as usize;
                let r = stream.read_at(vol, off, &mut buf[..len]);
                let failed = r.is_err();
                if tx.send(r.map(|_| (off, buf))).is_err() || failed {
                    break;
                }
                off += len as u64;
            }
        });

        for msg in rx {
            let (off, mut buf) = msg.map_err(|e| format!("error reading $MFT: {e}"))?;
            let first = (off / rec_size as u64) as usize;
            if first >= n {
                break;
            }
            let count = (CHUNK / rec_size).min(n - first);
            let new_exts: Vec<Ext> = buf[..count * rec_size]
                .par_chunks_mut(rec_size)
                .zip(recs[first..first + count].par_iter_mut())
                .filter_map(|(raw, rec)| {
                    let p = parse_record(raw)?;
                    if p.base == 0 {
                        rec.flags = p.flags;
                        rec.seq = p.seq;
                        if let Some((name, parent, rank)) = p.name {
                            rec.name = Some(name);
                            rec.parent = parent;
                            rec.rank = rank;
                        }
                        rec.size = p.size.unwrap_or(0);
                        None
                    } else if p.name.is_some() || p.size.is_some() {
                        Some(Ext { base: p.base as usize, name: p.name, size: p.size })
                    } else {
                        None
                    }
                })
                .collect();
            exts.extend(new_exts);
            progress.mft_done.store((first + count) as u64, Ordering::Relaxed);
            let _ = ret_tx.send(buf);
        }
        Ok(())
    });
    read_result?;
    if progress.cancelled() {
        return Err("cancelled".into());
    }

    for ext in exts {
        let Some(rec) = recs.get_mut(ext.base) else { continue };
        if rec.flags & F_IN_USE == 0 {
            continue;
        }
        if let Some((name, parent, rank)) = ext.name
            && rank > rec.rank
        {
            rec.name = Some(name);
            rec.parent = parent;
            rec.rank = rank;
        }
        if let Some(size) = ext.size {
            rec.size = size;
        }
    }

    build_tree(recs, path, rest)
}

/// Turns the flat record table into the arena tree rooted at `rest` (path below the drive root).
fn build_tree(mut recs: Vec<Rec>, path: &Path, rest: Vec<String>) -> Result<Tree, String> {
    let n = recs.len();
    if n <= ROOT_RECORD || recs[ROOT_RECORD].flags & (F_IN_USE | F_DIR) != F_IN_USE | F_DIR {
        return Err("root directory record missing".into());
    }

    let parent_of = |i: usize| -> Option<usize> {
        let r = &recs[i];
        if i == ROOT_RECORD || r.flags & F_IN_USE == 0 || r.name.is_none() {
            return None;
        }
        let p = (r.parent & REF_MASK) as usize;
        let pseq = (r.parent >> 48) as u16;
        let pr = recs.get(p)?;
        if pr.flags & (F_IN_USE | F_DIR) != F_IN_USE | F_DIR || (pseq != 0 && pseq != pr.seq) {
            return None;
        }
        Some(p)
    };

    // Child lists in compressed sparse row form.
    let parents: Vec<u32> = (0..n)
        .into_par_iter()
        .map(|i| parent_of(i).map_or(u32::MAX, |p| p as u32))
        .collect();
    let mut start = vec![0u32; n + 1];
    for &p in &parents {
        if p != u32::MAX {
            start[p as usize + 1] += 1;
        }
    }
    for i in 0..n {
        start[i + 1] += start[i];
    }
    let mut fill = start.clone();
    let mut kids = vec![0u32; start[n] as usize];
    for (i, &p) in parents.iter().enumerate() {
        if p != u32::MAX {
            kids[fill[p as usize] as usize] = i as u32;
            fill[p as usize] += 1;
        }
    }
    let children = |r: usize| &kids[start[r] as usize..start[r + 1] as usize];

    // Walk down to the requested folder.
    let mut top = ROOT_RECORD;
    for comp in &rest {
        let want = comp.to_lowercase();
        top = children(top)
            .iter()
            .map(|&c| c as usize)
            .find(|&c| {
                recs[c].flags & F_DIR != 0
                    && recs[c].name.as_deref().is_some_and(|nm| nm.to_lowercase() == want)
            })
            .ok_or_else(|| format!("{comp} not found in MFT"))?;
    }

    let mut tree = Tree::new(path.to_path_buf());
    if top == ROOT_RECORD {
        tree.nodes.reserve(kids.len());
    }
    let mut stack = vec![(top, 0u32)];
    while let Some((rec, idx)) = stack.pop() {
        for &c in children(rec) {
            let c = c as usize;
            let name = recs[c].name.take().unwrap_or_default();
            if recs[c].flags & F_DIR != 0 {
                let child = tree.push(Node::dir(name, idx));
                stack.push((c, child));
            } else {
                tree.push(Node::file(name, idx, recs[c].size));
            }
        }
    }
    Ok(tree)
}

fn parse_record(raw: &mut [u8]) -> Option<Parsed> {
    if &raw[0..4] != b"FILE" {
        return None;
    }
    apply_fixup(raw)?;
    let hdr_flags = le16(raw, 0x16);
    if hdr_flags & 1 == 0 {
        return None;
    }
    let mut flags = F_IN_USE;
    if hdr_flags & 2 != 0 {
        flags |= F_DIR;
    }
    let seq = le16(raw, 0x10);
    let base = le64(raw, 0x20) & REF_MASK;
    let used = (le32(raw, 0x18) as usize).min(raw.len());
    let mut off = le16(raw, 0x14) as usize;

    let mut best: Option<(usize, usize, u64, u8)> = None; // (start, chars, parent, rank)
    let mut size = None;
    while off + 16 <= used {
        let ty = le32(raw, off);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let len = le32(raw, off + 4) as usize;
        if len < 16 || off + len > used {
            break;
        }
        let nonres = raw[off + 8] != 0;
        let attr_name_len = raw[off + 9];
        match ty {
            0x30 if !nonres => {
                let vlen = le32(raw, off + 0x10) as usize;
                let voff = off + le16(raw, off + 0x14) as usize;
                if voff + vlen <= off + len && vlen >= 0x42 {
                    let parent = le64(raw, voff);
                    let chars = raw[voff + 0x40] as usize;
                    let rank = match raw[voff + 0x41] {
                        1 | 3 => 3,
                        0 => 2,
                        _ => 1,
                    };
                    if 0x42 + chars * 2 <= vlen && best.is_none_or(|b| rank > b.3) {
                        best = Some((voff + 0x42, chars, parent, rank));
                    }
                }
            }
            0x80 if attr_name_len == 0 => {
                if nonres {
                    if len >= 0x40 && le64(raw, off + 0x10) == 0 {
                        size = Some(le64(raw, off + 0x30));
                    }
                } else {
                    size = Some(le32(raw, off + 0x10) as u64);
                }
            }
            _ => {}
        }
        off += len;
    }

    let name = best.map(|(start, chars, parent, rank)| {
        let units: Vec<u16> = raw[start..start + chars * 2]
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        (String::from_utf16_lossy(&units).into_boxed_str(), parent, rank)
    });
    Some(Parsed { base, seq, flags, name, size })
}

/// Restores the last two bytes of every 512-byte block from the update sequence array.
fn apply_fixup(raw: &mut [u8]) -> Option<()> {
    let usa_ofs = le16(raw, 4) as usize;
    let usa_cnt = le16(raw, 6) as usize;
    if usa_cnt == 0 || usa_ofs + usa_cnt * 2 > raw.len() {
        return None;
    }
    let usn = [raw[usa_ofs], raw[usa_ofs + 1]];
    for i in 1..usa_cnt {
        let pos = i * 512 - 2;
        if pos + 2 > raw.len() {
            break;
        }
        if raw[pos..pos + 2] != usn {
            return None;
        }
        raw[pos] = raw[usa_ofs + 2 * i];
        raw[pos + 1] = raw[usa_ofs + 2 * i + 1];
    }
    Some(())
}

struct Run {
    /// Byte offset on the volume, `None` for a sparse run.
    disk: Option<u64>,
    /// Byte offset within the stream.
    start: u64,
    len: u64,
}

struct Stream {
    runs: Vec<Run>,
    cluster: u64,
}

impl Stream {
    /// Reads stream bytes `[off, off + buf.len())`. Offsets and lengths are cluster aligned.
    fn read_at(&self, vol: &File, off: u64, buf: &mut [u8]) -> std::io::Result<()> {
        debug_assert!(off.is_multiple_of(self.cluster));
        let mut filled = 0usize;
        for run in &self.runs {
            if filled == buf.len() {
                break;
            }
            let pos = off + filled as u64;
            if pos < run.start || pos >= run.start + run.len {
                continue;
            }
            let piece = ((run.start + run.len - pos) as usize).min(buf.len() - filled);
            let dst = &mut buf[filled..filled + piece];
            match run.disk {
                Some(d) => read_exact_at(vol, dst, d + (pos - run.start))?,
                None => dst.fill(0),
            }
            filled += piece;
        }
        if filled < buf.len() {
            buf[filled..].fill(0);
        }
        Ok(())
    }
}

/// Returns the run list and real size of the unnamed `$DATA` attribute of record 0.
fn mft_data_runs(rec: &[u8], cluster: u64) -> Option<(Vec<Run>, u64)> {
    let used = (le32(rec, 0x18) as usize).min(rec.len());
    let mut off = le16(rec, 0x14) as usize;
    while off + 16 <= used {
        let ty = le32(rec, off);
        if ty == 0xFFFF_FFFF {
            break;
        }
        let len = le32(rec, off + 4) as usize;
        if len < 16 || off + len > used {
            break;
        }
        if ty == 0x80 && rec[off + 9] == 0 && rec[off + 8] != 0 && len >= 0x40 {
            let real_size = le64(rec, off + 0x30);
            let runs_off = off + le16(rec, off + 0x20) as usize;
            let runs = parse_runs(&rec[runs_off..off + len], cluster);
            return Some((runs, real_size));
        }
        off += len;
    }
    None
}

fn parse_runs(data: &[u8], cluster: u64) -> Vec<Run> {
    let mut runs = Vec::new();
    let (mut pos, mut lcn, mut vcn_bytes) = (0usize, 0i64, 0u64);
    while pos < data.len() {
        let h = data[pos];
        if h == 0 {
            break;
        }
        let (ls, os) = ((h & 0x0F) as usize, (h >> 4) as usize);
        pos += 1;
        if ls == 0 || ls > 8 || os > 8 || pos + ls + os > data.len() {
            break;
        }
        let mut length = 0u64;
        for i in 0..ls {
            length |= (data[pos + i] as u64) << (8 * i);
        }
        let disk = if os == 0 {
            None
        } else {
            let mut delta = 0i64;
            for i in 0..os {
                delta |= (data[pos + ls + i] as i64) << (8 * i);
            }
            // Sign-extend.
            let shift = 64 - 8 * os as u32;
            delta = (delta << shift) >> shift;
            lcn += delta;
            Some(lcn as u64 * cluster)
        };
        pos += ls + os;
        let len = length * cluster;
        runs.push(Run { disk, start: vcn_bytes, len });
        vcn_bytes += len;
    }
    runs
}

/// Splits `X:\a\b` into (`X`, [`a`, `b`]).
fn split_drive_path(path: &Path) -> Option<(char, Vec<String>)> {
    let mut comps = path.components();
    let letter = match comps.next()? {
        Component::Prefix(p) => match p.kind() {
            std::path::Prefix::Disk(l) | std::path::Prefix::VerbatimDisk(l) => l as char,
            _ => return None,
        },
        _ => return None,
    };
    let mut rest = Vec::new();
    for c in comps {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(s) => rest.push(s.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    Some((letter.to_ascii_uppercase(), rest))
}

/// Returns the target folder of a SUBST drive, `None` for a local volume,
/// and an error for network drives, whose letters do not map to a local volume.
fn subst_target(letter: char) -> Result<Option<std::path::PathBuf>, String> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    let dev: Vec<u16> = format!("{letter}:\0").encode_utf16().collect();
    let mut target = vec![0u16; 1024];
    let len = unsafe { QueryDosDeviceW(dev.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
    if len == 0 {
        return Err("cannot query drive mapping".into());
    }
    let end = target.iter().position(|&c| c == 0).unwrap_or(target.len());
    let t = String::from_utf16_lossy(&target[..end]);
    if t.contains("LanmanRedirector") || t.contains("Mup") || t.starts_with(r"\??\UNC\") {
        return Err(format!("{letter}: is a network drive"));
    }
    Ok(t.strip_prefix(r"\??\").map(std::path::PathBuf::from))
}

fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

