use std::sync::Arc;

use crate::error::{Result, SourceError};

/// Random-access byte source with `pread` semantics.
///
/// `read_at` fills as much of `buf` as possible and returns the byte count;
/// a short read happens only at end-of-file. Reading at or past `len()`
/// returns `Ok(0)`. Implementations must be safe to call concurrently from
/// several threads (demux probe + playback reads overlap in practice).
pub trait RangeReader: Send + Sync {
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;

    /// Fills `buf` completely or fails with [`SourceError::UnexpectedEof`].
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = self.read_at(offset.saturating_add(filled as u64), &mut buf[filled..])?;
            if n == 0 {
                return Err(SourceError::UnexpectedEof {
                    offset,
                    wanted: buf.len(),
                    got: filled,
                });
            }
            filled += n;
        }
        Ok(())
    }

    /// Convenience: read up to `len` bytes at `offset` into a fresh Vec.
    fn read_vec_at(&self, offset: u64, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let n = self.read_at(offset, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }
}

/// In-memory [`RangeReader`]; useful for tests and fully-downloaded files.
#[derive(Debug, Clone)]
pub struct MemoryReader {
    data: Arc<[u8]>,
}

impl MemoryReader {
    pub fn new(data: impl Into<Arc<[u8]>>) -> Self {
        Self { data: data.into() }
    }
}

impl From<Vec<u8>> for MemoryReader {
    fn from(data: Vec<u8>) -> Self {
        Self::new(Arc::<[u8]>::from(data))
    }
}

impl RangeReader for MemoryReader {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || offset >= self.data.len() as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let n = buf.len().min(self.data.len() - start);
        buf[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }
}

/// Lets an `Arc<dyn RangeReader>` / `Arc<R>` be used wherever a reader is.
impl<R: RangeReader + ?Sized> RangeReader for Arc<R> {
    fn len(&self) -> u64 {
        (**self).len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        (**self).read_at(offset, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_reader_pread_semantics() {
        let r = MemoryReader::from(b"0123456789".to_vec());
        assert_eq!(r.len(), 10);
        assert!(!r.is_empty());
        let mut buf = [0u8; 4];
        assert_eq!(r.read_at(2, &mut buf).unwrap(), 4);
        assert_eq!(&buf, b"2345");
        // Short read only at EOF.
        assert_eq!(r.read_at(8, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"89");
        // At / past EOF and empty buffer.
        assert_eq!(r.read_at(10, &mut buf).unwrap(), 0);
        assert_eq!(r.read_at(u64::MAX, &mut buf).unwrap(), 0);
        assert_eq!(r.read_at(0, &mut []).unwrap(), 0);
        assert_eq!(r.read_vec_at(9, 100).unwrap(), b"9".to_vec());
    }

    #[test]
    fn read_exact_at_reports_eof() {
        let r = MemoryReader::from(vec![1u8, 2, 3]);
        let mut buf = [0u8; 5];
        match r.read_exact_at(1, &mut buf) {
            Err(SourceError::UnexpectedEof {
                offset,
                wanted,
                got,
            }) => {
                assert_eq!(offset, 1);
                assert_eq!(wanted, 5);
                assert_eq!(got, 2);
            }
            other => panic!("expected UnexpectedEof, got {other:?}"),
        }
        let mut ok = [0u8; 3];
        r.read_exact_at(0, &mut ok).unwrap();
        assert_eq!(ok, [1, 2, 3]);
    }
}
