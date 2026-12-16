//! Segment files: immutable containers of many objects.
//!
//! One file per object would mean hundreds of thousands of files (slow on NTFS, slower under
//! antivirus scanning, and a flush per file); a segment holds everything one write transaction
//! adds, written sequentially, synced once and renamed into place once.
//!
//! ```text
//! Header  "YLSEG\0\0\0" version:u32 hash:u32 created_ms:u64 reserved:u64       (32 bytes)
//! Entry*  kind:u8 codec:u8 len:u64 stored_len:u64 bytes[stored_len]            (18 + n)
//! Index   (id[32] offset:u64 kind:u8)*  sorted by id, no repeats               (41 each)
//! Trailer index_offset:u64 count:u64 index_sha256[32] "YLSEGEND"              (56 bytes)
//! ```
//!
//! All integers little-endian. `codec` 0 is raw (the only one in format 1; compression can
//! come later without changing ids, which are over the uncompressed bytes). Readers trust
//! nothing: the index is checked against its hash, and every object read is re-hashed.

use crate::error::{LgError, Result};
use crate::fault::{self, FaultPoint};
use crate::fixed::le_bytes;
use crate::id::{hash_object, ObjectHasher, ObjectId, ObjectKind};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const SEGMENT_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"YLSEG\0\0\0";
const END_MAGIC: &[u8; 8] = b"YLSEGEND";
const HASH_SHA256: u32 = 1;
const HEADER_LEN: u64 = 32;
const TRAILER_LEN: u64 = 56;
const ENTRY_HEADER_LEN: u64 = 18;
/// How much of an object's payload is read, and allocated for, at a time (LH-4.2). The same size
/// `stream_object` already copies in, so the two paths cost the same per read.
const READ_CHUNK: u64 = 64 * 1024;
const RECORD_LEN: u64 = 41;
const CODEC_RAW: u8 = 0;
/// The suffix of every temporary file this crate writes (the one `durable.rs` sweeps).
pub const TEMP_SUFFIX: &str = ".yavin-tmp";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IndexRecord {
    pub id: ObjectId,
    pub offset: u64,
    pub kind: ObjectKind,
    /// Payload bytes there is room for at this offset: to the next entry if there is one, else to
    /// the index (LH-4.2).
    ///
    /// Computed when the index is read, because that is the only place the whole layout is known.
    /// Records are required to be ascending by *id*, and their offsets are in no particular order,
    /// so the neighbour is the smallest offset greater than this one and not the next record.
    ///
    /// It is carried rather than checked here on purpose: checking it would mean reading every
    /// entry header, and `read_index` deliberately reads the header, the trailer and the index and
    /// nothing else, so opening a store stays cheap however many objects it holds. The check
    /// happens where the length is about to be believed.
    pub available: u64,
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes a new segment into `tmp/`, then publishes it into `objects/`. Dropping it without
/// `finish` or `abandon` leaves the temporary file behind -- which is what a crash does, and
/// what the writer's next open sweeps.
pub struct SegmentWriter {
    temp: PathBuf,
    file: BufWriter<File>,
    offset: u64,
    records: Vec<IndexRecord>,
    ids: HashSet<ObjectId>,
    /// Why this writer can no longer be trusted to describe its own file (LH-4.4).
    ///
    /// Set only when a failed entry could not be undone -- the file holds bytes that `offset` and
    /// `records` do not account for, and nothing here can put them back. `finish` then refuses,
    /// because the alternative is writing an index and a trailer that describe a file which is
    /// not the file on disk: a segment that passes its own trailer check and reads as corrupt
    /// object by object, which is far worse than a transaction that failed.
    poisoned: Option<String>,
}

impl SegmentWriter {
    pub fn create(tmp_dir: &Path) -> Result<SegmentWriter> {
        fs::create_dir_all(tmp_dir)?;
        let temp = tmp_dir.join(format!(
            ".seg-{}-{}-{}.ylseg{TEMP_SUFFIX}",
            ide_workspace::durable::now_millis(),
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = BufWriter::new(File::create_new(&temp)?);
        let mut header = Vec::with_capacity(HEADER_LEN as usize);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&SEGMENT_VERSION.to_le_bytes());
        header.extend_from_slice(&HASH_SHA256.to_le_bytes());
        header.extend_from_slice(&(ide_workspace::durable::now_millis() as u64).to_le_bytes());
        header.extend_from_slice(&0u64.to_le_bytes());
        file.write_all(&header)?;
        fault::hit(FaultPoint::SegmentTempCreated);
        Ok(SegmentWriter {
            temp,
            file,
            offset: HEADER_LEN,
            records: Vec::new(),
            ids: HashSet::new(),
            poisoned: None,
        })
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.ids.contains(id)
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    // TODO(LH-4.2, segment format version 2): a checksum over the entry header itself.
    //
    // The bound this change adds makes a corrupt length *harmless* -- the read fails instead of
    // asking for an impossible allocation -- but it cannot make one *detectable*: a length that
    // was corrupted to another plausible value still reads, and the payload hash is then what
    // catches it, after the bytes have been read. A checksum over these 18 bytes would catch it
    // first, and would also distinguish "this header is damaged" from "this object is damaged",
    // which the recovery tooling in LH-8 wants to tell apart.
    //
    // It is not done here, and not left as a zero-valued field either, because there is no room
    // for one: the header is 1 byte of kind, 1 of codec and two 8-byte lengths, exactly the
    // `ENTRY_HEADER_LEN` of 18, with nothing spare. Adding a field widens the header, which no
    // released reader can parse, so it is a `SEGMENT_VERSION` bump with the migration that goes
    // with it -- a change that should arrive on its own and not inside a bounds fix. Version 2's
    // layout: kind (1), codec (1), len (8), stored_len (8), crc32c of the preceding 18 (4), for
    // an `ENTRY_HEADER_LEN` of 22.
    fn entry_header(&mut self, kind: ObjectKind, len: u64) -> Result<u64> {
        let offset = self.offset;
        let mut header = [0u8; ENTRY_HEADER_LEN as usize];
        header[0] = kind as u8;
        header[1] = CODEC_RAW;
        header[2..10].copy_from_slice(&len.to_le_bytes());
        header[10..18].copy_from_slice(&len.to_le_bytes());
        self.file.write_all(&header)?;
        self.offset += ENTRY_HEADER_LEN;
        Ok(offset)
    }

    /// Adds an object held in memory. Returns its id; one already in this segment is not
    /// written twice.
    pub fn put(&mut self, kind: ObjectKind, payload: &[u8]) -> Result<ObjectId> {
        let id = hash_object(kind, payload);
        if self.ids.contains(&id) {
            return Ok(id);
        }
        let offset = self.entry_header(kind, payload.len() as u64)?;
        self.file.write_all(payload)?;
        self.offset += payload.len() as u64;
        // The writer lays entries end to end, so the room for this one is exactly what it wrote.
        self.records.push(IndexRecord {
            id,
            offset,
            kind,
            available: payload.len() as u64,
        });
        self.ids.insert(id);
        if self.records.len() == 2 {
            fault::hit(FaultPoint::SegmentPartlyWritten);
        }
        Ok(id)
    }

    /// Adds a blob of `len` bytes read from `reader`, hashing while it copies (64 KiB at a
    /// time, never the whole content in memory). The id is only known at the end, so a blob
    /// already in this segment still costs its bytes here; they are then left out of the index
    /// (a blob already in an earlier segment is indexed again here: the same bytes, harmless).
    /// Returns its id.
    pub fn put_stream(&mut self, len: u64, reader: &mut impl Read) -> Result<ObjectId> {
        // LH-4.4: an entry that fails partway leaves nothing of itself behind.
        //
        // Every error below -- a source shorter or longer than it declared, a read that fails, a
        // write that fails -- used to return with the header and some payload already in the
        // file, while `self.offset` had been advanced by the header alone and `records` had
        // nothing. The next entry was then written at a position the index did not agree with,
        // and the segment finished successfully while describing objects at the wrong offsets.
        // One unreadable file in a scan was enough.
        //
        // So the entry is written, and put back if it does not complete. Truncating rather than
        // poisoning on sight is deliberate: one file that cannot be read should not abandon a
        // whole transaction's worth of work that was written correctly.
        if let Some(why) = &self.poisoned {
            return Err(LgError::Io(format!(
                "the segment writer is poisoned: {why}"
            )));
        }
        let start = self.offset;
        match self.stream_entry(len, reader) {
            Ok(id) => Ok(id),
            Err(why) => {
                if let Err(undo) = self.rewind_to(start) {
                    // The bytes are in the file and cannot be removed. Say both things: what went
                    // wrong, and why nothing further can be written.
                    let poison = format!("{len} bytes at {start} could not be removed: {undo}");
                    self.poisoned = Some(poison.clone());
                    return Err(LgError::Io(format!(
                        "writing an object failed ({why}), and undoing it failed too ({poison}); \
                         this segment cannot be completed"
                    )));
                }
                Err(why)
            }
        }
    }

    /// Puts the file and the writer's idea of it back to `start`.
    ///
    /// The flush is not optional: `file` is a `BufWriter`, so some of the failed entry may be in
    /// the buffer rather than the file, and `set_len` would leave exactly that part to be written
    /// out later -- past the truncation, at the offset the next entry is about to use.
    fn rewind_to(&mut self, start: u64) -> std::io::Result<()> {
        fault::failed(FaultPoint::SegmentEntryUndone)?;
        self.file.flush()?;
        let file = self.file.get_mut();
        file.set_len(start)?;
        file.seek(SeekFrom::Start(start))?;
        self.offset = start;
        Ok(())
    }

    /// The body of `put_stream`: writes one entry, or fails having written part of one.
    fn stream_entry(&mut self, len: u64, reader: &mut impl Read) -> Result<ObjectId> {
        let offset = self.entry_header(ObjectKind::Blob, len)?;
        let mut hasher = ObjectHasher::new(ObjectKind::Blob, len);
        let mut buffer = vec![0u8; 64 * 1024];
        let mut left = len;
        while left > 0 {
            let want = left.min(buffer.len() as u64) as usize;
            let got = reader.read(&mut buffer[..want])?;
            if got == 0 {
                return Err(LgError::InvalidFormat(format!(
                    "the content ended {left} bytes early"
                )));
            }
            hasher.update(&buffer[..got])?;
            self.file.write_all(&buffer[..got])?;
            left -= got as u64;
        }
        let mut probe = [0u8; 1];
        if reader.read(&mut probe)? != 0 {
            return Err(LgError::InvalidFormat(
                "the content is longer than its declared length".into(),
            ));
        }
        self.offset += len;
        let id = hasher.finish()?;
        if self.ids.insert(id) {
            self.records.push(IndexRecord {
                id,
                offset,
                kind: ObjectKind::Blob,
                available: len,
            });
        }
        Ok(id)
    }

    /// Writes the index and trailer, syncs, checks the result reads back, and renames it into
    /// `objects/<name>`. Only after this returns are its objects durable and may anything
    /// refer to them. On an error the temporary file is removed and nothing is published.
    pub fn finish(mut self, objects_dir: &Path, name: &str) -> Result<Vec<IndexRecord>> {
        // LH-4.4: a poisoned writer does not publish. The index and the trailer are computed from
        // `records` and `offset`, and a poisoned writer is one where the file no longer matches
        // them -- so finishing would produce a segment that passes its own trailer check and is
        // wrong object by object. The temporary file is removed, as on any other failure.
        if let Some(why) = self.poisoned.take() {
            let _ = fs::remove_file(&self.temp);
            return Err(LgError::Io(format!(
                "this segment cannot be completed: {why}"
            )));
        }
        let result = self.write_tail().and_then(|()| {
            let records = read_index(&self.temp)?;
            fs::create_dir_all(objects_dir)?;
            let target = objects_dir.join(name);
            if target.exists() {
                return Err(LgError::Io(format!("{} already exists", target.display())));
            }
            fs::rename(&self.temp, &target)?;
            sync_folder(objects_dir);
            fault::hit(FaultPoint::SegmentRenamed);
            Ok(records)
        });
        if result.is_err() {
            let _ = fs::remove_file(&self.temp);
        }
        result
    }

    fn write_tail(&mut self) -> Result<()> {
        self.records.sort_by_key(|record| record.id);
        let mut index = Vec::with_capacity(self.records.len() * RECORD_LEN as usize);
        for record in &self.records {
            index.extend_from_slice(record.id.as_bytes());
            index.extend_from_slice(&record.offset.to_le_bytes());
            index.push(record.kind as u8);
        }
        let digest = Sha256::digest(&index);
        let mut trailer = Vec::with_capacity(TRAILER_LEN as usize);
        trailer.extend_from_slice(&self.offset.to_le_bytes());
        trailer.extend_from_slice(&(self.records.len() as u64).to_le_bytes());
        trailer.extend_from_slice(&digest);
        trailer.extend_from_slice(END_MAGIC);
        self.file.write_all(&index)?;
        self.file.write_all(&trailer)?;
        self.file.flush()?;
        fault::hit(FaultPoint::SegmentWritten);
        self.file.get_ref().sync_all()?;
        fault::hit(FaultPoint::SegmentSynced);
        Ok(())
    }

    /// Discards the segment: nothing was published.
    pub fn abandon(self) {
        let temp = self.temp.clone();
        drop(self);
        let _ = fs::remove_file(temp);
    }
}

#[cfg(unix)]
fn sync_folder(folder: &Path) {
    if let Ok(dir) = File::open(folder) {
        let _ = dir.sync_all();
    }
}

/// Windows cannot flush a directory through std; the rename itself is atomic on one volume.
#[cfg(not(unix))]
fn sync_folder(_folder: &Path) {}

fn corrupt(path: &Path, detail: impl Into<String>) -> LgError {
    LgError::CorruptSegment {
        segment: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        detail: detail.into(),
    }
}

/// Reads and checks a segment's index: header, trailer, index hash, record order and offsets.
/// Reads 32 + 56 bytes plus the index -- never the objects -- so opening a store is cheap.
pub fn read_index(path: &Path) -> Result<Vec<IndexRecord>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < HEADER_LEN + TRAILER_LEN {
        return Err(corrupt(path, "too short to be a segment"));
    }
    let mut header = [0u8; HEADER_LEN as usize];
    file.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(corrupt(path, "not a segment"));
    }
    let version = u32::from_le_bytes(le_bytes(&header, 8));
    if version != SEGMENT_VERSION {
        return Err(LgError::UnsupportedVersion {
            what: format!("segment {}", path.display()),
            found: version.into(),
            supported: SEGMENT_VERSION.into(),
        });
    }
    if u32::from_le_bytes(le_bytes(&header, 12)) != HASH_SHA256 {
        return Err(corrupt(path, "unknown hash algorithm"));
    }
    file.seek(SeekFrom::Start(len - TRAILER_LEN))?;
    let mut trailer = [0u8; TRAILER_LEN as usize];
    file.read_exact(&mut trailer)?;
    if &trailer[48..56] != END_MAGIC {
        return Err(corrupt(path, "no trailer (an incomplete write?)"));
    }
    let index_offset = u64::from_le_bytes(le_bytes(&trailer, 0));
    let count = u64::from_le_bytes(le_bytes(&trailer, 8));
    let index_len = count
        .checked_mul(RECORD_LEN)
        .ok_or_else(|| corrupt(path, "impossible object count"))?;
    if index_offset < HEADER_LEN || index_offset.checked_add(index_len) != Some(len - TRAILER_LEN) {
        return Err(corrupt(path, "the index does not fit the file"));
    }
    let mut index = vec![0u8; index_len as usize];
    file.seek(SeekFrom::Start(index_offset))?;
    file.read_exact(&mut index)?;
    if Sha256::digest(&index).as_slice() != &trailer[16..48] {
        return Err(corrupt(path, "the index does not match its checksum"));
    }
    let mut records = Vec::with_capacity(count as usize);
    for raw in index.chunks(RECORD_LEN as usize) {
        let record = IndexRecord {
            id: ObjectId::from_bytes(&raw[..32])?,
            offset: u64::from_le_bytes(le_bytes(raw, 32)),
            kind: ObjectKind::from_u8(raw[40]).map_err(|e| corrupt(path, e.to_string()))?,
            // Filled in below, once every offset is known.
            available: 0,
        };
        if record.offset < HEADER_LEN || record.offset + ENTRY_HEADER_LEN > index_offset {
            return Err(corrupt(path, "an object lies outside the segment"));
        }
        if records
            .last()
            .is_some_and(|last: &IndexRecord| last.id >= record.id)
        {
            return Err(corrupt(path, "index out of order"));
        }
        records.push(record);
    }
    // LH-4.2: the room each entry has, now that the whole layout is known. The records are in id
    // order and their offsets are in no order at all, so the neighbour above an entry is found by
    // sorting the offsets rather than by looking at the next record -- getting that wrong would
    // compute a bound from an unrelated entry, which is either uselessly large or wrongly small.
    let mut offsets: Vec<u64> = records.iter().map(|r| r.offset).collect();
    offsets.sort_unstable();
    for record in &mut records {
        // The first offset strictly greater than this one, or the index if this is the last entry.
        let next = offsets
            .get(offsets.partition_point(|&o| o <= record.offset))
            .copied()
            .unwrap_or(index_offset);
        record.available = match room_for_payload(record.offset, next) {
            Some(room) => room,
            // `read_index` has already refused an offset that leaves no room for a header, so
            // this means two entries share an offset, or one sits inside another's header.
            None => return Err(corrupt(path, "two objects overlap")),
        };
    }
    Ok(records)
}

/// The size and kind stored for the object at `offset`, from its entry header only.
pub fn entry_info(path: &Path, offset: u64) -> Result<(ObjectKind, u64)> {
    let mut file = File::open(path)?;
    read_entry_header(path, &mut file, offset, None)
}

/// `entry_info` through a file already open.
pub(crate) fn entry_info_in(
    path: &Path,
    file: &mut File,
    offset: u64,
) -> Result<(ObjectKind, u64)> {
    read_entry_header(path, file, offset, None)
}

/// How many payload bytes could possibly follow the entry header at `offset` in a file of
/// `file_len` bytes (LH-4.2).
///
/// This is the bound that makes a corrupt length harmless. A length is read out of the file and
/// then used to size an allocation, so without a bound derived from the file itself a flipped high
/// bit asks for 16 exabytes -- and `vec![0u8; n]` does not return an error for that, it aborts the
/// process. An abort is not recoverable, not catchable, and takes the user's unsaved work with it,
/// which is a worse outcome than any corruption it was reacting to.
///
/// `None` means the offset leaves no room for even a header, so there is no entry there at all.
fn room_for_payload(offset: u64, file_len: u64) -> Option<u64> {
    file_len.checked_sub(offset)?.checked_sub(ENTRY_HEADER_LEN)
}

/// The header of the entry at `offset`, with its declared length checked against the room the
/// file actually has for it.
///
/// `room` is the tighter bound when the caller knows one -- the space to the next entry, from
/// `IndexRecord::available` -- and the file's own length is used when it does not. Either way the
/// declared length is checked before anything is sized by it.
fn read_entry_header(
    path: &Path,
    file: &mut File,
    offset: u64,
    room: Option<u64>,
) -> Result<(ObjectKind, u64)> {
    let file_len = file.metadata()?.len();
    let available = match room_for_payload(offset, file_len) {
        Some(from_file) => from_file.min(room.unwrap_or(u64::MAX)),
        None => return Err(corrupt(path, format!("no object fits at {offset}"))),
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut header = [0u8; ENTRY_HEADER_LEN as usize];
    file.read_exact(&mut header)
        .map_err(|_| corrupt(path, format!("truncated object at {offset}")))?;
    let kind = ObjectKind::from_u8(header[0]).map_err(|e| corrupt(path, e.to_string()))?;
    if header[1] != CODEC_RAW {
        return Err(corrupt(path, format!("unknown codec {}", header[1])));
    }
    let len = u64::from_le_bytes(le_bytes(&header, 2));
    let stored = u64::from_le_bytes(le_bytes(&header, 10));
    if stored != len {
        return Err(corrupt(
            path,
            "stored length differs from length (raw codec)",
        ));
    }
    // Both lengths are checked, and against the same bound, because both are read from the file
    // and either could have been the one that was corrupted. They are equal under the raw codec,
    // so this is one condition today -- but a codec where they differ is the next format version,
    // and a bound that quietly only covered one of them would be the bug that arrives with it.
    if len > available || stored > available {
        return Err(corrupt(
            path,
            format!(
                "the object at {offset} declares {len} bytes ({stored} stored) and has room for \
                 {available}"
            ),
        ));
    }
    Ok((kind, len))
}

/// Reads one object and checks it hashes to `expected`: stored bytes are never trusted.
/// `max_len` refuses to load anything bigger (use `stream_object` for large blobs).
pub fn read_object(
    path: &Path,
    offset: u64,
    expected: &ObjectId,
    max_len: u64,
) -> Result<(ObjectKind, Vec<u8>)> {
    read_object_bounded(path, offset, expected, max_len, None)
}

/// [`read_object`] with the room the caller knows this entry has (`IndexRecord::available`).
pub fn read_object_bounded(
    path: &Path,
    offset: u64,
    expected: &ObjectId,
    max_len: u64,
    room: Option<u64>,
) -> Result<(ObjectKind, Vec<u8>)> {
    let mut file = File::open(path)?;
    read_object_in(path, &mut file, offset, expected, max_len, room)
}

/// `read_object` through a file already open (many objects of one segment).
pub(crate) fn read_object_in(
    path: &Path,
    file: &mut File,
    offset: u64,
    expected: &ObjectId,
    max_len: u64,
    room: Option<u64>,
) -> Result<(ObjectKind, Vec<u8>)> {
    let (kind, len) = read_entry_header(path, file, offset, room)?;
    if len > max_len {
        return Err(LgError::InvalidFormat(format!(
            "{expected} is {len} bytes, more than the {max_len} asked for"
        )));
    }
    // Grown as the bytes arrive rather than `vec![0u8; len]` in one go (LH-4.2). `len` has been
    // checked against the room the file has for it, so it cannot be absurd any more -- but a
    // segment may legitimately hold a large blob, and a single up-front allocation of a length
    // that merely *fits the file* still asks the allocator for the whole thing before a single
    // byte is known to be readable. Reserving in steps means a truncated file costs one chunk.
    let mut payload: Vec<u8> = Vec::new();
    let mut left = len;
    while left > 0 {
        let want = left.min(READ_CHUNK) as usize;
        let at = payload.len();
        payload.resize(at + want, 0);
        file.read_exact(&mut payload[at..])
            .map_err(|_| LgError::CorruptObject {
                id: *expected,
                detail: "truncated".into(),
            })?;
        left -= want as u64;
    }
    if hash_object(kind, &payload) != *expected {
        return Err(LgError::CorruptObject {
            id: *expected,
            detail: "its bytes do not hash to its id".into(),
        });
    }
    Ok((kind, payload))
}

/// Copies one object into `out` 64 KiB at a time, checking its hash at the end. On a mismatch
/// the caller must discard what was written (the error says so).
pub fn stream_object(
    path: &Path,
    offset: u64,
    expected: &ObjectId,
    out: &mut impl Write,
) -> Result<u64> {
    let mut file = File::open(path)?;
    let (kind, len) = read_entry_header(path, &mut file, offset, None)?;
    let mut hasher = ObjectHasher::new(kind, len);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut left = len;
    while left > 0 {
        let want = left.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..want])
            .map_err(|_| LgError::CorruptObject {
                id: *expected,
                detail: "truncated".into(),
            })?;
        hasher.update(&buffer[..want])?;
        out.write_all(&buffer[..want])?;
        left -= want as u64;
    }
    if hasher.finish()? != *expected {
        return Err(LgError::CorruptObject {
            id: *expected,
            detail: "its bytes do not hash to its id (discard what was read)".into(),
        });
    }
    Ok(len)
}
