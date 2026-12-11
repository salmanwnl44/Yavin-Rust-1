//! Reading a file's content in bounded memory (WS-4).
//!
//! Two places needed to know whether a path still holds particular bytes: attributing a watcher
//! event to a copy Yavin itself started, and classifying what an interrupted operation left
//! behind. Both read the whole file -- and, for a copy, the whole source as well. Duplicating a
//! 3 GB file therefore asked the watcher thread for about 6 GB at once, and a machine without
//! that much free memory ends the process rather than the comparison.
//!
//! Nothing here holds more than a chunk of each file at a time. The amount read is the same; the
//! memory it needs no longer follows the size of the user's files.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// How much of a file is held at once. Large enough that the syscall count stays low, small
/// enough that two of them are nothing beside the rest of the process.
pub const CHUNK: usize = 64 * 1024;

/// A buffer for one chunk of a file of `size` bytes: no larger than the file, so the common
/// case of many small files allocates little.
fn buffer_for(size: u64) -> Vec<u8> {
    vec![0u8; CHUNK.min(size.max(1) as usize)]
}

/// Hands `path` to `consume`, a chunk at a time, in order. False on any read error, in which
/// case `consume` may already have seen part of the file.
pub fn read_in_chunks(path: &Path, mut consume: impl FnMut(&[u8])) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let size = file
        .metadata()
        .map(|meta| meta.len())
        .unwrap_or(CHUNK as u64);
    let mut buffer = buffer_for(size);
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return true,
            Ok(read) => consume(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

/// How many bytes one comparison will read before it gives up on proving anything (WS-4).
///
/// Memory is bounded whatever this is; time is not. A copy of a 40 GB virtual-machine image
/// would be read twice over, on the watcher thread or at start-up, to answer a question whose
/// answer only chooses between two labels. Past this much, the caller decides what to do with
/// "too large to say" -- and they decide differently, because a wrong guess costs them
/// differently.
pub const MAX_COMPARE_BYTES: u64 = 64 * 1024 * 1024;

/// What a bounded comparison found.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Sameness {
    /// Both files, same length, same bytes.
    Same,
    /// Not the same thing: a different length, different bytes, or not both files.
    Different,
    /// The same length, but longer than the budget allowed, so the bytes were not read.
    TooLarge,
}

/// Whether `a` and `b` are both files holding the same bytes.
///
/// The sizes are compared first, so files of different lengths are told apart without reading
/// either. Equal lengths are then compared chunk by chunk, and a difference stops the read
/// where it is found.
pub fn same_file_bytes(a: &Path, b: &Path) -> bool {
    same_file_bytes_within(a, b, u64::MAX) == Sameness::Same
}

/// `same_file_bytes`, but reading at most `budget` bytes of each file: two files of equal
/// length beyond that are reported `TooLarge` without being read at all.
pub fn same_file_bytes_within(a: &Path, b: &Path, budget: u64) -> Sameness {
    let length = match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(ours), Ok(theirs))
            if ours.is_file() && theirs.is_file() && ours.len() == theirs.len() =>
        {
            ours.len()
        }
        _ => return Sameness::Different,
    };
    if length > budget {
        return Sameness::TooLarge;
    }
    if same_file_bytes_whole(a, b) {
        Sameness::Same
    } else {
        Sameness::Different
    }
}

fn same_file_bytes_whole(a: &Path, b: &Path) -> bool {
    let (Ok(ours), Ok(theirs)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if !ours.is_file() || !theirs.is_file() || ours.len() != theirs.len() {
        return false;
    }
    if ours.len() == 0 {
        return true;
    }
    let size = ours.len();
    let (Ok(mut left), Ok(mut right)) = (File::open(a), File::open(b)) else {
        return false;
    };
    let mut ours = buffer_for(size);
    let mut theirs = buffer_for(size);
    loop {
        // Both sides are filled to the same length before comparing: a short read is where the
        // reader happened to stop, not a difference between the files.
        let read = match fill(&mut left, &mut ours) {
            Some(read) => read,
            None => return false,
        };
        match fill(&mut right, &mut theirs) {
            Some(other) if other == read => {}
            _ => return false,
        }
        if read == 0 {
            return true;
        }
        if ours[..read] != theirs[..read] {
            return false;
        }
    }
}

/// Reads up to `buffer.len()` bytes, stopping early only at the end of the file. `None` on a
/// read error.
fn fill(reader: &mut impl Read, buffer: &mut [u8]) -> Option<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::io::Write;

    fn temp_dir(label: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "yavin-content-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    fn write(path: &Path, bytes: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    }

    /// Several chunks' worth, with the difference deliberately past the first chunk.
    fn body(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn files_are_compared_without_being_held_whole() {
        let dir = temp_dir("same");
        let bytes = body(CHUNK * 3 + 17);
        let (a, b, c, d) = (
            dir.join("a.bin"),
            dir.join("b.bin"),
            dir.join("c.bin"),
            dir.join("d.bin"),
        );
        write(&a, &bytes);
        write(&b, &bytes);
        // The same length, differing only in the last chunk.
        let mut other = bytes.clone();
        *other.last_mut().unwrap() ^= 0xff;
        write(&c, &other);
        // A different length.
        write(&d, &bytes[..bytes.len() - 1]);

        assert!(same_file_bytes(&a, &b));
        assert!(same_file_bytes(&a, &a));
        assert!(!same_file_bytes(&a, &c));
        assert!(!same_file_bytes(&a, &d));

        // Empty files are equal; a missing path and a folder are not files.
        let (empty, also_empty) = (dir.join("e.bin"), dir.join("f.bin"));
        write(&empty, b"");
        write(&also_empty, b"");
        assert!(same_file_bytes(&empty, &also_empty));
        assert!(!same_file_bytes(&a, &empty));
        assert!(!same_file_bytes(&a, &dir.join("missing.bin")));
        assert!(!same_file_bytes(&a, &dir));
        assert!(!same_file_bytes(&dir, &dir), "two folders are not files");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Past the budget the bytes are not read, and the caller is told so rather than being
    /// given a guess dressed as an answer (WS-4).
    #[test]
    fn two_files_too_long_for_the_budget_are_reported_too_large_instead_of_read() {
        let dir = temp_dir("budget");
        let bytes = body(CHUNK * 2);
        let (a, b, c) = (dir.join("a.bin"), dir.join("b.bin"), dir.join("c.bin"));
        write(&a, &bytes);
        write(&b, &bytes);
        let mut other = bytes.clone();
        *other.last_mut().unwrap() ^= 0xff;
        write(&c, &other);

        // Within the budget it answers as it always did.
        let plenty = bytes.len() as u64;
        assert_eq!(same_file_bytes_within(&a, &b, plenty), Sameness::Same);
        assert_eq!(same_file_bytes_within(&a, &c, plenty), Sameness::Different);

        // One byte short of the length is not enough to read either file.
        let tight = plenty - 1;
        assert_eq!(same_file_bytes_within(&a, &b, tight), Sameness::TooLarge);
        assert_eq!(
            same_file_bytes_within(&a, &c, tight),
            Sameness::TooLarge,
            "it does not read them to find the difference either"
        );

        // A difference in length still needs no reading at all, whatever the budget.
        write(&dir.join("short.bin"), &bytes[..CHUNK]);
        assert_eq!(
            same_file_bytes_within(&a, &dir.join("short.bin"), 0),
            Sameness::Different
        );
        // And the unbounded wrapper is unchanged.
        assert!(same_file_bytes(&a, &b));
        assert!(!same_file_bytes(&a, &c));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_read_in_chunks_is_the_file() {
        let dir = temp_dir("chunks");
        let bytes = body(CHUNK * 2 + 5);
        let path = dir.join("a.bin");
        write(&path, &bytes);
        let mut seen = Vec::new();
        let mut chunks = 0;
        assert!(read_in_chunks(&path, |chunk| {
            chunks += 1;
            seen.extend_from_slice(chunk);
        }));
        assert_eq!(seen, bytes);
        assert!(chunks >= 3, "read in chunks, not at once: {chunks}");
        assert!(!read_in_chunks(&dir.join("missing.bin"), |_| {}));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
