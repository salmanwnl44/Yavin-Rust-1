// LH-4.2: an entry's declared length is bounded by the room the file has for it.
//
// The bug these pin is not a panic. `vec![0u8; len as usize]` with a `len` read out of the file
// and bounded only by the caller's `max_len` -- which two callers passed as `u64::MAX` -- asks the
// allocator for whatever the file says. A flipped high bit asks for sixteen exabytes, and Rust
// does not return an error for that: the allocator aborts the process. An abort cannot be caught,
// cannot be reported, and takes the user's unsaved work with it, which is a worse outcome than
// whatever corruption provoked it.
//
// So these tests are about a *refusal* arriving where an abort used to, and they corrupt real
// segments written by the real writer rather than hand-built fixtures, because the layout the
// bound is computed from is the writer's.

use ide_localgit::segment::{self, IndexRecord};
use ide_localgit::ObjectKind;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Where in the file an entry's declared length sits: one byte of kind, one of codec, then the
/// length and the stored length, little-endian.
const LEN_AT: u64 = 2;
const STORED_LEN_AT: u64 = 10;

/// A segment holding `objects`, written by the writer that writes real ones.
fn segment_of(dir: &Path, name: &str, objects: &[&[u8]]) -> (PathBuf, Vec<IndexRecord>) {
    let tmp = dir.join("tmp");
    let objects_dir = dir.join("objects");
    fs::create_dir_all(&objects_dir).unwrap();
    let mut writer = segment::SegmentWriter::create(&tmp).unwrap();
    for payload in objects {
        writer.put(ObjectKind::Blob, payload).unwrap();
    }
    let records = writer.finish(&objects_dir, name).unwrap();
    (objects_dir.join(name), records)
}

/// Writes `value` over the eight bytes at `at` in `path`.
fn overwrite_u64(path: &Path, at: u64, value: u64) {
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(at)).unwrap();
    file.write_all(&value.to_le_bytes()).unwrap();
    file.flush().unwrap();
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "yavin-lh42-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The room each entry has, as the index reports it: to the next entry, or to the index for the
/// last one. The writer lays entries end to end, so for a freshly written segment that is exactly
/// each payload's length.
#[test]
fn the_index_reports_the_room_each_entry_has() {
    let dir = temp_dir("room");
    let payloads: Vec<Vec<u8>> = vec![vec![b'a'; 10], vec![b'b'; 300], vec![b'c'; 1]];
    let borrowed: Vec<&[u8]> = payloads.iter().map(|p| p.as_slice()).collect();
    let (path, from_writer) = segment_of(&dir, "a.ylseg", &borrowed);

    let records = segment::read_index(&path).unwrap();
    assert_eq!(records.len(), 3);
    // Records come back in id order, which is not the order they were written, so match by id.
    for record in &records {
        let written = from_writer.iter().find(|r| r.id == record.id).unwrap();
        assert_eq!(
            record.offset, written.offset,
            "the reader and the writer agree about where the entry is"
        );
        assert_eq!(
            record.available, written.available,
            "and about how much room it has"
        );
        let payload = payloads
            .iter()
            .find(|p| p.len() as u64 == record.available)
            .expect("the room is one of the payload lengths");
        assert_eq!(
            segment::read_object(&path, record.offset, &record.id, u64::MAX)
                .unwrap()
                .1,
            **payload,
            "and the object reads back as the payload that long"
        );
    }
    fs::remove_dir_all(&dir).ok();
}

/// The high bit of a length, flipped. This is the case that aborted the process.
#[test]
fn an_impossible_length_is_refused_and_nothing_is_allocated_for_it() {
    let dir = temp_dir("impossible");
    let (path, records) = segment_of(&dir, "a.ylseg", &[b"the payload", b"another one"]);
    let victim = records[0];

    // Two lengths, because the code they defeat failed in two different ways -- both measured
    // against the code as it stood before this change:
    //
    //   2^63  `capacity overflow`, a panic from `raw_vec`: the length exceeds `isize::MAX`, so
    //         the allocation is rejected before it is attempted. A panic, not an abort -- but one
    //         raised while the repository lock is held, which LH-1 is about.
    //   2^42  `memory allocation of 4398046511104 bytes failed`, and the **process aborted**
    //         (exit code 0xc0000409). Four terabytes is a perfectly ordinary `usize`, so the
    //         allocator was asked for it in earnest and `handle_alloc_error` ended the process.
    //         Nothing catches that, nothing reports it, and unsaved work goes with it.
    //
    // The second is the one that matters, and it is the one a plausible-looking corrupt length
    // reaches: a flipped bit in a size field lands here far more easily than at 2^63.
    for absurd in [1u64 << 63, 1 << 42] {
        overwrite_u64(&path, victim.offset + LEN_AT, absurd);
        overwrite_u64(&path, victim.offset + STORED_LEN_AT, absurd);

        let read = segment::read_object(&path, victim.offset, &victim.id, u64::MAX);
        let why = format!(
            "{:?}",
            read.expect_err("an impossible length is refused, not attempted")
        );
        assert!(
            why.contains("room for"),
            "the refusal says the length does not fit the file, not something vaguer: {why}"
        );
    }
    // And the bound is the file's, not the caller's: `u64::MAX` was asked for above and the read
    // still refused, which is the whole point of the change.
    assert!(
        segment::read_object(&path, victim.offset, &victim.id, u64::MAX).is_err(),
        "no max_len a caller passes can make this readable"
    );
    fs::remove_dir_all(&dir).ok();
}

/// `stored_len` is checked too, and against the same bound. Under the raw codec the two must be
/// equal, so corrupting one of them is caught by that -- but the bound has to cover both, because
/// a codec where they differ is the next format version.
#[test]
fn a_corrupt_stored_length_is_refused_as_well() {
    let dir = temp_dir("stored");
    let (path, records) = segment_of(&dir, "a.ylseg", &[b"the payload"]);
    let victim = records[0];

    overwrite_u64(&path, victim.offset + STORED_LEN_AT, u64::MAX);
    let why = format!(
        "{:?}",
        segment::read_object(&path, victim.offset, &victim.id, u64::MAX)
            .expect_err("a corrupt stored length is refused")
    );
    assert!(
        why.contains("stored length differs") || why.contains("room for"),
        "the refusal names the stored length or the room: {why}"
    );

    // Both at once, which is what a corruption that kept them consistent would look like.
    overwrite_u64(&path, victim.offset + LEN_AT, u64::MAX);
    assert!(
        segment::read_object(&path, victim.offset, &victim.id, u64::MAX).is_err(),
        "and so is a consistent pair that does not fit"
    );
    fs::remove_dir_all(&dir).ok();
}

/// A length that is merely *wrong* rather than impossible: it fits the file, so the bound lets it
/// through, and the payload hash is what catches it. The bound makes corruption survivable, not
/// invisible -- this is the division of labour the entry-header checksum reserved for format
/// version 2 would move earlier.
#[test]
fn a_plausible_wrong_length_is_caught_by_the_hash_instead() {
    let dir = temp_dir("plausible");
    let (path, records) = segment_of(&dir, "a.ylseg", &[&[b'x'; 400], &[b'y'; 400]]);
    let victim = records.iter().min_by_key(|r| r.offset).unwrap();
    assert!(victim.available >= 400);

    // Four bytes short: inside the room, so the read happens and the bytes do not hash.
    overwrite_u64(&path, victim.offset + LEN_AT, 396);
    overwrite_u64(&path, victim.offset + STORED_LEN_AT, 396);
    let why = format!(
        "{:?}",
        segment::read_object(&path, victim.offset, &victim.id, u64::MAX)
            .expect_err("a wrong length is still refused, further along")
    );
    assert!(
        why.contains("hash") || why.contains("CorruptObject"),
        "caught by the hash rather than by the bound: {why}"
    );
    fs::remove_dir_all(&dir).ok();
}

/// A blob bigger than one read chunk still reads back byte for byte. The chunked read replaced a
/// single `vec![0u8; len]`, so "does it still return the same bytes" is the thing to check.
#[test]
fn a_large_blob_still_reads_back_byte_for_byte() {
    let dir = temp_dir("large");
    // Several chunks, and deliberately not a multiple of one, so the last partial read is covered.
    let big: Vec<u8> = (0..(64 * 1024 * 3 + 17u32))
        .map(|i| (i % 251) as u8)
        .collect();
    let (path, records) = segment_of(&dir, "a.ylseg", &[&big, b"small"]);
    let record = records.iter().find(|r| r.available > 1000).unwrap();

    let (kind, bytes) = segment::read_object(&path, record.offset, &record.id, u64::MAX).unwrap();
    assert_eq!(kind, ObjectKind::Blob);
    assert_eq!(bytes.len(), big.len(), "the whole payload came back");
    assert_eq!(bytes, big, "and byte for byte");

    // And `max_len` still means what it meant: a caller that will not accept it says so.
    assert!(
        segment::read_object(&path, record.offset, &record.id, 1024).is_err(),
        "a caller's own limit is still honoured"
    );
    fs::remove_dir_all(&dir).ok();
}

/// There are two bounds, and they are not the same one.
///
/// A caller holding the entry's `IndexRecord` knows the room to the *next entry*; a caller with
/// only an offset can still be given the room to the *end of the file*. The second is what makes
/// an impossible length harmless everywhere; the first is tighter and is what every production
/// read goes through, because `odb` carries `available` on the location.
///
/// This test exists because the first version of it asserted the tight bound against the loose
/// API and failed: a length one byte past the next entry still fits the file, so it was caught
/// by the payload hash rather than refused up front. That is correct behaviour, and it is the
/// difference between the two bounds, so both are now pinned rather than assumed equal.
#[test]
fn the_bound_is_exact_at_the_next_entry_when_the_caller_knows_it() {
    let dir = temp_dir("exact");
    let (path, records) = segment_of(&dir, "a.ylseg", &[b"0123456789", b"the second one"]);
    let first = *records.iter().min_by_key(|r| r.offset).unwrap();
    let room = Some(first.available);
    assert_eq!(first.available, 10, "ten bytes, laid end to end");

    // Exactly the room: the length it was written with, so it reads.
    assert!(
        segment::read_object_bounded(&path, first.offset, &first.id, u64::MAX, room).is_ok(),
        "a length equal to the room is the length it was written with"
    );

    // One byte more: refused by the tight bound, before any payload is read.
    overwrite_u64(&path, first.offset + LEN_AT, 11);
    overwrite_u64(&path, first.offset + STORED_LEN_AT, 11);
    let why = format!(
        "{:?}",
        segment::read_object_bounded(&path, first.offset, &first.id, u64::MAX, room)
            .expect_err("one byte past the next entry is refused")
    );
    assert!(why.contains("room for"), "refused by the bound: {why}");

    // The same byte, through the API that does not know where the next entry is: it fits the
    // file, so it is read and the hash is what refuses it. Still a refusal, one step later.
    let why = format!(
        "{:?}",
        segment::read_object(&path, first.offset, &first.id, u64::MAX)
            .expect_err("and is still refused without the record, by the hash")
    );
    assert!(
        why.contains("hash"),
        "the loose bound lets it through to the hash: {why}"
    );
    fs::remove_dir_all(&dir).ok();
}
