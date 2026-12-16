//! The reflog: an append-only record of every ref change, written before `refs.json` is.
//!
//! One JSON object per line, `{"v":1,"rev":…,"ref":…,"old":…,"new":…,"ms":…,"op":…,"reason":…}`,
//! plus `{"v":1,"rev":…,"aborted":true,"ms":…}` markers for an update that reached the reflog but
//! not `refs.json` (a crash in between) and was therefore not applied. It is the evidence later
//! recovery tooling works from: nothing in it is rewritten or removed, except a half-written
//! last line, which is first copied to `quarantine/`.

use crate::error::{LgError, Result};
use crate::fault::{self, FaultPoint};
use crate::finding::Finding;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

pub const REFLOG_VERSION: u64 = 1;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ReflogRecord {
    Update {
        revision: u64,
        /// A ref name, or `HEAD`.
        name: String,
        /// An id, `ref: <name>` for a symbolic HEAD, or None for "did not exist".
        old: Option<String>,
        new: Option<String>,
        ms: u64,
        /// What made the change (`commit`, `checkpoint`, `reset`, ...), for later tooling.
        op: String,
        reason: String,
    },
    /// The update at `revision` was never applied to `refs.json`.
    Aborted { revision: u64, ms: u64 },
}

impl ReflogRecord {
    pub fn revision(&self) -> u64 {
        match self {
            ReflogRecord::Update { revision, .. } | ReflogRecord::Aborted { revision, .. } => {
                *revision
            }
        }
    }

    pub fn to_line(&self) -> String {
        let value = match self {
            ReflogRecord::Update {
                revision,
                name,
                old,
                new,
                ms,
                op,
                reason,
            } => json!({
                "v": REFLOG_VERSION, "rev": revision, "ref": name, "old": old, "new": new,
                "ms": ms, "op": op, "reason": reason,
            }),
            ReflogRecord::Aborted { revision, ms } => {
                json!({ "v": REFLOG_VERSION, "rev": revision, "aborted": true, "ms": ms })
            }
        };
        let mut line = value.to_string();
        line.push('\n');
        line
    }

    fn parse(line: &str) -> Result<ReflogRecord> {
        let bad = |why: &str| LgError::InvalidFormat(format!("reflog: {why}: {line:?}"));
        let value: Value = serde_json::from_str(line).map_err(|_| bad("not JSON"))?;
        let version = value
            .get("v")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no v"))?;
        if version > REFLOG_VERSION {
            return Err(LgError::UnsupportedVersion {
                what: "reflog".into(),
                found: version,
                supported: REFLOG_VERSION,
            });
        }
        let revision = value
            .get("rev")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no rev"))?;
        let ms = value.get("ms").and_then(Value::as_u64).unwrap_or(0);
        if value.get("aborted").and_then(Value::as_bool) == Some(true) {
            return Ok(ReflogRecord::Aborted { revision, ms });
        }
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        Ok(ReflogRecord::Update {
            revision,
            name: text("ref").ok_or_else(|| bad("no ref"))?,
            old: text("old"),
            new: text("new"),
            ms,
            op: text("op").unwrap_or_default(),
            reason: text("reason").unwrap_or_default(),
        })
    }
}

/// Appends records durably and returns the length the file had **before** the append.
///
/// One `write_all`, then `sync_data`. The single write is the point: a batch is one record of
/// one decision, and two writes could leave a reader a complete first line and no second one,
/// which reads as a successful partial update rather than as a torn write.
///
/// If the write or the sync fails -- an error, not a crash -- the file is truncated back to the
/// length returned here. Nothing durable claimed the update happened, so "as before" is the
/// cheapest correct state and needs no abort record (that is for an append that *succeeded*
/// while `refs.json` did not). If the truncation itself fails there is a fragment nobody can
/// undo, and that is [`LgError::ReflogDamaged`], carrying the length to cut back to.
///
/// The caller gets the pre-append length so it can undo the batch itself when a later step --
/// the `refs.json` write -- fails.
pub fn append(path: &Path, records: &[ReflogRecord]) -> Result<u64> {
    if records.is_empty() {
        return Ok(length_of(path)?);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes: String = records.iter().map(ReflogRecord::to_line).collect();
    // Write access and an explicit seek rather than append mode: on Windows an append-only
    // handle is opened without `FILE_WRITE_DATA`, and `set_len` on one fails with access
    // denied -- so the undo below could not run on the handle that did the writing. There is
    // one writer at a time (it holds the store's lock), so seeking to the end is as safe here
    // as append mode was.
    // `truncate(false)` spelled out: the log is append-only, and clippy asks for the intent to
    // be explicit beside `create`.
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    // The length the write goes on from, and what the undo cuts back to.
    let before = file.seek(SeekFrom::End(0))?;
    if let Err(error) = write_once(&mut file, bytes.as_bytes()) {
        return Err(undo(&mut file, before, error));
    }
    fault::hit(FaultPoint::ReflogAppended);
    Ok(before)
}

/// The whole batch in one `write_all`, then synced.
///
/// Under `fault-injection` (and `cfg(test)`) only, the write is split in two around
/// [`FaultPoint::ReflogPartlyAppended`] so the crash tests can leave half a line on disk. The
/// production path has exactly one write: this is the one place where being testable and being
/// correct disagree, and the feature flag is how they are kept apart.
fn write_once(file: &mut fs::File, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(any(test, feature = "fault-injection"))]
    {
        let half = bytes.len() / 2;
        file.write_all(&bytes[..half])?;
        fault::hit(FaultPoint::ReflogPartlyAppended);
        fault::failed(FaultPoint::ReflogWrite)?;
        file.write_all(&bytes[half..])?;
    }
    #[cfg(not(any(test, feature = "fault-injection")))]
    file.write_all(bytes)?;
    fault::failed(FaultPoint::ReflogSync)?;
    file.sync_data()
}

/// Cuts the file back to `before` after a failed append, and says what is left.
fn undo(file: &mut fs::File, before: u64, cause: std::io::Error) -> LgError {
    let cut = fault::failed(FaultPoint::ReflogUndo)
        .and_then(|()| file.set_len(before))
        .and_then(|()| file.sync_data());
    match cut {
        Ok(()) => LgError::Io(format!("the history log could not be written: {cause}")),
        Err(also) => LgError::ReflogDamaged {
            complete_len: before,
            detail: format!("{cause}; and it could not be cut back: {also}"),
        },
    }
}

/// Cuts a batch back out of the log after a *later* step failed (LH-2.2).
///
/// The append succeeded, so the log holds records for a revision `refs.json` does not have --
/// which reads as an applied update of something that never happened. Cutting back to `to` is
/// the clean answer; where it cannot be done, an `Aborted` marker for the revision says the
/// same thing in a way the log itself can carry, which is what `reconcile_reflog` collects.
///
/// Returns what was left behind, for the caller to report; the original error is the one the
/// caller returns, because this is the undo of a failure and not a failure of its own.
pub fn undo_batch(path: &Path, to: u64, revision: u64, ms: u64) -> UndoOutcome {
    let cut = OpenOptions::new()
        .write(true)
        .truncate(false)
        .open(path)
        .and_then(|file| {
            fault::failed(FaultPoint::ReflogUndo)?;
            file.set_len(to)?;
            file.sync_data()
        });
    if cut.is_ok() {
        return UndoOutcome::CutBack;
    }
    // The records stay. An abort marker for the revision is the next best thing: every reader
    // of this log, now and after a reopen, sees that the revision was never applied.
    match append(path, &[ReflogRecord::Aborted { revision, ms }]) {
        Ok(_) => UndoOutcome::Marked,
        Err(_) => UndoOutcome::Neither,
    }
}

/// What [`undo_batch`] managed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UndoOutcome {
    /// The batch is gone from the log.
    CutBack,
    /// The batch is still there, with an `Aborted` marker after it.
    Marked,
    /// Neither: the log holds an applied-looking batch for a revision `refs.json` lacks, and
    /// the open has to work it out by replaying.
    Neither,
}

fn length_of(path: &Path) -> std::io::Result<u64> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Reads every record, repairing what can be repaired and saying what it did (LH-2.2).
///
/// `read` refuses a log with an unparseable line, which is right for a caller that must not
/// guess -- and wrong for *opening* the store, where refusing means the user's whole history
/// is unavailable because of one bad line in the middle of it.
///
/// One repair: a line that is two records run together, which is what a torn append followed by
/// a successful one leaves behind. If the text has a second `{"v":` in it, and the prefix is
/// not valid JSON while the suffix is, the suffix is kept. The prefix is by definition a
/// partial record whose content cannot be trusted; the suffix is a complete record that must
/// not be lost. Splitting is the only move -- the prefix is never "recovered".
///
/// Anything else that does not parse is dropped, with a finding naming it. Nothing is ever
/// rewritten into something it was not.
pub fn read_repairing(path: &Path) -> Result<(ReflogRead, Vec<Finding>)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                ReflogRead {
                    records: Vec::new(),
                    torn: false,
                    complete_len: 0,
                },
                Vec::new(),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    let complete_len = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let torn = complete_len < bytes.len();
    let text = std::str::from_utf8(&bytes[..complete_len])
        .map_err(|_| LgError::InvalidFormat("reflog: not UTF-8".into()))?;
    let mut records = Vec::new();
    let mut findings = Vec::new();
    for line in text.lines() {
        match ReflogRecord::parse(line) {
            Ok(record) => records.push(record),
            // A version from a newer Yavin is not damage and is never guessed at: the whole
            // log is refused, as `read` would.
            Err(error @ LgError::UnsupportedVersion { .. }) => return Err(error),
            Err(_) => match split_concatenated(line) {
                Some(record) => {
                    findings.push(Finding::RepairedReflogLine {
                        detail: format!("two records run together: {line:?}"),
                    });
                    records.push(record);
                }
                None => findings.push(Finding::DroppedReflogLine {
                    detail: format!("{line:?}"),
                }),
            },
        }
    }
    Ok((
        ReflogRead {
            records,
            torn,
            complete_len: complete_len as u64,
        },
        findings,
    ))
}

/// The complete record at the end of a line that holds a partial one followed by a whole one.
///
/// Split at the *last* `{` that yields a parseable suffix, so a line holding more than two
/// run-together records still gives up the one that is certainly complete. `None` when the
/// prefix parses on its own (then the line is two whole records, a shape this repair does not
/// know and must not invent an answer for) or when no suffix parses.
///
/// The issue proposed splitting at a second `{"v":`. That marker does not exist: a record is
/// serialised through `serde_json`, whose maps are ordered, so every line begins `{"ms":` and
/// carries `"v"` at the end. Looking for `{` and asking the parser is the same idea without
/// the assumption about key order -- and it keeps working if a field is ever added.
fn split_concatenated(line: &str) -> Option<ReflogRecord> {
    let boundaries: Vec<usize> = line
        .char_indices()
        .skip(1)
        .filter(|(_, c)| *c == '{')
        .map(|(at, _)| at)
        .collect();
    for start in boundaries.into_iter().rev() {
        let (prefix, suffix) = line.split_at(start);
        if ReflogRecord::parse(prefix).is_ok() {
            return None;
        }
        if let Ok(record) = ReflogRecord::parse(suffix) {
            return Some(record);
        }
    }
    None
}

pub struct ReflogRead {
    pub records: Vec<ReflogRecord>,
    /// The file ends in part of a line (a crash while appending).
    pub torn: bool,
    /// The length of the file up to the end of its last complete line.
    pub complete_len: u64,
}

/// Reads every complete record. A half-written last line is reported as `torn`; an unreadable
/// line anywhere else means the log was damaged, and is an error rather than something to skip.
pub fn read(path: &Path) -> Result<ReflogRead> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReflogRead {
                records: Vec::new(),
                torn: false,
                complete_len: 0,
            })
        }
        Err(error) => return Err(error.into()),
    };
    let complete_len = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let torn = complete_len < bytes.len();
    let text = std::str::from_utf8(&bytes[..complete_len])
        .map_err(|_| LgError::InvalidFormat("reflog: not UTF-8".into()))?;
    let mut records = Vec::new();
    for line in text.lines() {
        records.push(ReflogRecord::parse(line)?);
    }
    Ok(ReflogRead {
        records,
        torn,
        complete_len: complete_len as u64,
    })
}
