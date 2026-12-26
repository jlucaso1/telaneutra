//! Frame lease micro-benchmark: copy path vs zero-copy adopt/reuse.
//!
//! 1920x1080 NV12 (3_110_400 B/frame), std only, no dependencies.
//! Run: `forge run -p telaneutra-video --example lease_bench --release`
//! (debug numbers are not comparable; the doc records which was used).

use std::hint::black_box;
use std::time::Instant;

use telaneutra_video::color::{Cicp, ColorDescription, OutputColorState};
use telaneutra_video::format::{Dimensions, FrameLayout, PixelFormat};
use telaneutra_video::frame::{FrameDescriptor, FramePool};
use telaneutra_video::present::{PresentFeedback, PresentRequest};
use telaneutra_video::time::Timestamp;

fn descriptor(layout: FrameLayout, pts_ms: i64) -> FrameDescriptor {
    FrameDescriptor::clear(
        layout,
        Timestamp::from_millis(pts_ms),
        ColorDescription::BT709_SDR,
    )
}

fn request(pts_ms: i64) -> PresentRequest {
    PresentRequest::new(
        Timestamp::from_millis(pts_ms),
        OutputColorState::Sdr {
            cicp: Cicp::BT709_LIMITED,
        },
    )
}

fn main() {
    let frames: u64 = std::env::args()
        .nth(1)
        .and_then(|arg| arg.parse().ok())
        .unwrap_or(600);
    let layout = FrameLayout::compute(
        PixelFormat::Nv12,
        Dimensions::new(1920, 1080).expect("dims"),
        64,
    )
    .expect("layout");
    let len = layout.total_len();
    println!("frame_bytes={len} frames={frames}");

    // Old path: decoder buffer copied into a fresh pool allocation.
    let pool = FramePool::new(4);
    let decoded = vec![0x5au8; len];
    let start = Instant::now();
    for i in 0..frames {
        let mut lease = pool
            .acquire(descriptor(layout, i as i64 * 16))
            .expect("acquire");
        if let Some(cpu) = lease.cpu_data_mut() {
            cpu.copy_from_slice(&decoded);
        }
        black_box(lease.cpu_data().map(|data| data[0]));
        let (submitted, signal) = lease.submit(request(i as i64 * 16));
        signal.signal();
        let _ = submitted
            .complete(PresentFeedback::presented(
                Timestamp::from_millis(i as i64 * 16),
                i,
            ))
            .expect("complete")
            .into_receipt();
    }
    let copy_ns = start.elapsed().as_nanos() as f64 / frames as f64;
    let stats = pool.stats();
    println!(
        "acquire_copy_path ns_per_frame={copy_ns:.0} bytes_copied_per_frame={len} allocations={} reuses={}",
        stats.allocations, stats.reuses
    );

    // Zero-copy path: adopt + submit + fence + complete. Decoder
    // buffers are prepared outside the timed sections (chunks, so
    // memory stays bounded), matching the copy arm whose decoded
    // buffer is also prepared outside; the lease itself copies
    // nothing and allocates nothing.
    let pool = FramePool::new(4);
    let mut elapsed = std::time::Duration::ZERO;
    let mut done: u64 = 0;
    while done < frames {
        let chunk = (frames - done).min(32);
        let mut buffers: Vec<Vec<u8>> = (0..chunk).map(|_| vec![0x5au8; len]).collect();
        let start = Instant::now();
        for buffer in buffers.drain(..) {
            let i = done;
            done += 1;
            let lease = pool
                .adopt(descriptor(layout, i as i64 * 16), buffer)
                .expect("adopt");
            black_box(lease.cpu_data().map(|data| data[0]));
            let (submitted, signal) = lease.submit(request(i as i64 * 16));
            signal.signal();
            let _ = submitted
                .complete(PresentFeedback::presented(
                    Timestamp::from_millis(i as i64 * 16),
                    i,
                ))
                .expect("complete")
                .into_receipt();
        }
        elapsed += start.elapsed();
    }
    let pure_ns = elapsed.as_nanos() as f64 / frames as f64;
    let stats = pool.stats();
    println!(
        "adopt_lifecycle ns_per_frame={pure_ns:.0} bytes_copied_per_frame=0 allocations={} adopted={} free_buffers={}",
        stats.allocations, stats.adopted, stats.free_buffers
    );

    // In-place path: decoder writes planes straight into the pooled
    // buffer (fill stands in for that write). No copy, no allocation
    // after warm-up, and no drop churn: the same buffer recycles.
    // Adopt above cannot recycle the decoder's buffer back to the
    // decoder, so once the free list is full each adopted buffer is
    // dropped on release and the next frame allocates again — that
    // churn, not the lease, dominates its wall time.
    let pool = FramePool::new(4);
    let start = Instant::now();
    for i in 0..frames {
        let mut lease = pool
            .acquire(descriptor(layout, i as i64 * 16))
            .expect("acquire");
        if let Some(cpu) = lease.cpu_data_mut() {
            cpu.fill(0x5a);
        }
        black_box(lease.cpu_data().map(|data| data[0]));
        let (submitted, signal) = lease.submit(request(i as i64 * 16));
        signal.signal();
        let _ = submitted
            .complete(PresentFeedback::presented(
                Timestamp::from_millis(i as i64 * 16),
                i,
            ))
            .expect("complete")
            .into_receipt();
    }
    let inplace_ns = start.elapsed().as_nanos() as f64 / frames as f64;
    let stats = pool.stats();
    println!(
        "acquire_inplace ns_per_frame={inplace_ns:.0} bytes_copied_per_frame=0 allocations={} reuses={}",
        stats.allocations, stats.reuses
    );
}
