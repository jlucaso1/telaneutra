//! PipeWire output (Linux): dlopen'ed `libpipewire-0.3`, no
//! `pipewire`/`spa` crates.
//!
//! The stream offers SPA format params in preference order —
//! IEC 958 passthrough for the requested codec first, raw float
//! PCM second (when fallback is allowed) — and the format
//! PipeWire fixates in `param_changed` is the negotiation: if it
//! comes back IEC 958, the sink declared the codec and bursts
//! pass untouched; if raw, the caller is decoding to PCM at the
//! fixated rate/channels. Nothing is assumed from the offer.
//!
//! SPA pods are built and parsed by hand below (the pod format is
//! a stable wire ABI); that half compiles and tests everywhere.
//! The thread-loop/stream FFI is Linux-only and every symbol is
//! resolved at runtime, so a machine without PipeWire builds,
//! tests, and refuses typed at open.
//!
//! The device clock is `pw_stream_get_time_n`: graph ticks
//! converted to stream frames, minus queued/delay, paired with
//! the graph's monotonic `now`.

use super::*;

// SPA constants (spa/utils/type.h, spa/param/type.h,
// spa/param/format.h, spa/param/audio/format.h). Append-only
// enums; values are the ABI.
pub(crate) const SPA_TYPE_ID: u32 = 3;
pub(crate) const SPA_TYPE_INT: u32 = 4;
pub(crate) const SPA_TYPE_ARRAY: u32 = 13;
pub(crate) const SPA_TYPE_OBJECT: u32 = 15;
pub(crate) const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
pub(crate) const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub(crate) const SPA_PARAM_FORMAT: u32 = 4;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_AUDIO_FORMAT: u32 = 0x10001;
const SPA_FORMAT_AUDIO_RATE: u32 = 0x10003;
const SPA_FORMAT_AUDIO_CHANNELS: u32 = 0x10004;
const SPA_FORMAT_AUDIO_POSITION: u32 = 0x10005;
const SPA_FORMAT_AUDIO_IEC958_CODEC: u32 = 0x10006;

const SPA_MEDIA_TYPE_AUDIO: u32 = 1;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_MEDIA_SUBTYPE_IEC958: u32 = 3;
/// `SPA_AUDIO_FORMAT_F32_LE`.
const SPA_AUDIO_FORMAT_F32_LE: u32 = 0x11B;

/// `spa_audio_iec958_codec` value for a passthrough codec.
pub(crate) const fn iec958_codec(codec: PassthroughFormat) -> u32 {
    match codec {
        PassthroughFormat::Dts => 2,
        PassthroughFormat::Ac3 => 3,
        PassthroughFormat::Eac3 => 6,
        PassthroughFormat::TrueHd => 7,
        PassthroughFormat::DtsHd => 8,
    }
}

pub(crate) fn codec_for_iec958(value: u32) -> Option<PassthroughFormat> {
    match value {
        2 => Some(PassthroughFormat::Dts),
        3 => Some(PassthroughFormat::Ac3),
        6 => Some(PassthroughFormat::Eac3),
        7 => Some(PassthroughFormat::TrueHd),
        8 => Some(PassthroughFormat::DtsHd),
        _ => None,
    }
}

/// SPA channel positions (`spa_audio_channel`) for a count.
fn channel_positions(channels: u16) -> Vec<u32> {
    // FL FR FC LFE SL SR RC RL RR
    match channels {
        1 => vec![2], // MONO
        2 => vec![3, 4],
        6 => vec![3, 4, 5, 6, 7, 8],
        8 => vec![3, 4, 5, 6, 12, 13, 7, 8],
        _ => (0..channels as u32).map(|i| 3 + i).collect(),
    }
}

fn pad8(bytes: &mut Vec<u8>) {
    while !bytes.len().is_multiple_of(8) {
        bytes.push(0);
    }
}

fn push_pod(bytes: &mut Vec<u8>, pod_type: u32, body: &[u8]) {
    bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&pod_type.to_le_bytes());
    bytes.extend_from_slice(body);
    pad8(bytes);
}

fn push_prop_id(bytes: &mut Vec<u8>, key: u32, value: u32) {
    bytes.extend_from_slice(&key.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes()); // flags
    push_pod(bytes, SPA_TYPE_ID, &value.to_le_bytes());
}

fn push_prop_int(bytes: &mut Vec<u8>, key: u32, value: i32) {
    bytes.extend_from_slice(&key.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    push_pod(bytes, SPA_TYPE_INT, &value.to_le_bytes());
}

/// Build one `SPA_PARAM_EnumFormat` object pod offering either
/// raw float PCM at `format`, or IEC 958 passthrough of `codec`
/// on its carrier.
pub(crate) fn build_format_pod(
    format: StreamFormat,
    passthrough: Option<PassthroughFormat>,
) -> Vec<u8> {
    let mut props = Vec::new();
    push_prop_id(&mut props, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_AUDIO);
    match passthrough {
        Some(codec) => {
            let carrier = codec.carrier();
            push_prop_id(
                &mut props,
                SPA_FORMAT_MEDIA_SUBTYPE,
                SPA_MEDIA_SUBTYPE_IEC958,
            );
            push_prop_int(
                &mut props,
                SPA_FORMAT_AUDIO_RATE,
                carrier.sample_rate as i32,
            );
            push_prop_id(
                &mut props,
                SPA_FORMAT_AUDIO_IEC958_CODEC,
                iec958_codec(codec),
            );
        }
        None => {
            push_prop_id(&mut props, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
            push_prop_id(&mut props, SPA_FORMAT_AUDIO_FORMAT, SPA_AUDIO_FORMAT_F32_LE);
            push_prop_int(
                &mut props,
                SPA_FORMAT_AUDIO_RATE,
                format.sample_rate() as i32,
            );
            push_prop_int(
                &mut props,
                SPA_FORMAT_AUDIO_CHANNELS,
                format.channels() as i32,
            );
            // Position array: child pod (Id, size 4) + values.
            let positions = channel_positions(format.channels());
            let mut body = Vec::new();
            body.extend_from_slice(&4u32.to_le_bytes());
            body.extend_from_slice(&SPA_TYPE_ID.to_le_bytes());
            for position in &positions {
                body.extend_from_slice(&position.to_le_bytes());
            }
            props.extend_from_slice(&SPA_FORMAT_AUDIO_POSITION.to_le_bytes());
            props.extend_from_slice(&0u32.to_le_bytes());
            push_pod(&mut props, SPA_TYPE_ARRAY, &body);
        }
    }
    let mut pod = Vec::new();
    // Object body: object type + param id + props.
    let body_len = 8 + props.len();
    pod.extend_from_slice(&(body_len as u32).to_le_bytes());
    pod.extend_from_slice(&SPA_TYPE_OBJECT.to_le_bytes());
    pod.extend_from_slice(&SPA_TYPE_OBJECT_FORMAT.to_le_bytes());
    pod.extend_from_slice(&SPA_PARAM_ENUM_FORMAT.to_le_bytes());
    pod.extend_from_slice(&props);
    pad8(&mut pod);
    pod
}

/// A fixated format parsed from a `SPA_PARAM_Format` pod.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParsedFormat {
    pub iec958: bool,
    pub codec: Option<PassthroughFormat>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Parse a format object pod (the `param_changed` payload).
/// Tolerant reader: unknown props are skipped by size, choice
/// wrappers around scalar values are unwrapped one level.
pub(crate) fn parse_format_pod(pod: &[u8]) -> Option<ParsedFormat> {
    let read32 = |offset: usize| -> Option<u32> {
        pod.get(offset..offset + 4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
    };
    let size = read32(0)? as usize;
    if read32(4)? != SPA_TYPE_OBJECT {
        return None;
    }
    let end = (8 + size).min(pod.len());
    // Skip object type + id.
    let mut offset = 16usize;
    let mut parsed = ParsedFormat {
        iec958: false,
        codec: None,
        sample_rate: 0,
        channels: 0,
    };
    while offset + 16 <= end {
        let key = read32(offset)?;
        let value_size = read32(offset + 8)? as usize;
        let value_type = read32(offset + 12)?;
        let value_offset = offset + 16;
        // Choice pod: body is choice type + flags + child pod;
        // the fixated value is the first child.
        let scalar_offset = if value_type == 19 {
            value_offset + 16
        } else {
            value_offset
        };
        if let Some(value) = read32(scalar_offset) {
            match key {
                SPA_FORMAT_MEDIA_SUBTYPE => parsed.iec958 = value == SPA_MEDIA_SUBTYPE_IEC958,
                SPA_FORMAT_AUDIO_RATE => parsed.sample_rate = value,
                SPA_FORMAT_AUDIO_CHANNELS => parsed.channels = value as u16,
                SPA_FORMAT_AUDIO_IEC958_CODEC => parsed.codec = codec_for_iec958(value),
                _ => {}
            }
        }
        offset = value_offset + value_size.div_ceil(8) * 8;
    }
    if parsed.sample_rate == 0 {
        return None;
    }
    if parsed.channels == 0 {
        // IEC 958 format pods carry codec+rate only; channels
        // are the carrier's.
        parsed.channels = parsed.codec.map(|codec| codec.carrier().channels)?;
    }
    Some(parsed)
}

/// Whether libpipewire is present, without connecting to a daemon.
pub fn probe() -> Result<String, AudioError> {
    #[cfg(target_os = "linux")]
    {
        linux::probe()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(AudioError::OutputUnavailable {
            backend: Backend::PipeWire,
            message: "PipeWire output is Linux-only".to_string(),
        })
    }
}

/// Open the PipeWire output. Non-Linux fails typed, always.
pub fn open(config: &OutputConfig) -> Result<NegotiatedOutput, AudioError> {
    #[cfg(target_os = "linux")]
    {
        linux::open(config)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = config;
        Err(AudioError::OutputUnavailable {
            backend: Backend::PipeWire,
            message: "PipeWire output is Linux-only".to_string(),
        })
    }
}

/// Open PipeWire output. Off Linux this type exists for API
/// uniformity but can never be constructed.
pub struct PipeWireOutput {
    #[cfg(target_os = "linux")]
    inner: linux::Inner,
    #[cfg(not(target_os = "linux"))]
    _never: std::convert::Infallible,
}

impl AudioOutput for PipeWireOutput {
    fn backend(&self) -> Backend {
        Backend::PipeWire
    }

    fn format(&self) -> StreamFormat {
        #[cfg(target_os = "linux")]
        {
            self.inner.format
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.write_pcm(samples)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = samples;
            match self._never {}
        }
    }

    fn latency_frames(&self) -> u64 {
        #[cfg(target_os = "linux")]
        {
            self.inner.latency_frames()
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn written_frames(&self) -> u64 {
        #[cfg(target_os = "linux")]
        {
            self.inner.written
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn passthrough_support(&self) -> PassthroughSupport {
        #[cfg(target_os = "linux")]
        {
            self.inner.passthrough_support()
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        frame: &[u8],
    ) -> Result<usize, AudioError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.write_passthrough(format, frame)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (format, frame);
            match self._never {}
        }
    }

    fn negotiation(&self) -> Option<&Negotiation> {
        #[cfg(target_os = "linux")]
        {
            Some(&self.inner.negotiation)
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn device_clock(&self) -> Option<DeviceClockSample> {
        #[cfg(target_os = "linux")]
        {
            self.inner.device_clock()
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn flush(&mut self) -> Result<(), AudioError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.flush()
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }

    fn drain(&mut self) -> Result<(), AudioError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.drain()
        }
        #[cfg(not(target_os = "linux"))]
        {
            match self._never {}
        }
    }
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_pod_roundtrips() {
        let pod = build_format_pod(StreamFormat::stereo_48k(), None);
        let parsed = parse_format_pod(&pod).expect("pod parses");
        assert!(!parsed.iec958);
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.codec, None);
    }

    #[test]
    fn iec958_pod_roundtrips_every_codec() {
        for codec in PassthroughFormat::ALL {
            let pod = build_format_pod(StreamFormat::stereo_48k(), Some(codec));
            let parsed = parse_format_pod(&pod).expect("pod parses");
            assert!(parsed.iec958, "{}", codec.name());
            assert_eq!(parsed.codec, Some(codec));
            assert_eq!(parsed.sample_rate, codec.carrier().sample_rate);
            assert_eq!(parsed.channels, codec.carrier().channels);
        }
    }

    #[test]
    fn garbage_pod_refuses() {
        assert!(parse_format_pod(&[]).is_none());
        assert!(parse_format_pod(&[0u8; 64]).is_none());
    }

    #[test]
    fn probe_is_typed_off_linux() {
        if !cfg!(target_os = "linux") {
            assert!(probe().is_err());
        }
    }
}
