//! Single-producer/single-consumer ring buffer for interleaved PCM
//! frames, lock-free.
//!
//! The producer is the decode/resample side; the consumer is the
//! output side (device callback or host pump). Neither side blocks
//! or allocates after construction: a full ring accepts a partial
//! write and reports how many frames landed, an empty ring returns a
//! partial read (or silence, counted as underrun, via
//! [`RingConsumer::read_or_silence`]). Dropping audio is a counted
//! event, never a stall of the device thread.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

struct Inner {
    /// Interleaved samples, `capacity_frames * channels` long.
    buffer: Box<[UnsafeCell<f32>]>,
    channels: usize,
    capacity_frames: usize,
    mask: usize,
    /// Next frame index the producer will write (monotonic).
    write_pos: AtomicUsize,
    /// Next frame index the consumer will read (monotonic).
    read_pos: AtomicUsize,
    /// Frames the producer could not fit, cumulative.
    dropped_frames: AtomicU64,
    /// Frames of silence the consumer had to synthesize, cumulative.
    underrun_frames: AtomicU64,
}

// SAFETY: the buffer cells are only touched under the SPSC protocol:
// the producer writes frames in [write_pos, read_pos + capacity) and
// publishes with a Release store to write_pos; the consumer reads
// frames in [read_pos, write_pos) after an Acquire load of write_pos
// and publishes freed space with a Release store to read_pos. The two
// ranges never overlap, so no cell is accessed concurrently. The
// producer/consumer handles are not Clone, so each role has exactly
// one owner at a time.
unsafe impl Send for Inner {}
// SAFETY: see above; shared access is mediated by the atomics.
unsafe impl Sync for Inner {}

impl Inner {
    fn available(&self) -> usize {
        let write = self.write_pos.load(Ordering::Acquire);
        let read = self.read_pos.load(Ordering::Acquire);
        write.wrapping_sub(read).min(self.capacity_frames)
    }
}

/// Create a ring holding at least `capacity_frames` frames (rounded
/// up to a power of two, minimum 2). Returns the producer and
/// consumer ends.
pub fn ring(capacity_frames: usize, channels: u16) -> (RingProducer, RingConsumer) {
    let capacity_frames = capacity_frames.max(2).next_power_of_two();
    let channels = (channels as usize).max(1);
    let inner = Arc::new(Inner {
        buffer: (0..capacity_frames * channels)
            .map(|_| UnsafeCell::new(0.0))
            .collect(),
        channels,
        capacity_frames,
        mask: capacity_frames - 1,
        write_pos: AtomicUsize::new(0),
        read_pos: AtomicUsize::new(0),
        dropped_frames: AtomicU64::new(0),
        underrun_frames: AtomicU64::new(0),
    });
    (
        RingProducer {
            inner: inner.clone(),
        },
        RingConsumer { inner },
    )
}

/// Producer end of the ring (decode side). Not `Clone`: exactly one
/// producer exists, which is what makes the ring lock-free.
pub struct RingProducer {
    inner: Arc<Inner>,
}

/// Consumer end of the ring (output side). Not `Clone`: exactly one
/// consumer exists.
pub struct RingConsumer {
    inner: Arc<Inner>,
}

impl RingProducer {
    /// Channel count the ring was built for.
    pub fn channels(&self) -> usize {
        self.inner.channels
    }

    /// Total capacity in frames.
    pub fn capacity_frames(&self) -> usize {
        self.inner.capacity_frames
    }

    /// Frames currently buffered.
    pub fn buffered_frames(&self) -> usize {
        self.inner.available()
    }

    /// Free frames the next write can use.
    pub fn free_frames(&self) -> usize {
        self.inner.capacity_frames - self.inner.available()
    }

    /// Frames dropped because the ring was full, cumulative.
    pub fn dropped_frames(&self) -> u64 {
        self.inner.dropped_frames.load(Ordering::Relaxed)
    }

    /// Write interleaved frames without blocking. Returns frames
    /// written; the remainder is counted as dropped.
    pub fn write(&mut self, samples: &[f32]) -> usize {
        let channels = self.inner.channels;
        let offered = samples.len() / channels;
        let write_pos = self.inner.write_pos.load(Ordering::Relaxed);
        let read_pos = self.inner.read_pos.load(Ordering::Acquire);
        let used = write_pos.wrapping_sub(read_pos);
        let free = self.inner.capacity_frames.saturating_sub(used);
        let count = offered.min(free);
        for frame in 0..count {
            let slot = (write_pos.wrapping_add(frame) & self.inner.mask) * channels;
            for channel in 0..channels {
                // SAFETY: slot is in the producer-owned range (see
                // Inner); the consumer cannot be reading it.
                unsafe {
                    *self.inner.buffer[slot + channel].get() = samples[frame * channels + channel];
                }
            }
        }
        // Publish after the samples are in place.
        self.inner
            .write_pos
            .store(write_pos.wrapping_add(count), Ordering::Release);
        if count < offered {
            self.inner
                .dropped_frames
                .fetch_add((offered - count) as u64, Ordering::Relaxed);
        }
        count
    }
}

impl RingConsumer {
    /// Channel count the ring was built for.
    pub fn channels(&self) -> usize {
        self.inner.channels
    }

    /// Total capacity in frames.
    pub fn capacity_frames(&self) -> usize {
        self.inner.capacity_frames
    }

    /// Frames currently buffered.
    pub fn buffered_frames(&self) -> usize {
        self.inner.available()
    }

    /// Frames of silence synthesized on underrun, cumulative.
    pub fn underrun_frames(&self) -> u64 {
        self.inner.underrun_frames.load(Ordering::Relaxed)
    }

    /// Read up to `out.len() / channels` interleaved frames without
    /// blocking. Returns frames read; the rest of `out` is untouched.
    pub fn read(&mut self, out: &mut [f32]) -> usize {
        let channels = self.inner.channels;
        let wanted = out.len() / channels;
        let read_pos = self.inner.read_pos.load(Ordering::Relaxed);
        let write_pos = self.inner.write_pos.load(Ordering::Acquire);
        let available = write_pos.wrapping_sub(read_pos);
        let count = wanted.min(available).min(self.inner.capacity_frames);
        for frame in 0..count {
            let slot = (read_pos.wrapping_add(frame) & self.inner.mask) * channels;
            for channel in 0..channels {
                // SAFETY: slot is in the consumer-owned range (see
                // Inner); the producer cannot be writing it.
                out[frame * channels + channel] =
                    unsafe { *self.inner.buffer[slot + channel].get() };
            }
        }
        // Publish freed space after copying out.
        self.inner
            .read_pos
            .store(read_pos.wrapping_add(count), Ordering::Release);
        count
    }

    /// Read exactly `out.len() / channels` frames, filling any
    /// shortfall with silence and counting it as underrun. This is
    /// the device-callback path: the device always gets a full
    /// period. Returns frames of real audio in `out`.
    pub fn read_or_silence(&mut self, out: &mut [f32]) -> usize {
        let channels = self.inner.channels;
        let wanted = out.len() / channels;
        let got = self.read(out);
        if got < wanted {
            out[got * channels..wanted * channels].fill(0.0);
            self.inner
                .underrun_frames
                .fetch_add((wanted - got) as u64, Ordering::Relaxed);
        }
        got
    }

    /// Discard everything buffered (seek/flush). Returns frames
    /// discarded.
    pub fn clear(&mut self) -> usize {
        let read_pos = self.inner.read_pos.load(Ordering::Relaxed);
        let write_pos = self.inner.write_pos.load(Ordering::Acquire);
        let available = write_pos
            .wrapping_sub(read_pos)
            .min(self.inner.capacity_frames);
        self.inner.read_pos.store(write_pos, Ordering::Release);
        available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_wraps_and_counts_drops() {
        let (mut tx, mut rx) = ring(4, 2);
        assert_eq!(tx.capacity_frames(), 4);
        assert_eq!(tx.write(&[1.0, 1.0, 2.0, 2.0, 3.0, 3.0]), 3);
        let mut out = [0.0f32; 4];
        assert_eq!(rx.read(&mut out), 2);
        assert_eq!(out, [1.0, 1.0, 2.0, 2.0]);
        // 1 buffered, 3 free: offering 5 writes 3, drops 2.
        assert_eq!(
            tx.write(&[4.0, 4.0, 5.0, 5.0, 6.0, 6.0, 7.0, 7.0, 8.0, 8.0]),
            3
        );
        assert_eq!(tx.dropped_frames(), 2);
        let mut out = [0.0f32; 8];
        assert_eq!(rx.read(&mut out), 4);
        assert_eq!(out, [3.0, 3.0, 4.0, 4.0, 5.0, 5.0, 6.0, 6.0]);
        assert_eq!(rx.buffered_frames(), 0);
    }

    #[test]
    fn underrun_fills_silence_and_counts() {
        let (mut tx, mut rx) = ring(8, 1);
        assert_eq!(tx.write(&[0.25, -0.25]), 2);
        let mut out = [9.0f32; 5];
        assert_eq!(rx.read_or_silence(&mut out), 2);
        assert_eq!(out, [0.25, -0.25, 0.0, 0.0, 0.0]);
        assert_eq!(rx.underrun_frames(), 3);
    }

    #[test]
    fn clear_discards() {
        let (mut tx, mut rx) = ring(8, 2);
        tx.write(&[1.0; 6]);
        assert_eq!(rx.clear(), 3);
        assert_eq!(rx.buffered_frames(), 0);
        assert_eq!(tx.free_frames(), 8);
    }

    #[test]
    fn threaded_spsc_preserves_sequence() {
        let (mut tx, mut rx) = ring(1024, 1);
        let total = 200_000usize;
        let producer = std::thread::spawn(move || {
            let mut next = 0usize;
            while next < total {
                let chunk: Vec<f32> = (next..(next + 256).min(total)).map(|i| i as f32).collect();
                let mut written = 0;
                while written < chunk.len() {
                    written += tx.write(&chunk[written..]);
                    if written < chunk.len() {
                        std::thread::yield_now();
                    }
                }
                next += chunk.len();
            }
        });
        let mut expected = 0usize;
        let mut out = [0.0f32; 512];
        while expected < total {
            let got = rx.read(&mut out);
            for value in &out[..got] {
                assert_eq!(*value, expected as f32);
                expected += 1;
            }
            if got == 0 {
                std::thread::yield_now();
            }
        }
        producer.join().expect("producer thread");
    }
}
