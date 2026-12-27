//! Adapter between the two `RangeReader` contracts in the workspace.
//!
//! [`telaneutra_source::RangeReader`] is the streaming side (HTTP ranges,
//! torrent piece stores) with rich typed errors; the Matroska demuxer
//! in [`telaneutra_video`] reads over its own minimal
//! [`telaneutra_video::reader::RangeReader`]. [`SourceReader`] bridges them
//! without losing the one distinction the player acts on: a piece
//! that has not arrived yet (or a read cancelled by a seek) is
//! *transient* — playback stalls and retries — while everything else
//! is fatal. The demuxer's error type cannot carry that distinction,
//! so the adapter records the last fault on the side and the player
//! consults it when a demux read fails.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use telaneutra_source::{RangeReader as SourceRangeReader, SourceError};
use telaneutra_video::reader::{RangeReader as DemuxRangeReader, ReaderError};

/// Why the last source read failed, classified for the player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceFault {
    /// A torrent piece has not arrived yet; retry later.
    PieceUnavailable {
        /// Piece index the source is waiting on.
        piece: u32,
    },
    /// A seek superseded the generation this read belonged to.
    Cancelled {
        /// Generation that was cancelled.
        generation: u64,
    },
    /// A piece failed hash verification: a hole in the on-disk
    /// cache. Healable by purging the cached torrent and retrying
    /// the open once; never by serving the bytes.
    PieceCorrupt {
        /// Torrent piece index that failed verification.
        piece: u32,
    },
    /// Anything else: not retryable unchanged.
    Fatal(String),
}

impl SourceFault {
    /// True when retrying the same read later may succeed.
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::PieceUnavailable { .. } | Self::Cancelled { .. })
    }
}

#[derive(Debug, Default)]
struct AdapterState {
    last_fault: Mutex<Option<SourceFault>>,
    bytes_read: AtomicU64,
}

/// A [`telaneutra_source::RangeReader`] presented to the demuxer as a
/// [`telaneutra_video::reader::RangeReader`], with fault classification and
/// a byte counter for metrics.
pub struct SourceReader<R> {
    inner: Arc<R>,
    state: Arc<AdapterState>,
}

impl<R> Clone for SourceReader<R> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            state: Arc::clone(&self.state),
        }
    }
}

impl<R: SourceRangeReader> SourceReader<R> {
    /// Wrap a source reader. Pass `Arc<dyn telaneutra_source::RangeReader>`
    /// as `R` to erase the concrete source type.
    pub fn new(inner: R) -> Self {
        Self {
            inner: Arc::new(inner),
            state: Arc::new(AdapterState::default()),
        }
    }

    /// The wrapped source reader.
    pub fn inner(&self) -> &R {
        &self.inner
    }

    /// Take the fault recorded by the most recent failed read, if
    /// any. Clears it: each failure is reported exactly once.
    pub fn take_fault(&self) -> Option<SourceFault> {
        lock(&self.state.last_fault).take()
    }

    /// Total bytes successfully read through this adapter.
    pub fn bytes_read(&self) -> u64 {
        self.state.bytes_read.load(Ordering::Relaxed)
    }
}

impl<R: SourceRangeReader> DemuxRangeReader for SourceReader<R> {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, ReaderError> {
        match self.inner.read_at(offset, buf) {
            Ok(n) => {
                self.state.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
                Ok(n)
            }
            Err(err) => {
                let (fault, reader_err) = classify(err, offset, buf.len());
                *lock(&self.state.last_fault) = Some(fault);
                Err(reader_err)
            }
        }
    }
}

fn classify(err: SourceError, offset: u64, wanted: usize) -> (SourceFault, ReaderError) {
    match err {
        SourceError::PieceUnavailable { piece } => (
            SourceFault::PieceUnavailable { piece },
            ReaderError::Io(format!("piece {piece} not available yet")),
        ),
        SourceError::PieceCorrupt { piece } => (
            SourceFault::PieceCorrupt { piece },
            ReaderError::Io(format!("piece {piece} failed hash verification")),
        ),
        SourceError::Cancelled { generation } => (
            SourceFault::Cancelled { generation },
            ReaderError::Io(format!("read cancelled by seek (generation {generation})")),
        ),
        SourceError::UnexpectedEof { got, .. } => (
            SourceFault::Fatal(format!("unexpected eof at {offset}")),
            ReaderError::ShortRead {
                offset,
                wanted,
                got,
            },
        ),
        other => {
            let message = other.to_string();
            (
                SourceFault::Fatal(message.clone()),
                ReaderError::Io(message),
            )
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The reader type of an idle player: no stream open. Lets the
/// player generics require `R: telaneutra_source::RangeReader` in every
/// state, idle included, instead of special-casing unit.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoReader;

impl SourceRangeReader for NoReader {
    fn len(&self) -> u64 {
        0
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> telaneutra_source::Result<usize> {
        Err(SourceError::Protocol("no stream open".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use telaneutra_source::MemoryReader;

    struct FaultyReader;

    impl SourceRangeReader for FaultyReader {
        fn len(&self) -> u64 {
            100
        }
        fn read_at(&self, offset: u64, _buf: &mut [u8]) -> telaneutra_source::Result<usize> {
            match offset {
                0 => Err(SourceError::PieceUnavailable { piece: 7 }),
                10 => Err(SourceError::UnexpectedEof {
                    offset,
                    wanted: 4,
                    got: 1,
                }),
                _ => Err(SourceError::Protocol("bad range".into())),
            }
        }
    }

    #[test]
    fn transient_fault_is_recorded_not_lost() {
        let reader = SourceReader::new(FaultyReader);
        let mut buf = [0u8; 4];
        assert!(matches!(
            reader.read_at(0, &mut buf),
            Err(ReaderError::Io(_))
        ));
        let fault = reader.take_fault().expect("fault recorded");
        assert_eq!(fault, SourceFault::PieceUnavailable { piece: 7 });
        assert!(fault.is_transient());
        assert!(reader.take_fault().is_none(), "fault reported once");
    }

    #[test]
    fn eof_maps_to_short_read_and_protocol_is_fatal() {
        let reader = SourceReader::new(FaultyReader);
        let mut buf = [0u8; 4];
        assert_eq!(
            reader.read_at(10, &mut buf),
            Err(ReaderError::ShortRead {
                offset: 10,
                wanted: 4,
                got: 1
            })
        );
        assert!(!reader.take_fault().expect("fault").is_transient());
        assert!(reader.read_at(50, &mut buf).is_err());
        assert!(matches!(reader.take_fault(), Some(SourceFault::Fatal(_))));
    }

    #[test]
    fn memory_reader_passes_through_and_counts_bytes() {
        let reader = SourceReader::new(MemoryReader::from(b"0123456789".to_vec()));
        assert_eq!(DemuxRangeReader::len(&reader), 10);
        let mut buf = [0u8; 4];
        assert_eq!(reader.read_at(2, &mut buf).expect("read"), 4);
        assert_eq!(&buf, b"2345");
        assert_eq!(reader.bytes_read(), 4);
        assert!(reader.take_fault().is_none());
    }
}
