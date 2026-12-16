// LH-4.4: a streamed entry that fails partway leaves nothing of itself behind.
//
// `put_stream` writes an 18-byte entry header, then copies the payload 64 KiB at a time while
// hashing it. Every error on that path -- a source shorter or longer than it declared, a read that
// fails -- used to return with the header and some payload already in the file, while `offset`
// had been advanced by the header alone and `records` held nothing at all.
//
// The next entry was then written at a position the index did not agree with, and `finish`
// succeeded. The result is the bad kind of broken: a segment that passes its own trailer check
// and reads as corrupt object by object, which is far worse than a transaction that simply
// failed. One unreadable file in a scan was enough to produce it.
//
// So these tests are about what survives a failure, not about the failure itself: the objects
// written before the bad one, and whether the segment can still be finished and read.

use ide_localgit::segment::{self, SegmentWriter};
use ide_localgit::ObjectKind;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// A reader that hands over `gives` bytes and then stops, whatever it was asked for.
struct Short {
    gives: usize,
}

impl Read for Short {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.gives.min(buf.len());
        self.gives -= n;
        buf[..n].fill(b'x');
        Ok(n)
    }
}

/// A reader that never runs out, so a declared length is always shorter than the content.
struct Endless;

impl Read for Endless {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        buf.fill(b'y');
        Ok(buf.len())
    }
}

/// A reader that fails after `ok` bytes, as a file on a failing disk would.
struct Fails {
    ok: usize,
}

impl Read for Fails {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ok == 0 {
            return Err(io::Error::other("the device said no"));
        }
        let n = self.ok.min(buf.len());
        self.ok -= n;
        buf[..n].fill(b'z');
        Ok(n)
    }
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "yavin-segwriter-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(dir.join("objects")).unwrap();
        Fixture { dir }
    }
    fn tmp(&self) -> PathBuf {
        self.dir.join("tmp")
    }
    fn objects(&self) -> PathBuf {
        self.dir.join("objects")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Reads every object named back out of a finished segment, and says whether each is what it
/// should be. The point of the whole change is that this still works after a failed entry.
fn reads_back(
    path: &Path,
    records: &[segment::IndexRecord],
    expected: &[(&[u8], ide_localgit::ObjectId)],
) {
    for (payload, id) in expected {
        let record = records
            .iter()
            .find(|r| r.id == *id)
            .unwrap_or_else(|| panic!("object {id:?} is in the finished segment's index"));
        let got = segment::read_object(path, record.offset, id, u64::MAX).unwrap_or_else(|why| {
            panic!(
                "object {id:?} does not read back at its recorded offset {}: {why}",
                record.offset
            )
        });
        assert_eq!(&got.1[..], *payload, "object {id:?} reads back as itself");
    }
}

/// The core claim, in the shape the issue names: a source shorter than it declared.
#[test]
fn a_source_shorter_than_declared_leaves_the_segment_finishable() {
    let f = Fixture::new("short");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();

    // Two good objects, which must survive what follows.
    let first = writer.put(ObjectKind::Blob, b"before one").unwrap();
    let second = writer.put(ObjectKind::Blob, b"before two").unwrap();

    // 200 KiB declared, 100 KiB delivered: more than one 64 KiB chunk written before it stops,
    // so there really are payload bytes in the file to put back and not merely a header.
    let why = writer
        .put_stream(200 * 1024, &mut Short { gives: 100 * 1024 })
        .expect_err("a short source is refused");
    assert!(
        why.to_string().contains("ended") && why.to_string().contains("early"),
        "it says what was wrong with the source: {why}"
    );

    // A third object after the failure. This is the one that used to land at an offset the index
    // disagreed with, and it is why the test does not stop at the error.
    let third = writer.put(ObjectKind::Blob, b"after the failure").unwrap();

    let records = writer
        .finish(&f.objects(), "seg-short.ylseg")
        .expect("the segment still finishes");
    assert_eq!(records.len(), 3, "three objects, and nothing of the fourth");

    reads_back(
        &f.objects().join("seg-short.ylseg"),
        &records,
        &[
            (b"before one", first),
            (b"before two", second),
            (b"after the failure", third),
        ],
    );
}

#[test]
fn a_source_longer_than_declared_leaves_the_segment_finishable() {
    let f = Fixture::new("long");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    let first = writer.put(ObjectKind::Blob, b"before").unwrap();

    let why = writer
        .put_stream(70 * 1024, &mut Endless)
        .expect_err("a source longer than its length is refused");
    assert!(
        why.to_string().contains("longer than its declared length"),
        "it says what was wrong: {why}"
    );

    let after = writer.put(ObjectKind::Blob, b"after").unwrap();
    let records = writer.finish(&f.objects(), "seg-long.ylseg").unwrap();
    assert_eq!(records.len(), 2);
    reads_back(
        &f.objects().join("seg-long.ylseg"),
        &records,
        &[(b"before", first), (b"after", after)],
    );
}

#[test]
fn a_read_that_fails_partway_leaves_the_segment_finishable() {
    // Not a content-length disagreement but an I/O error, which takes a different branch out of
    // the copy loop and used to leave the same mess.
    let f = Fixture::new("ioerror");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    let first = writer.put(ObjectKind::Blob, b"before").unwrap();

    let why = writer
        .put_stream(300 * 1024, &mut Fails { ok: 80 * 1024 })
        .expect_err("a failing read is refused");
    assert!(
        why.to_string().contains("the device said no"),
        "the underlying error is passed on rather than renamed: {why}"
    );

    let after = writer.put(ObjectKind::Blob, b"after").unwrap();
    let records = writer.finish(&f.objects(), "seg-io.ylseg").unwrap();
    assert_eq!(records.len(), 2);
    reads_back(
        &f.objects().join("seg-io.ylseg"),
        &records,
        &[(b"before", first), (b"after", after)],
    );
}

/// The file is exactly as long as the writer thinks it is, which is the invariant the index's
/// offsets depend on. Asserted on the bytes rather than only through a successful read, because
/// a read can succeed on a file with junk on the end.
///
/// The comparison is between two *failures*, not between before and after one. `file` is a
/// `BufWriter`, so until something flushes it the file on disk is shorter than the writer's
/// `offset` -- measuring first and failing second compares a length nobody had written yet
/// against a length that has been flushed. (The first version of this test did exactly that and
/// read 0 against 53, which is how the point got noticed.) A failed `put_stream` flushes as part
/// of undoing itself, so two of them are comparable.
#[test]
fn the_file_is_put_back_to_its_length_before_the_failed_entry() {
    let f = Fixture::new("length");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    writer.put(ObjectKind::Blob, b"one").unwrap();

    let temp = fs::read_dir(f.tmp())
        .unwrap()
        .flatten()
        .next()
        .expect("the writer has a temporary file")
        .path();

    // The first failure flushes and rewinds, so this is the length of everything written so far.
    writer
        .put_stream(150 * 1024, &mut Short { gives: 90 * 1024 })
        .expect_err("refused");
    let settled = fs::metadata(&temp).unwrap().len();
    assert!(
        settled > 0,
        "the segment header and the first object are on disk"
    );

    // A second failure, bigger than the first, must leave the file at exactly that length. If
    // either the truncation or the seek were missing, this grows.
    writer
        .put_stream(400 * 1024, &mut Short { gives: 300 * 1024 })
        .expect_err("refused");
    assert_eq!(
        fs::metadata(&temp).unwrap().len(),
        settled,
        "the failed entry's header and payload are gone from the file, not merely unindexed"
    );

    // And the writer still works afterwards, at the right offset.
    let after = writer.put(ObjectKind::Blob, b"two").unwrap();
    let records = writer.finish(&f.objects(), "seg-length.ylseg").unwrap();
    reads_back(
        &f.objects().join("seg-length.ylseg"),
        &records,
        &[(b"two", after)],
    );
}

/// Several failures in a row, and a good object between each. A rewind that worked once but left
/// the file position wrong would show up here and nowhere else.
#[test]
fn repeated_failures_do_not_accumulate() {
    let f = Fixture::new("repeat");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    let mut expected: Vec<(Vec<u8>, ide_localgit::ObjectId)> = Vec::new();
    for round in 0..5u8 {
        let payload = vec![round; 64];
        let id = writer.put(ObjectKind::Blob, &payload).unwrap();
        expected.push((payload, id));
        writer
            .put_stream(80 * 1024, &mut Short { gives: 70 * 1024 })
            .expect_err("refused");
    }
    let records = writer.finish(&f.objects(), "seg-repeat.ylseg").unwrap();
    assert_eq!(
        records.len(),
        5,
        "five good objects, no remains of the five bad"
    );
    let path = f.objects().join("seg-repeat.ylseg");
    let as_refs: Vec<(&[u8], ide_localgit::ObjectId)> =
        expected.iter().map(|(p, id)| (&p[..], *id)).collect();
    reads_back(&path, &records, &as_refs);
}

/// An entry that succeeds after one that failed is still readable at the offset the index gives
/// for it -- which is the specific thing that used to be wrong, stated as its own test rather
/// than inferred from the others passing.
#[test]
fn the_entry_after_a_failure_is_at_the_offset_the_index_says() {
    let f = Fixture::new("offsets");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    writer.put(ObjectKind::Blob, b"first").unwrap();
    writer
        .put_stream(128 * 1024, &mut Short { gives: 64 * 1024 })
        .expect_err("refused");
    let after = writer.put(ObjectKind::Blob, b"second").unwrap();
    let records = writer.finish(&f.objects(), "seg-offsets.ylseg").unwrap();

    let record = records
        .iter()
        .find(|r| r.id == after)
        .expect("the object written after the failure is indexed");
    let path = f.objects().join("seg-offsets.ylseg");
    // Read it by its recorded offset rather than by id, so the offset itself is what is checked.
    let (kind, bytes) = segment::read_object(&path, record.offset, &after, u64::MAX)
        .unwrap_or_else(|why| {
            panic!(
                "the recorded offset {} does not hold this object: {why}",
                record.offset
            )
        });
    assert_eq!(kind, ObjectKind::Blob);
    assert_eq!(&bytes[..], b"second");
}

/// The fallback: when a failed entry cannot be put back, the writer refuses to finish.
///
/// This is the case the whole design turns on. Truncating is the normal answer -- one unreadable
/// file should not abandon a transaction's worth of correct work -- but if the truncation itself
/// fails, the file holds bytes that `offset` and `records` do not account for and nothing here
/// can remove them. Finishing would then write an index and a trailer describing a file that is
/// not the file on disk: a segment that passes its own trailer check and reads as corrupt object
/// by object. That is strictly worse than a transaction that failed, so it refuses.
///
/// Reached through the crate's fault injection, which is the only way: a `set_len` that fails is
/// not something a test can arrange with real files.
#[test]
fn a_failed_undo_poisons_the_writer_and_finish_refuses() {
    let f = Fixture::new("poison");
    let mut writer = SegmentWriter::create(&f.tmp()).unwrap();
    writer.put(ObjectKind::Blob, b"before").unwrap();

    ide_localgit::fault::arm_error(ide_localgit::fault::FaultPoint::SegmentEntryUndone);
    let why = writer
        .put_stream(100 * 1024, &mut Short { gives: 40 * 1024 })
        .expect_err("refused");
    let text = why.to_string();
    // It says both things: what went wrong, and that the undo went wrong too. Either alone sends
    // the reader looking in the wrong place.
    assert!(
        text.contains("ended") || text.contains("early"),
        "the original failure is named: {text}"
    );
    assert!(
        text.contains("could not be removed"),
        "and so is the failure to undo it: {text}"
    );
    assert!(
        text.contains("cannot be completed"),
        "and what that means for this segment: {text}"
    );

    // Nothing further is accepted, so a caller that ignores the error above cannot keep adding
    // objects to a file whose shape is no longer known.
    let after = writer
        .put_stream(16, &mut Short { gives: 16 })
        .expect_err("a poisoned writer takes nothing more");
    assert!(
        after.to_string().contains("poisoned"),
        "and says why it will not: {after}"
    );

    // And it does not publish. The temporary goes with it.
    let refused = writer
        .finish(&f.objects(), "seg-poison.ylseg")
        .expect_err("a poisoned writer does not finish");
    assert!(
        refused.to_string().contains("cannot be completed"),
        "finish says the same thing: {refused}"
    );
    assert!(
        !f.objects().join("seg-poison.ylseg").exists(),
        "nothing was published into objects/"
    );
    let left: Vec<_> = fs::read_dir(f.tmp()).unwrap().flatten().collect();
    assert!(
        left.is_empty(),
        "and the temporary was removed, as on any other failed finish: {left:?}"
    );
    ide_localgit::fault::disarm();
}
