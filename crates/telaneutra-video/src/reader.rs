//! Minimal random-access byte source for the demuxer.
//!
//! The demuxer needs exactly two things: total length and positioned
//! reads. Files, memory maps, HTTP range requests and torrent piece
//! stores can all provide that without this crate owning their I/O.

use std::fmt;
use std::sync::Arc;

/// A byte range within a source: payloads are referenced, not copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ByteRange {
    /// Start offset.
    pub offset: u64,
    /// Length in bytes.
    pub len: u64,
}

impl ByteRange {
    /// A range, if `offset + len` does not overflow.
    pub const fn new(offset: u64, len: u64) -> Option<Self> {
        match offset.checked_add(len) {
            Some(_) => Some(Self { offset, len }),
            None => None,
        }
    }

    /// Exclusive end offset.
    pub const fn end(&self) -> u64 {
        self.offset + self.len
    }

    /// True when empty.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// True when `other` lies fully inside this range.
    pub const fn contains(&self, other: ByteRange) -> bool {
        other.offset >= self.offset && other.end() <= self.end()
    }
}

/// Reader failures.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReaderError {
    /// Read started past the end of the source.
    OutOfBounds {
        /// Requested offset.
        offset: u64,
        /// Source length.
        total: u64,
    },
    /// Source ended before the buffer filled.
    ShortRead {
        /// Requested offset.
        offset: u64,
        /// Bytes wanted.
        wanted: usize,
        /// Bytes actually read.
        got: usize,
    },
    /// Requested allocation exceeds the caller's cap.
    TooLarge {
        /// Bytes requested.
        requested: u64,
        /// Cap in bytes.
        cap: u64,
    },
    /// Underlying I/O failure, described by the provider.
    Io(String),
}

impl fmt::Display for ReaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfBounds { offset, total } => {
                write!(f, "read at {offset} past end of {total}-byte source")
            }
            Self::ShortRead {
                offset,
                wanted,
                got,
            } => write!(f, "short read at {offset}: wanted {wanted}, got {got}"),
            Self::TooLarge { requested, cap } => {
                write!(f, "read of {requested} bytes exceeds cap {cap}")
            }
            Self::Io(msg) => write!(f, "reader I/O error: {msg}"),
        }
    }
}

impl std::error::Error for ReaderError {}

/// Random-access byte source. Implementations may return short reads;
/// the provided helpers loop until the buffer fills or the source ends.
pub trait RangeReader {
    /// Total length in bytes.
    fn len(&self) -> u64;

    /// True when the source is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Read up to `buf.len()` bytes at `offset`; returns bytes read.
    /// Reading at or past the end returns `Ok(0)` only when `offset`
    /// equals the length; beyond it is [`ReaderError::OutOfBounds`].
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError>;

    /// Fill `buf` completely or fail.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReaderError> {
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = self.read_at(offset + filled as u64, &mut buf[filled..])?;
            if n == 0 {
                return Err(ReaderError::ShortRead {
                    offset,
                    wanted: buf.len(),
                    got: filled,
                });
            }
            filled += n;
        }
        Ok(())
    }

    /// Read a whole range into a fresh allocation, capped at `cap`
    /// bytes so hostile lengths cannot force huge allocations.
    fn read_range(&self, range: ByteRange, cap: u64) -> Result<Vec<u8>, ReaderError> {
        if range.len > cap {
            return Err(ReaderError::TooLarge {
                requested: range.len,
                cap,
            });
        }
        if range.end() > self.len() {
            return Err(ReaderError::OutOfBounds {
                offset: range.offset,
                total: self.len(),
            });
        }
        let mut buf = Vec::new();
        self.read_range_into(range, cap, &mut buf)?;
        Ok(buf)
    }

    /// [`Self::read_range`] into a caller-recycled buffer: the
    /// per-packet demux path reuses one allocation instead of
    /// allocating (and zeroing) a fresh payload vec per packet.
    /// On error `buf` keeps its capacity; its contents are stale.
    fn read_range_into(
        &self,
        range: ByteRange,
        cap: u64,
        buf: &mut Vec<u8>,
    ) -> Result<(), ReaderError> {
        if range.len > cap {
            return Err(ReaderError::TooLarge {
                requested: range.len,
                cap,
            });
        }
        if range.end() > self.len() {
            return Err(ReaderError::OutOfBounds {
                offset: range.offset,
                total: self.len(),
            });
        }
        // Resize only grows the zeroed region once, at the largest
        // packet seen; same-or-smaller packets just truncate.
        buf.resize(range.len as usize, 0);
        self.read_exact_at(range.offset, buf)
    }
}

fn read_slice_at(data: &[u8], offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
    let total = data.len() as u64;
    if offset > total {
        return Err(ReaderError::OutOfBounds { offset, total });
    }
    let start = offset as usize;
    let available = &data[start..];
    let n = available.len().min(buf.len());
    buf[..n].copy_from_slice(&available[..n]);
    Ok(n)
}

impl RangeReader for &[u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        read_slice_at(self, offset, buf)
    }
}

impl RangeReader for Vec<u8> {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        read_slice_at(self, offset, buf)
    }
}

impl RangeReader for Arc<[u8]> {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        read_slice_at(self, offset, buf)
    }
}

impl RangeReader for Box<[u8]> {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        read_slice_at(self, offset, buf)
    }
}

/// A reader backed by a closure — the adapter for HTTP range requests,
/// piece stores, or tests that simulate short reads.
pub struct FnRangeReader<F> {
    len: u64,
    read: F,
}

impl<F> FnRangeReader<F>
where
    F: Fn(u64, &mut [u8]) -> Result<usize, ReaderError>,
{
    /// Wrap a closure with a known total length.
    pub fn new(len: u64, read: F) -> Self {
        Self { len, read }
    }
}

impl<F> RangeReader for FnRangeReader<F>
where
    F: Fn(u64, &mut [u8]) -> Result<usize, ReaderError>,
{
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        if offset > self.len {
            return Err(ReaderError::OutOfBounds {
                offset,
                total: self.len,
            });
        }
        (self.read)(offset, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_reader_and_bounds() {
        let data: &[u8] = b"hello world";
        assert_eq!(data.len(), 11);
        let mut buf = [0u8; 5];
        data.read_exact_at(6, &mut buf).expect("read");
        assert_eq!(&buf, b"world");
        assert!(matches!(
            data.read_exact_at(9, &mut buf),
            Err(ReaderError::ShortRead { .. })
        ));
        assert!(matches!(
            data.read_at(12, &mut buf),
            Err(ReaderError::OutOfBounds { .. })
        ));
        assert_eq!(
            data.read_range(ByteRange::new(0, 5).expect("range"), 4),
            Err(ReaderError::TooLarge {
                requested: 5,
                cap: 4
            })
        );
    }

    #[test]
    fn short_reads_are_looped() {
        // Provider that never returns more than 2 bytes per call.
        let backing: Vec<u8> = (0..10u8).collect();
        let reader = FnRangeReader::new(10, move |offset, buf| {
            let start = offset as usize;
            let n = (backing.len() - start).min(buf.len()).min(2);
            buf[..n].copy_from_slice(&backing[start..start + n]);
            Ok(n)
        });
        let mut buf = [0u8; 10];
        reader.read_exact_at(0, &mut buf).expect("read");
        assert_eq!(buf, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    }
}
