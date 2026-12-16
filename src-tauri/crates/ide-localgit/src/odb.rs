//! The object database: every object in every published segment, found through an in-memory
//! index built from the segments' own indexes (never by reading objects) when the store opens.

use crate::error::{LgError, Result};
use crate::finding::{Finding, SegmentFault};
use crate::id::{ObjectId, ObjectKind};
use crate::segment::{self, IndexRecord};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
struct Loc {
    segment: u32,
    offset: u64,
    kind: ObjectKind,
    /// Payload bytes the segment has room for here, from `IndexRecord::available` (LH-4.2).
    ///
    /// Carried on the location rather than looked up per read, because this is the only place
    /// the segment's layout was ever in hand: it is known when the index is read and the records
    /// are then dropped. Every read path -- `read`, `info`, `stream`, `read_each` -- gets the
    /// bound for free by going through here, which is what stops a new one being added without.
    available: u64,
}

/// A segment (by number) and the objects to read from it, as (offset, id, available) in file
/// order.
type SegmentObjects = (usize, Vec<(u64, ObjectId, u64)>);

pub struct ObjectDb {
    objects_dir: PathBuf,
    segments: Vec<PathBuf>,
    index: HashMap<ObjectId, Loc>,
    next_seq: u64,
}

/// `seg-00000001.ylseg`: numbered so they list in the order they were written.
fn segment_seq(name: &str) -> Option<u64> {
    name.strip_prefix("seg-")?
        .strip_suffix(".ylseg")?
        .parse()
        .ok()
}

/// How many times a segment that would not open is tried again, and how long between tries.
/// Short on purpose: this is on the open path, and the point is to ride out a virus scanner or
/// a backup reading the file, not to wait out a user who left it open in another program.
const READ_ATTEMPTS: u32 = 3;
const READ_BACKOFF: std::time::Duration = std::time::Duration::from_millis(40);

/// Which kind of unreadable an error is, following `read_strict`'s classification: a format
/// error is damage, anything else is the moment.
fn fault_of(error: &LgError) -> SegmentFault {
    match error {
        LgError::CorruptSegment { .. } | LgError::InvalidFormat(_) => SegmentFault::Corrupt,
        LgError::UnsupportedVersion { .. } => SegmentFault::Unsupported,
        _ => SegmentFault::Unreadable,
    }
}

/// Says which segment an unsupported version was found in, and which way round it is.
fn named_version(segment: String, error: LgError) -> LgError {
    match error {
        // Newer than this build reads: the one case where "update Yavin" is the answer.
        LgError::UnsupportedVersion {
            found, supported, ..
        } if found > supported => LgError::StoreFromNewerVersion {
            segment,
            found,
            supported,
        },
        // Older than this build reads: equally untouched, but "update Yavin" would be the
        // wrong thing to say.
        other => other,
    }
}

/// Reads a segment's index, trying again for a transient failure.
///
/// Corruption does not become readable by asking twice, and a newer format does not become
/// older, so only [`SegmentFault::Unreadable`] is retried.
pub(crate) fn read_index_retrying(path: &Path) -> Result<Vec<IndexRecord>> {
    let mut last = None;
    for attempt in 0..READ_ATTEMPTS {
        match segment::read_index(path) {
            Ok(records) => return Ok(records),
            Err(error) if fault_of(&error) == SegmentFault::Unreadable => {
                if attempt + 1 < READ_ATTEMPTS {
                    std::thread::sleep(READ_BACKOFF);
                }
                last = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    #[expect(
        clippy::expect_used,
        reason = "the loop runs at least once and only reaches here having stored an error"
    )]
    Err(last.expect("an attempt failed"))
}

impl ObjectDb {
    /// Indexes every segment. One that cannot be read is moved to `quarantine` when given
    /// (the writer), or left where it is (a read-only reader); either way it is reported and the
    /// rest of the store stays usable.
    pub fn load(objects_dir: &Path, quarantine: Option<&Path>) -> Result<(ObjectDb, Vec<Finding>)> {
        let mut findings = Vec::new();
        let mut names: Vec<(u64, String)> = Vec::new();
        if objects_dir.exists() {
            for entry in fs::read_dir(objects_dir)? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(seq) = segment_seq(&name) {
                    names.push((seq, name));
                }
            }
        }
        names.sort();
        let mut db = ObjectDb {
            objects_dir: objects_dir.to_path_buf(),
            segments: Vec::new(),
            index: HashMap::new(),
            next_seq: names.last().map(|(seq, _)| seq + 1).unwrap_or(1),
        };
        for (_, name) in names {
            let path = objects_dir.join(&name);
            let read = read_index_retrying(&path);
            match read {
                Ok(records) => db.add(path, &records),
                // Written by a newer Yavin: the open refuses and the file is not touched. A
                // build that cannot read a segment must not take it away from the build that
                // can, and there is nothing for the user to decide -- only Yavin to update.
                // One classification, read once: whether the file moves, whether the open
                // refuses, and what the window is told all come from the same answer.
                Err(error) => match fault_of(&error) {
                    // Written by a newer Yavin: the open refuses and the file is not touched.
                    // A build that cannot read a segment must not take it away from the build
                    // that can, and there is nothing for the user to decide -- only Yavin to
                    // update.
                    SegmentFault::Unsupported => return Err(named_version(name, error)),
                    // Could not be read *now*: left where it is, so closing whatever holds it
                    // and trying again is the fix. Quarantining it instead would make every
                    // ref into it dangle, which the store cannot undo.
                    SegmentFault::Unreadable => return Err(error),
                    SegmentFault::Corrupt => {
                        let quarantined = quarantine.and_then(|dir| {
                            let target = dir.join(format!(
                                "{name}.{}.corrupt",
                                ide_workspace::durable::now_millis()
                            ));
                            fs::create_dir_all(dir).ok()?;
                            fs::rename(&path, &target).ok()?;
                            Some(target.file_name()?.to_string_lossy().into_owned())
                        });
                        findings.push(Finding::UnreadableSegment {
                            segment: name,
                            cause: SegmentFault::Corrupt,
                            reason: error.to_string(),
                            quarantined,
                        });
                    }
                },
            }
        }
        Ok((db, findings))
    }

    fn add(&mut self, path: PathBuf, records: &[IndexRecord]) {
        let segment = self.segments.len() as u32;
        self.segments.push(path);
        for record in records {
            // The first copy wins; a duplicate in a later segment (left by an interrupted
            // compaction or a re-written object) is the same bytes by definition.
            self.index.entry(record.id).or_insert(Loc {
                segment,
                offset: record.offset,
                kind: record.kind,
                available: record.available,
            });
        }
    }

    /// Makes a finished segment's objects visible. Called only once it is durably in place.
    pub(crate) fn publish(&mut self, path: PathBuf, records: &[IndexRecord]) {
        self.add(path, records);
        self.next_seq += 1;
    }

    pub(crate) fn next_segment_name(&self) -> String {
        format!("seg-{:08}.ylseg", self.next_seq)
    }

    pub(crate) fn objects_dir(&self) -> &Path {
        &self.objects_dir
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.index.contains_key(id)
    }

    pub fn kind_of(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.index.get(id).map(|loc| loc.kind)
    }

    pub fn object_count(&self) -> usize {
        self.index.len()
    }

    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// The bytes the segments take on disk.
    pub fn storage_bytes(&self) -> u64 {
        self.segments
            .iter()
            .filter_map(|path| fs::metadata(path).ok())
            .map(|meta| meta.len())
            .sum()
    }

    fn loc(&self, id: &ObjectId) -> Result<(Loc, &Path)> {
        let loc = *self.index.get(id).ok_or(LgError::MissingObject(*id))?;
        Ok((loc, &self.segments[loc.segment as usize]))
    }

    /// An object's kind and payload, re-hashed. Refuses objects over `max_len` bytes.
    pub fn read(&self, id: &ObjectId, max_len: u64) -> Result<(ObjectKind, Vec<u8>)> {
        let (loc, path) = self.loc(id)?;
        crate::fault::failed(crate::fault::FaultPoint::ObjectRead)?;
        segment::read_object_bounded(path, loc.offset, id, max_len, Some(loc.available))
    }

    /// An object's kind and size, from its entry header only.
    pub fn info(&self, id: &ObjectId) -> Result<(ObjectKind, u64)> {
        let (loc, path) = self.loc(id)?;
        segment::entry_info(path, loc.offset)
    }

    /// Copies a (possibly large) object into `out`, checking its hash as it goes.
    pub fn stream(&self, id: &ObjectId, out: &mut impl Write) -> Result<u64> {
        let (loc, path) = self.loc(id)?;
        segment::stream_object(path, loc.offset, id, out)
    }

    /// Every object id, for a full verify.
    pub fn ids(&self) -> impl Iterator<Item = &ObjectId> {
        self.index.keys()
    }

    /// Each segment's file name, and the objects found through it (an object in two segments is
    /// listed under the first, the one reads use). GC's view of what each segment holds.
    pub(crate) fn segments_with_objects(&self) -> Vec<(String, Vec<ObjectId>)> {
        let mut out: Vec<(String, Vec<ObjectId>)> = self
            .segments
            .iter()
            .map(|path| {
                (
                    path.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    Vec::new(),
                )
            })
            .collect();
        for (id, loc) in &self.index {
            out[loc.segment as usize].1.push(*id);
        }
        out
    }

    /// `ids` grouped by the segment they are read from, each group in file order.
    fn by_segment(&self, ids: &[ObjectId]) -> Result<Vec<SegmentObjects>> {
        let mut groups: HashMap<u32, Vec<(u64, ObjectId, u64)>> = HashMap::new();
        for id in ids {
            let loc = self.index.get(id).ok_or(LgError::MissingObject(*id))?;
            groups
                .entry(loc.segment)
                .or_default()
                .push((loc.offset, *id, loc.available));
        }
        let mut out: Vec<SegmentObjects> = groups
            .into_iter()
            .map(|(segment, mut objects)| {
                objects.sort();
                (segment as usize, objects)
            })
            .collect();
        out.sort_by_key(|(segment, _)| *segment);
        Ok(out)
    }

    /// Reads `ids`, one open file per segment and in file order -- each re-hashed, as every
    /// read is -- handing each to `each`.
    pub(crate) fn read_each(
        &self,
        ids: &[ObjectId],
        mut each: impl FnMut(&ObjectId, ObjectKind, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        for (segment, objects) in self.by_segment(ids)? {
            let path = &self.segments[segment];
            let mut file = fs::File::open(path)?;
            for (offset, id, available) in objects {
                // LH-4.2: the room this entry has, not `u64::MAX`. This is the GC copy path, so
                // it reads every object of a segment being compacted -- the one place where a
                // single corrupt length used to be able to ask for an impossible allocation, in
                // the middle of rewriting the store, with nobody watching.
                let (kind, bytes) = segment::read_object_in(
                    path,
                    &mut file,
                    offset,
                    &id,
                    available,
                    Some(available),
                )?;
                each(&id, kind, bytes)?;
            }
        }
        Ok(())
    }

    /// The payload sizes of `ids`, from their entry headers (one open file per segment).
    pub(crate) fn sizes(&self, ids: &[ObjectId]) -> Result<u64> {
        let mut total = 0;
        for (segment, objects) in self.by_segment(ids)? {
            let path = &self.segments[segment];
            let mut file = fs::File::open(path)?;
            for (offset, _, _) in objects {
                total += segment::entry_info_in(path, &mut file, offset)?.1;
            }
        }
        Ok(total)
    }

    /// How many objects of each kind the store holds.
    pub(crate) fn kind_counts(&self) -> [usize; 4] {
        let mut counts = [0usize; 4];
        for loc in self.index.values() {
            let at = match loc.kind {
                ObjectKind::Blob => 0,
                ObjectKind::Tree => 1,
                ObjectKind::Root => 2,
                ObjectKind::Commit => 3,
            };
            counts[at] += 1;
        }
        counts
    }
}

// Windows-only: the one test here needs an exclusive open, which is the only way to make a
// read fail without damaging the file. Gated on the module so the imports are not unused
// elsewhere.
#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// LH-4.1: the retry is what makes "left where it is" a fix rather than a shrug. A segment
    /// held open for a moment -- a virus scanner, a backup -- reads on a later attempt.
    ///
    /// Timed rather than injected: the holder lets go well inside the first back-off, and
    /// there are two more attempts after that, so the margin is wide. On Windows only, because
    /// an exclusive open is the only way to make a read fail without damaging the file.
    #[test]
    fn a_segment_held_open_for_a_moment_is_read_on_a_later_attempt() {
        use std::os::windows::fs::OpenOptionsExt;

        /// Removes the folder on the way out of the test, failing or not (REL-5.6).
        struct Scratch(PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let at = std::env::temp_dir().join(format!("yavin-odb-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&at);
        fs::create_dir_all(&at).unwrap();
        let dir = Scratch(at.clone());
        let path = at.join("seg-00000001.ylseg");
        let mut writer = segment::SegmentWriter::create(&at).unwrap();
        writer.put(ObjectKind::Blob, b"held for a moment").unwrap();
        let records = writer.finish(&at, "seg-00000001.ylseg").unwrap();
        assert_eq!(records.len(), 1);

        // Held with no sharing, then let go: the first attempt fails, a later one succeeds.
        let guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(READ_BACKOFF / 4);
            drop(guard);
        });

        let read = read_index_retrying(&path).expect("read on a later attempt");
        assert_eq!(read.len(), 1);
        drop(dir);
    }
}
