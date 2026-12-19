use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use flate2::read::ZlibDecoder;
use pyn_object::{Algorithm, Kind, ObjectId, hash_object};

use crate::Object;
use crate::delta;
use crate::error::{Error, Result, corrupt, io_at};
use crate::util::{Checksummer, checksum};

const IDX_MAGIC: [u8; 4] = [0xff, 0x74, 0x4f, 0x63];

/// How an object is stored inside a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Base(Kind),
    OfsDelta,
    RefDelta,
}

pub(crate) enum Raw {
    Base(Kind),
    Ofs(u64),
    Ref(ObjectId),
}

/// Largest object kept as a delta base, and the bytes each of the two halves of [`Bases`] holds.
const MAX_BASE: usize = 1 << 20;
const BASES_HALF: usize = 8 << 20;

/// Recently resolved delta bases by offset, so that objects next to each other in a chain do not each resolve it all.
#[derive(Default)]
struct Bases {
    new: HashMap<u64, (Kind, Arc<Vec<u8>>)>,
    old: HashMap<u64, (Kind, Arc<Vec<u8>>)>,
    new_bytes: usize,
}

impl Bases {
    fn get(&mut self, offset: u64) -> Option<(Kind, Arc<Vec<u8>>)> {
        if let Some(found) = self.new.get(&offset) {
            return Some(found.clone());
        }
        let (kind, data) = self.old.remove(&offset)?;
        self.put(offset, kind, &data);
        Some((kind, data))
    }

    fn put(&mut self, offset: u64, kind: Kind, data: &Arc<Vec<u8>>) {
        if data.len() > MAX_BASE {
            return;
        }
        if self.new_bytes + data.len() > BASES_HALF {
            self.old = std::mem::take(&mut self.new);
            self.new_bytes = 0;
        }
        if self.new.insert(offset, (kind, data.clone())).is_none() {
            self.new_bytes += data.len();
        }
    }
}

/// A pack file with its version 2 index.
pub struct Pack {
    algorithm: Algorithm,
    pack_path: PathBuf,
    idx_path: PathBuf,
    file: File,
    idx: Vec<u8>,
    /// The pack's trailing checksum, which the index repeats.
    checksum: Vec<u8>,
    count: usize,
    pack_len: u64,
    by_offset: std::sync::OnceLock<HashMap<u64, usize>>,
    bases: Mutex<Bases>,
}

pub(crate) struct PosReader<'a> {
    pub(crate) file: &'a File,
    pub(crate) pos: u64,
}

impl Read for PosReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = read_at(self.file, buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], pos: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, pos)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], pos: u64) -> std::io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, buf, pos)
}

impl Pack {
    /// Opens `<name>.idx` and `<name>.pack` and checks their headers and that both name the same pack checksum.
    pub fn open(idx_path: &Path, algorithm: Algorithm) -> Result<Self> {
        crate::counters::bump(|c| c.pack_opens += 1);
        let pack_path = idx_path.with_extension("pack");
        let idx = std::fs::read(idx_path).map_err(io_at(idx_path))?;
        let hl = algorithm.digest_len();
        let min = 8 + 256 * 4 + 2 * hl;
        if idx.len() < min {
            return Err(corrupt("pack index", "truncated"));
        }
        let truncated = || corrupt("pack index", "truncated");
        if idx.first_chunk::<4>() != Some(&IDX_MAGIC) {
            return Err(Error::Unsupported("pack index version 1".into()));
        }
        let version = word(&idx, 4).ok_or_else(truncated)?;
        if version != 2 {
            return Err(Error::Unsupported(format!("pack index version {version}")));
        }
        let count = word(&idx, 8 + 255 * 4).ok_or_else(truncated)? as usize;
        let fixed = min
            .checked_add(
                count
                    .checked_mul(hl + 8)
                    .ok_or_else(|| corrupt("pack index", "count"))?,
            )
            .ok_or_else(|| corrupt("pack index", "count"))?;
        if idx.len() < fixed {
            return Err(corrupt("pack index", "truncated tables"));
        }
        let mut prev = 0;
        for i in 0..256 {
            let v = word(&idx, 8 + i * 4).ok_or_else(truncated)?;
            if v < prev || v as usize > count {
                return Err(corrupt("pack index", "fan-out table is not monotonic"));
            }
            prev = v;
        }

        let file = File::open(&pack_path).map_err(io_at(&pack_path))?;
        let pack_len = file.metadata().map_err(io_at(&pack_path))?.len();
        let mut header = [0u8; 12];
        read_exact_at(&file, &mut header, 0, &pack_path)?;
        let [p, a, c, k, v0, v1, v2, v3, n0, n1, n2, n3] = header;
        if [p, a, c, k] != *b"PACK" {
            return Err(corrupt("pack", "bad signature"));
        }
        let pack_version = u32::from_be_bytes([v0, v1, v2, v3]);
        if pack_version != 2 && pack_version != 3 {
            return Err(Error::Unsupported(format!("pack version {pack_version}")));
        }
        if u32::from_be_bytes([n0, n1, n2, n3]) as usize != count {
            return Err(corrupt("pack", "object count differs from the index"));
        }
        if pack_len < (12 + hl) as u64 {
            return Err(corrupt("pack", "truncated"));
        }
        let mut trailer = vec![0u8; hl];
        read_exact_at(&file, &mut trailer, pack_len - hl as u64, &pack_path)?;
        if Some(trailer.as_slice()) != pack_checksum(&idx, hl) {
            return Err(corrupt(
                "pack",
                "trailer differs from the index (truncated or replaced)",
            ));
        }
        Ok(Self {
            algorithm,
            pack_path,
            idx_path: idx_path.to_path_buf(),
            file,
            idx,
            checksum: trailer,
            count,
            pack_len,
            by_offset: std::sync::OnceLock::new(),
            bases: Mutex::default(),
        })
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn pack_path(&self) -> &Path {
        &self.pack_path
    }

    pub fn idx_path(&self) -> &Path {
        &self.idx_path
    }

    fn hl(&self) -> usize {
        self.algorithm.digest_len()
    }

    fn ids_start(&self) -> usize {
        8 + 256 * 4
    }

    fn truncated() -> Error {
        corrupt("pack index", "truncated tables")
    }

    fn id_at(&self, i: usize) -> Result<&[u8]> {
        crate::counters::bump(|c| c.id_accesses += 1);
        let s = self.ids_start() + i * self.hl();
        self.idx.get(s..s + self.hl()).ok_or_else(Self::truncated)
    }

    fn crc_at(&self, i: usize) -> Result<u32> {
        word(&self.idx, self.ids_start() + self.count * self.hl() + i * 4)
            .ok_or_else(Self::truncated)
    }

    fn offset_at(&self, i: usize) -> Result<u64> {
        let base = self.ids_start() + self.count * (self.hl() + 4);
        let raw = word(&self.idx, base + i * 4).ok_or_else(Self::truncated)?;
        if raw & 0x8000_0000 == 0 {
            return Ok(u64::from(raw));
        }
        let slot = (raw & 0x7fff_ffff) as usize;
        let large = base + self.count * 4 + slot * 8;
        let tables = self.idx.len().saturating_sub(2 * self.hl());
        self.idx
            .get(..tables)
            .and_then(|t| t.get(large..)?.first_chunk::<8>())
            .map(|b| u64::from_be_bytes(*b))
            .ok_or_else(|| corrupt("pack index", "large offset out of range"))
    }

    /// The fan-out range of ids whose first byte is from `lo` to `hi`.
    fn bucket(&self, lo: u8, hi: u8) -> Result<(usize, usize)> {
        let begin = match lo.checked_sub(1) {
            None => 0,
            Some(before) => {
                word(&self.idx, 8 + usize::from(before) * 4).ok_or_else(Self::truncated)?
            }
        };
        let end = word(&self.idx, 8 + usize::from(hi) * 4).ok_or_else(Self::truncated)?;
        Ok((begin as usize, end as usize))
    }

    /// Position of `id` in the sorted id table.
    fn find(&self, id: &ObjectId) -> Result<Option<usize>> {
        if id.algorithm() != self.algorithm {
            return Ok(None);
        }
        let want = id.as_bytes();
        let Some(&first) = want.first() else {
            return Ok(None);
        };
        let (mut lo, mut hi) = self.bucket(first, first)?;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.id_at(mid)?.cmp(want) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Ok(Some(mid)),
            }
        }
        Ok(None)
    }

    /// Extends a minimum of at least two hex digits using neighboring binary ids in the fan-out bucket; a corrupt
    /// index selects the full hash width.
    pub fn abbreviation_len(&self, id: &ObjectId, minimum: usize) -> usize {
        if id.algorithm() != self.algorithm {
            return minimum;
        }
        self.abbreviation_len_checked(id.as_bytes(), minimum)
            .unwrap_or(2 * self.hl())
    }

    fn abbreviation_len_checked(&self, want: &[u8], minimum: usize) -> Result<usize> {
        let first = *want.first().ok_or_else(Self::truncated)?;
        let (begin, end) = self.bucket(first, first)?;
        let (mut lo, mut hi) = (begin, end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.id_at(mid)? < want {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let mut len = minimum;
        if lo > begin {
            len = len.max(distinguishing_len(want, self.id_at(lo - 1)?));
        }
        let next = lo + usize::from(lo < end && self.id_at(lo)? == want);
        if next < end {
            len = len.max(distinguishing_len(want, self.id_at(next)?));
        }
        Ok(len)
    }

    /// Ids whose hex starts with `prefix` (lowercase hex, possibly odd length), in id order.
    pub fn ids_with_prefix(&self, prefix: &str) -> Result<Vec<ObjectId>> {
        let digits: Vec<u8> = prefix.bytes().filter_map(hex_digit).collect();
        if digits.len() != prefix.len() || digits.len() > 2 * self.hl() {
            return Ok(Vec::new());
        }
        let mut want: Vec<u8> = digits
            .chunks(2)
            .map(|c| match c {
                [hi, lo] => hi << 4 | lo,
                [hi] => hi << 4,
                _ => 0,
            })
            .collect();
        let Some(&first) = want.first() else {
            return (0..self.count).map(|i| self.id(i)).collect();
        };
        let mask = if digits.len() % 2 == 1 { 0xf0 } else { 0xff };
        if let Some(last) = want.last_mut() {
            *last &= mask;
        }
        let order = |id: &[u8]| {
            let mut head = id.get(..want.len()).unwrap_or(id).to_vec();
            if let Some(last) = head.last_mut() {
                *last &= mask;
            }
            head.cmp(&want)
        };
        let hi_byte = if digits.len() == 1 {
            first | 0x0f
        } else {
            first
        };
        let (begin, end) = self.bucket(first, hi_byte)?;
        let start = self.search(begin, end, |id| order(id) == std::cmp::Ordering::Less)?;
        let stop = self.search(begin, end, |id| order(id) != std::cmp::Ordering::Greater)?;
        (start..stop).map(|i| self.id(i)).collect()
    }

    /// The first position in `begin..end` whose id `before` rejects.
    fn search(&self, begin: usize, end: usize, before: impl Fn(&[u8]) -> bool) -> Result<usize> {
        let (mut lo, mut hi) = (begin, end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if before(self.id_at(mid)?) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    fn id(&self, i: usize) -> Result<ObjectId> {
        Ok(ObjectId::from_bytes(self.algorithm, self.id_at(i)?)?)
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        matches!(self.find(id), Ok(Some(_)))
    }

    #[allow(
        clippy::expect_used,
        reason = "open checked that the index holds `count` ids of the digest length"
    )]
    pub fn ids(&self) -> impl Iterator<Item = ObjectId> + '_ {
        crate::counters::bump(|c| c.pack_enumerations += 1);
        (0..self.count).map(|i| self.id(i).expect("id table checked at open"))
    }

    /// The base and the inflated delta of `id` when it is stored as a delta against an object of this pack.
    pub fn stored_delta(&self, id: &ObjectId) -> Result<Option<(ObjectId, Vec<u8>)>> {
        let Some(i) = self.find(id)? else {
            return Ok(None);
        };
        let (raw, body) = self.read_raw(self.offset_at(i)?)?;
        let base = match raw {
            Raw::Base(_) => return Ok(None),
            Raw::Ref(base) => base,
            Raw::Ofs(offset) => {
                let map = self.by_offset.get_or_init(|| {
                    (0..self.count)
                        .filter_map(|j| self.offset_at(j).ok().map(|o| (o, j)))
                        .collect()
                });
                let found = *map
                    .get(&offset)
                    .ok_or_else(|| corrupt("pack", "delta base is not an entry"))?;
                self.id(found)?
            }
        };
        Ok(Some((base, body)))
    }

    fn hash_code(&self) -> [u8; 4] {
        match self.algorithm {
            Algorithm::Sha1 => 1u32,
            Algorithm::Sha256 => 2u32,
        }
        .to_be_bytes()
    }

    fn pack_checksum(&self) -> &[u8] {
        &self.checksum
    }

    /// The `.rev` file: for each pack position in file order, the index position of its object.
    pub fn reverse_index(&self) -> Result<Vec<u8>> {
        let mut order: Vec<(u64, u32)> = Vec::with_capacity(self.count);
        for i in 0..self.count {
            let position =
                u32::try_from(i).map_err(|_| corrupt("pack index", "too many objects"))?;
            order.push((self.offset_at(i)?, position));
        }
        order.sort_unstable();
        let mut out = b"RIDX".to_vec();
        out.extend(1u32.to_be_bytes());
        out.extend(self.hash_code());
        for (_, i) in order {
            out.extend(i.to_be_bytes());
        }
        out.extend(self.pack_checksum());
        let sum = checksum(self.algorithm, &out);
        out.extend(sum);
        Ok(out)
    }

    /// The `.mtimes` file of a cruft pack: one time per object, in index order.
    pub fn mtimes_file(&self, times: &[u32]) -> Vec<u8> {
        let mut out = b"MTME".to_vec();
        out.extend(1u32.to_be_bytes());
        out.extend(self.hash_code());
        for t in times {
            out.extend(t.to_be_bytes());
        }
        out.extend(self.pack_checksum());
        let sum = checksum(self.algorithm, &out);
        out.extend(sum);
        out
    }

    /// How `id` is stored, without resolving deltas.
    pub fn entry_kind(&self, id: &ObjectId) -> Result<Option<EntryKind>> {
        let Some(i) = self.find(id)? else {
            return Ok(None);
        };
        let (raw, _) = self.read_raw(self.offset_at(i)?)?;
        Ok(Some(match raw {
            Raw::Base(k) => EntryKind::Base(k),
            Raw::Ofs(_) => EntryKind::OfsDelta,
            Raw::Ref(_) => EntryKind::RefDelta,
        }))
    }

    /// Reads and fully resolves `id`, verifying its hash.
    pub fn read(&self, id: &ObjectId) -> Result<Option<Object>> {
        crate::counters::bump(|c| c.pack_reads += 1);
        let Some(i) = self.find(id)? else {
            return Ok(None);
        };
        let object = self.read_at(self.offset_at(i)?)?;
        if hash_object(self.algorithm, object.kind, &object.data)? != *id {
            return Err(corrupt(
                "pack",
                format!("object {id} does not match its hash"),
            ));
        }
        Ok(Some(object))
    }

    fn read_at(&self, offset: u64) -> Result<Object> {
        let bases = || self.bases.lock().unwrap_or_else(PoisonError::into_inner);
        let mut chain = Vec::new();
        let mut at = offset;
        let (kind, mut data) = loop {
            if let Some(found) = bases().get(at) {
                break found;
            }
            let (raw, body) = self.read_raw(at)?;
            let base = match raw {
                Raw::Base(kind) => break (kind, Arc::new(body)),
                Raw::Ofs(base) if base >= at => {
                    return Err(corrupt("pack", "delta base is not earlier in the pack"));
                }
                Raw::Ofs(base) => base,
                Raw::Ref(base) => {
                    let i = self.find(&base)?.ok_or(Error::ObjectNotFound(base))?;
                    self.offset_at(i)?
                }
            };
            chain.push((at, body));
            at = base;
            if chain.len() > crate::ingest::MAX_DELTA_DEPTH {
                return Err(corrupt("pack", "delta chain too deep or cyclic"));
            }
        };
        for (above, delta) in chain.iter().rev() {
            bases().put(at, kind, &data);
            data = Arc::new(delta::apply(&data, delta)?);
            at = *above;
        }
        let data = Arc::try_unwrap(data).unwrap_or_else(|shared| shared.to_vec());
        Ok(Object { kind, data })
    }

    /// Parses the entry header at `offset` and inflates its payload (the delta bytes for a delta entry).
    fn read_raw(&self, offset: u64) -> Result<(Raw, Vec<u8>)> {
        if offset < 12 || offset >= self.pack_len.saturating_sub(self.hl() as u64) {
            return Err(corrupt("pack", "entry offset out of range"));
        }
        let mut r = BufReader::with_capacity(
            4096,
            PosReader {
                file: &self.file,
                pos: offset,
            },
        );
        let (raw, size) =
            read_entry_header(&mut r, offset, self.algorithm).map_err(|e| match e {
                Error::Truncated(_) => corrupt("pack", "truncated entry"),
                Error::Read(e) => corrupt("pack", format!("truncated entry: {e}")),
                e => e,
            })?;
        let mut data = Vec::with_capacity(usize::try_from(size.min(64 << 20)).unwrap_or(0));
        ZlibDecoder::new(&mut r)
            .take(size.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|e| corrupt("pack", format!("inflate failed: {e}")))?;
        if data.len() as u64 != size {
            return Err(corrupt(
                "pack",
                "inflated size differs from the entry header",
            ));
        }
        Ok((raw, data))
    }

    /// Checks both file checksums and every entry's CRC32 against the index.
    pub fn verify(&self) -> Result<()> {
        let hl = self.hl();
        let (idx_body, idx_sum) = self
            .idx
            .split_at_checked(self.idx.len().saturating_sub(hl))
            .ok_or_else(Self::truncated)?;
        if checksum(self.algorithm, idx_body) != idx_sum {
            return Err(Error::Checksum { what: "pack index" });
        }
        let mut hasher = Checksummer::new(self.algorithm);
        let body_len = self.pack_len.saturating_sub(hl as u64);
        let mut pos = 0u64;
        let mut buf = vec![0u8; 1 << 16];
        while pos < body_len {
            let n = usize::try_from(body_len - pos).map_or(buf.len(), |n| n.min(buf.len()));
            let chunk = buf.get_mut(..n).ok_or_else(Self::truncated)?;
            read_exact_at(&self.file, chunk, pos, &self.pack_path)?;
            hasher.update(chunk);
            pos += n as u64;
        }
        let mut trailer = vec![0u8; hl];
        read_exact_at(&self.file, &mut trailer, body_len, &self.pack_path)?;
        if hasher.finish() != trailer {
            return Err(Error::Checksum { what: "pack" });
        }

        let mut spans: Vec<(u64, usize)> = Vec::with_capacity(self.count);
        for i in 0..self.count {
            spans.push((self.offset_at(i)?, i));
        }
        spans.sort_unstable();
        for (n, &(start, i)) in spans.iter().enumerate() {
            let end = spans.get(n + 1).map_or(body_len, |s| s.0);
            if end <= start || end > body_len {
                return Err(corrupt("pack", "entry offsets overlap or leave the pack"));
            }
            let len =
                usize::try_from(end - start).map_err(|_| corrupt("pack", "entry too large"))?;
            let mut bytes = vec![0u8; len];
            read_exact_at(&self.file, &mut bytes, start, &self.pack_path)?;
            if crc32fast::hash(&bytes) != self.crc_at(i)? {
                return Err(Error::Checksum { what: "pack entry" });
            }
        }
        Ok(())
    }
}

/// Hex width needed to distinguish two binary ids; identical ids do not extend a prefix.
pub(crate) fn distinguishing_len(a: &[u8], b: &[u8]) -> usize {
    a.iter()
        .zip(b)
        .enumerate()
        .find_map(|(i, (a, b))| (a != b).then(|| i * 2 + if (a ^ b) & 0xf0 == 0 { 2 } else { 1 }))
        .unwrap_or(0)
}

/// Parses the type, size and delta base of the entry that starts at `offset` in a pack.
pub(crate) fn read_entry_header<R: Read>(
    r: &mut R,
    offset: u64,
    algorithm: Algorithm,
) -> Result<(Raw, u64)> {
    let io = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            Error::Truncated("pack entry")
        } else {
            Error::Read(e)
        }
    };
    let mut byte = [0u8; 1];
    r.read_exact(&mut byte).map_err(io)?;
    let type_bits = (byte[0] >> 4) & 7;
    let mut size = u64::from(byte[0] & 0x0f);
    let mut shift = 4;
    let mut b = byte[0];
    while b & 0x80 != 0 {
        r.read_exact(&mut byte).map_err(io)?;
        b = byte[0];
        if shift > 57 {
            return Err(corrupt("pack", "entry size overflow"));
        }
        size |= u64::from(b & 0x7f) << shift;
        shift += 7;
    }
    let raw = match type_bits {
        1 => Raw::Base(Kind::Commit),
        2 => Raw::Base(Kind::Tree),
        3 => Raw::Base(Kind::Blob),
        4 => Raw::Base(Kind::Tag),
        6 => {
            r.read_exact(&mut byte).map_err(io)?;
            let mut c = byte[0];
            let mut back = u64::from(c & 0x7f);
            while c & 0x80 != 0 {
                r.read_exact(&mut byte).map_err(io)?;
                c = byte[0];
                back = back
                    .checked_add(1)
                    .and_then(|v| v.checked_mul(128))
                    .ok_or_else(|| corrupt("pack", "offset overflow"))?
                    + u64::from(c & 0x7f);
            }
            Raw::Ofs(
                offset
                    .checked_sub(back)
                    .filter(|b| *b < offset)
                    .ok_or_else(|| corrupt("pack", "delta base before the pack"))?,
            )
        }
        7 => {
            let mut raw_id = vec![0u8; algorithm.digest_len()];
            r.read_exact(&mut raw_id).map_err(io)?;
            Raw::Ref(ObjectId::from_bytes(algorithm, &raw_id)?)
        }
        t => return Err(corrupt("pack", format!("unknown entry type {t}"))),
    };
    Ok((raw, size))
}

/// The big-endian word at `at`, if `buf` holds it.
fn word(buf: &[u8], at: usize) -> Option<u32> {
    buf.get(at..)?
        .first_chunk::<4>()
        .map(|b| u32::from_be_bytes(*b))
}

/// The pack checksum an index carries just before its own.
fn pack_checksum(idx: &[u8], hl: usize) -> Option<&[u8]> {
    let end = idx.len().checked_sub(hl)?;
    idx.get(end.checked_sub(hl)?..end)
}

fn read_exact_at(file: &File, buf: &mut [u8], mut pos: u64, path: &Path) -> Result<()> {
    let mut done = 0;
    while let Some(rest) = buf.get_mut(done..).filter(|r| !r.is_empty()) {
        let n = read_at(file, rest, pos).map_err(io_at(path))?;
        if n == 0 {
            return Err(corrupt("pack", "unexpected end of file"));
        }
        done += n;
        pos += n as u64;
    }
    Ok(())
}

fn hex_digit(b: u8) -> Option<u8> {
    char::from(b)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_truncated_entry_header_fails_cleanly() {
        // ofs-delta of size 5 whose base is 256 bytes back; ref-delta of size 5
        let ofs = [0xe5u8, 0x00, 0x81, 0x00];
        assert!(matches!(
            read_entry_header(&mut &ofs[..], 1000, Algorithm::Sha1),
            Ok((Raw::Ofs(744), 5))
        ));
        let mut refd = vec![0x75u8];
        refd.extend([0xab; 20]);
        assert!(matches!(
            read_entry_header(&mut &refd[..], 1000, Algorithm::Sha1),
            Ok((Raw::Ref(_), 5))
        ));
        for entry in [&ofs[..], &refd[..]] {
            for n in 0..entry.len() {
                assert!(read_entry_header(&mut &entry[..n], 1000, Algorithm::Sha1).is_err());
            }
        }
    }

    #[test]
    fn a_pack_index_shorter_than_its_tables_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let idx = dir.path().join("p.idx");
        let mut bytes = IDX_MAGIC.to_vec();
        bytes.extend(2u32.to_be_bytes());
        bytes.extend((0..256).flat_map(|_| 1000u32.to_be_bytes()));
        bytes.extend([0; 40]);
        std::fs::write(&idx, &bytes).unwrap();
        assert!(Pack::open(&idx, Algorithm::Sha1).is_err());
        for n in 0..bytes.len() {
            std::fs::write(&idx, &bytes[..n]).unwrap();
            assert!(Pack::open(&idx, Algorithm::Sha1).is_err());
        }
    }
}
