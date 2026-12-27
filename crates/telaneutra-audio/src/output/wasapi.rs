//! WASAPI output (Windows): raw COM vtables, no `windows` crate.
//!
//! `ole32.dll` is dlopen'ed for `CoInitializeEx` /
//! `CoCreateInstance`; every interface is called through its
//! vtable by slot index, which is the stable COM ABI. That keeps
//! the dependency count at zero beyond `libloading` and lets the
//! format-building half compile and test on every platform.
//!
//! Negotiation is real device probing, not assumption:
//! `GetMixFormat` + shared-mode `IsFormatSupported` for PCM, and
//! exclusive-mode `IsFormatSupported` with a
//! `WAVEFORMATEXTENSIBLE_IEC61937` format for each passthrough
//! codec. Passthrough then opens exclusive (the only mode where
//! bursts reach a receiver untouched); if exclusive initialize
//! fails and fallback is allowed, a fresh client opens shared
//! PCM and the negotiation says so.
//!
//! The device clock is `IAudioClock::GetPosition`: device frames
//! paired with the QPC instant they were valid at.

use super::*;

#[cfg(target_os = "windows")]
use std::collections::VecDeque;
#[cfg(target_os = "windows")]
use std::ffi::c_void;

/// COM GUID, layout-identical to the Win32 `GUID`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub struct Guid {
    /// First field.
    pub data1: u32,
    /// Second field.
    pub data2: u16,
    /// Third field.
    pub data3: u16,
    /// Remaining bytes.
    pub data4: [u8; 8],
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const fn guid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
    Guid {
        data1,
        data2,
        data3,
        data4,
    }
}

/// `KSDATAFORMAT_SUBTYPE_*` tail shared by the audio subtypes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const KS_TAIL: [u8; 8] = [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

/// SubFormat GUID for a passthrough codec
/// (`KSDATAFORMAT_SUBTYPE_IEC61937_*`, ksmedia.h).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn passthrough_subformat(codec: PassthroughFormat) -> Guid {
    match codec {
        // WAVE_FORMAT_DOLBY_AC3_SPDIF (0x0092).
        PassthroughFormat::Ac3 => guid(0x0000_0092, 0x0000, 0x0010, KS_TAIL),
        PassthroughFormat::Dts => guid(0x0000_0008, 0x0000, 0x0010, KS_TAIL),
        // CEA-861 types carry 0x0CEA in the second field.
        PassthroughFormat::Eac3 => guid(0x0000_000A, 0x0CEA, 0x0010, KS_TAIL),
        PassthroughFormat::DtsHd => guid(0x0000_000B, 0x0CEA, 0x0010, KS_TAIL),
        // Dolby MLP / MAT 1.0 (TrueHD).
        PassthroughFormat::TrueHd => guid(0x0000_000C, 0x0CEA, 0x0010, KS_TAIL),
    }
}

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const SUBFORMAT_FLOAT: Guid = guid(0x0000_0003, 0x0000, 0x0010, KS_TAIL);
/// `KSDATAFORMAT_SUBTYPE_PCM`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const SUBFORMAT_PCM: Guid = guid(0x0000_0001, 0x0000, 0x0010, KS_TAIL);

/// Speaker mask for a channel count (`KSAUDIO_SPEAKER_*`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn channel_mask(channels: u16) -> u32 {
    match channels {
        1 => 0x4,   // front center
        2 => 0x3,   // FL | FR
        6 => 0x60F, // 5.1 surround
        8 => 0x63F, // 7.1 surround
        _ => 0,
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// `WAVEFORMATEXTENSIBLE_IEC61937` bytes (52) for `codec` at
/// 48 kHz content rate, ready to hand to `IsFormatSupported` /
/// `Initialize`. Layout per ksmedia.h: extensible format, then
/// encoded rate / channel count / average bytes.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn iec61937_format_bytes(codec: PassthroughFormat) -> [u8; 52] {
    let carrier = codec.carrier();
    let block_align = carrier.channels * 2;
    let mut bytes = [0u8; 52];
    put16(&mut bytes, 0, 0xFFFE); // WAVE_FORMAT_EXTENSIBLE
    put16(&mut bytes, 2, carrier.channels);
    put32(&mut bytes, 4, carrier.sample_rate);
    put32(&mut bytes, 8, carrier.sample_rate * block_align as u32);
    put16(&mut bytes, 12, block_align);
    put16(&mut bytes, 14, 16); // bits per sample on the link
    put16(&mut bytes, 16, 34); // cbSize: extensible + IEC61937 tail
    put16(&mut bytes, 18, 16); // valid bits per sample
    put32(
        &mut bytes,
        20,
        channel_mask(match codec {
            PassthroughFormat::DtsHd | PassthroughFormat::TrueHd => 8,
            PassthroughFormat::Eac3 => 6,
            _ => 2,
        }),
    );
    let subformat = passthrough_subformat(codec);
    put32(&mut bytes, 24, subformat.data1);
    put16(&mut bytes, 28, subformat.data2);
    put16(&mut bytes, 30, subformat.data3);
    bytes[32..40].copy_from_slice(&subformat.data4);
    put32(&mut bytes, 40, 48_000); // encoded content rate
    put32(
        &mut bytes,
        44,
        match codec {
            PassthroughFormat::DtsHd | PassthroughFormat::TrueHd => 8,
            PassthroughFormat::Ac3 | PassthroughFormat::Eac3 | PassthroughFormat::Dts => 6,
        },
    );
    put32(&mut bytes, 48, 0); // average bytes/sec: ignored for these formats
    bytes
}

/// `WAVEFORMATEXTENSIBLE` bytes (40) for float32 PCM.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn pcm_float_format_bytes(format: StreamFormat) -> [u8; 40] {
    let channels = format.channels();
    let block_align = channels * 4;
    let mut bytes = [0u8; 40];
    put16(&mut bytes, 0, 0xFFFE);
    put16(&mut bytes, 2, channels);
    put32(&mut bytes, 4, format.sample_rate());
    put32(&mut bytes, 8, format.sample_rate() * block_align as u32);
    put16(&mut bytes, 12, block_align);
    put16(&mut bytes, 14, 32);
    put16(&mut bytes, 16, 22); // cbSize
    put16(&mut bytes, 18, 32); // valid bits
    put32(&mut bytes, 20, channel_mask(channels));
    put32(&mut bytes, 24, SUBFORMAT_FLOAT.data1);
    put16(&mut bytes, 28, SUBFORMAT_FLOAT.data2);
    put16(&mut bytes, 30, SUBFORMAT_FLOAT.data3);
    bytes[32..40].copy_from_slice(&SUBFORMAT_FLOAT.data4);
    bytes
}

/// Whether WASAPI can be used here, without opening a device.
pub fn probe() -> Result<String, AudioError> {
    #[cfg(target_os = "windows")]
    {
        // Presence of ole32 is the platform fact; device presence
        // is decided at open.
        let _ole32 = load_library("ole32", &["ole32.dll"])?;
        Ok("WASAPI via ole32 COM; device decides at open".to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(AudioError::OutputUnavailable {
            backend: Backend::Wasapi,
            message: "WASAPI is Windows-only".to_string(),
        })
    }
}

/// Open the WASAPI output. Non-Windows fails typed, always.
pub fn open(config: &OutputConfig) -> Result<NegotiatedOutput, AudioError> {
    #[cfg(target_os = "windows")]
    {
        windows::open(config)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = config;
        Err(AudioError::OutputUnavailable {
            backend: Backend::Wasapi,
            message: "WASAPI is Windows-only".to_string(),
        })
    }
}

/// Open WASAPI output. On non-Windows this type exists so the API
/// is uniform, but it can never be constructed.
pub struct WasapiOutput {
    #[cfg(target_os = "windows")]
    inner: windows::Inner,
    #[cfg(not(target_os = "windows"))]
    _never: std::convert::Infallible,
}

impl AudioOutput for WasapiOutput {
    fn backend(&self) -> Backend {
        Backend::Wasapi
    }

    fn format(&self) -> StreamFormat {
        #[cfg(target_os = "windows")]
        {
            self.inner.format
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn write(&mut self, samples: &[f32]) -> Result<usize, AudioError> {
        #[cfg(target_os = "windows")]
        {
            self.inner.write_pcm(samples)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = samples;
            match self._never {}
        }
    }

    fn latency_frames(&self) -> u64 {
        #[cfg(target_os = "windows")]
        {
            self.inner.latency_frames()
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn written_frames(&self) -> u64 {
        #[cfg(target_os = "windows")]
        {
            self.inner.written
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn passthrough_support(&self) -> PassthroughSupport {
        #[cfg(target_os = "windows")]
        {
            self.inner.passthrough_support()
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn write_passthrough(
        &mut self,
        format: PassthroughFormat,
        frame: &[u8],
    ) -> Result<usize, AudioError> {
        #[cfg(target_os = "windows")]
        {
            self.inner.write_passthrough(format, frame)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (format, frame);
            match self._never {}
        }
    }

    fn negotiation(&self) -> Option<&Negotiation> {
        #[cfg(target_os = "windows")]
        {
            Some(&self.inner.negotiation)
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn device_clock(&self) -> Option<DeviceClockSample> {
        #[cfg(target_os = "windows")]
        {
            self.inner.device_clock()
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn flush(&mut self) -> Result<(), AudioError> {
        #[cfg(target_os = "windows")]
        {
            self.inner.flush()
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }

    fn drain(&mut self) -> Result<(), AudioError> {
        #[cfg(target_os = "windows")]
        {
            self.inner.drain()
        }
        #[cfg(not(target_os = "windows"))]
        {
            match self._never {}
        }
    }
}

#[cfg(target_os = "windows")]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iec61937_format_layout() {
        let ac3 = iec61937_format_bytes(PassthroughFormat::Ac3);
        assert_eq!(u16::from_le_bytes([ac3[0], ac3[1]]), 0xFFFE);
        assert_eq!(u16::from_le_bytes([ac3[2], ac3[3]]), 2);
        assert_eq!(u32::from_le_bytes(ac3[4..8].try_into().unwrap()), 48_000);
        assert_eq!(u16::from_le_bytes([ac3[16], ac3[17]]), 34);
        assert_eq!(
            u32::from_le_bytes(ac3[24..28].try_into().unwrap()),
            0x0000_0092
        );
        assert_eq!(u32::from_le_bytes(ac3[40..44].try_into().unwrap()), 48_000);

        let eac3 = iec61937_format_bytes(PassthroughFormat::Eac3);
        assert_eq!(u32::from_le_bytes(eac3[4..8].try_into().unwrap()), 192_000);
        assert_eq!(u16::from_le_bytes([eac3[28], eac3[29]]), 0x0CEA);

        let truehd = iec61937_format_bytes(PassthroughFormat::TrueHd);
        assert_eq!(u16::from_le_bytes([truehd[2], truehd[3]]), 8);
        assert_eq!(
            u32::from_le_bytes(truehd[4..8].try_into().unwrap()),
            192_000
        );
    }

    #[test]
    fn pcm_float_format_layout() {
        let bytes = pcm_float_format_bytes(StreamFormat::stereo_48k());
        assert_eq!(u16::from_le_bytes([bytes[16], bytes[17]]), 22);
        assert_eq!(
            u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
            SUBFORMAT_FLOAT.data1
        );
        assert_eq!(channel_mask(2), 0x3);
        assert_eq!(channel_mask(6), 0x60F);
    }

    #[test]
    fn probe_is_typed_off_windows() {
        if cfg!(target_os = "windows") {
            assert!(probe().is_ok());
        } else {
            assert!(matches!(
                probe(),
                Err(AudioError::OutputUnavailable {
                    backend: Backend::Wasapi,
                    ..
                })
            ));
        }
    }
}
