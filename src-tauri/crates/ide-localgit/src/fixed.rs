//! Fixed-width little-endian fields, from buffers whose length is already settled.
//!
//! Every on-disk header in this crate is read into an array of a constant size, or through a
//! `get(..)` that returns an error on a short buffer. By the time a field is taken out of one,
//! its width cannot be wrong -- but `try_into` still returns a `Result`, because the compiler
//! cannot see the length the caller already proved.
//!
//! So there was one `expect("8 bytes")` per field, eight of them, saying the same thing. They
//! are this function instead, which says it once and leaves the panics that are worth reading
//! visible among the rest (REL-3.2).
//!
//! What this does **not** do is make a truncated file safe: `bytes[at..at + N]` still panics on
//! a buffer shorter than the caller believed. That is the bounds work in LH-4, and it is
//! deliberately unchanged here -- this is the same behaviour as before, spelled once.

/// `N` bytes of `bytes` from `at`, for a `from_le_bytes`.
///
/// Panics if `bytes` is shorter than `at + N`, exactly as indexing it would.
#[expect(
    clippy::unwrap_used,
    reason = "the slice is N bytes long by construction, so the conversion cannot fail; the \
              length of `bytes` itself is the caller's to check, and LH-4 covers it"
)]
pub(crate) fn le_bytes<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N].try_into().unwrap()
}
