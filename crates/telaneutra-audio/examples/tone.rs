//! Synthetic-tone proof, printable: 440 Hz 44.1 kHz stereo in,
//! 48 kHz stereo out at gain 0.5 through the full pipeline into a
//! capturing null sink. Prints frame count, RMS, and the PCM hash
//! pinned by tests/tone_proof.rs.

use telaneutra_audio::{
    AudioPipeline, NullOutput, PcmBuffer, PipelineConfig, StreamFormat, pcm_hash, pcm_rms,
    sine_tone,
};
use telaneutra_video::time::{MonotonicInstant, Timestamp};

fn main() {
    let in_format = StreamFormat::new(44_100, 2).expect("valid format");
    let out_format = StreamFormat::stereo_48k();
    let mut pipeline = AudioPipeline::new(
        NullOutput::capturing(out_format),
        PipelineConfig::default(),
        Timestamp::ZERO,
        MonotonicInstant::from_nanos(0),
    );
    pipeline.volume_mut().set_gain(0.5);
    let tone = sine_tone(in_format, 440.0, 44_100, 0.5);
    let mut written = 0usize;
    let (mut frames_in, mut queued, mut dropped) = (0usize, 0usize, 0usize);
    for chunk in tone.samples.chunks(8_820) {
        let part = PcmBuffer::new(in_format, chunk.to_vec(), None);
        let push = pipeline.push_pcm(&part);
        frames_in += push.frames_in;
        queued += push.frames_queued;
        dropped += push.frames_dropped;
        while pipeline.buffered_frames() > 0 {
            written += pipeline
                .pump(MonotonicInstant::from_nanos(1_000_000_000))
                .expect("null sink write")
                .frames_written;
        }
    }
    let flush = pipeline.flush_input();
    while pipeline.buffered_frames() > 0 {
        written += pipeline
            .pump(MonotonicInstant::from_nanos(1_000_000_000))
            .expect("null sink write")
            .frames_written;
    }
    let captured = pipeline.output().captured().expect("capturing sink");
    let middle = &captured[captured.len() / 4..captured.len() * 3 / 4];
    println!(
        "frames_in={frames_in} queued={queued} flushed={} dropped={dropped}",
        flush.frames_queued
    );
    println!("frames_written={written}");
    println!("rms_middle={:.5} (expected ~0.17678)", pcm_rms(middle));
    println!("pcm_hash={:#018x}", pcm_hash(captured));
}
