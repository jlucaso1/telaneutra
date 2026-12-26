//! Format negotiation: what the caller wants vs what the device
//! actually agreed to, as a typed, inspectable result.
//!
//! Passthrough is never assumed. A backend first learns the
//! device's capabilities ([`DeviceCaps`]: from PipeWire format
//! params, WASAPI `IsFormatSupported` probes, or a fake in tests),
//! then [`negotiate`] picks, in order:
//!
//! 1. the requested passthrough codec on its IEC 61937 carrier, if
//!    the device declares that codec;
//! 2. PCM at the requested format, if the device takes it as-is;
//! 3. PCM at the nearest device format (rate/channel conversion is
//!    then the pipeline resampler's job, declared in the result);
//! 4. nothing — a typed refusal the caller sees, never a silent
//!    decode or a silent sink.
//!
//! The same pure function drives the real backends and the fake
//! loopback device, so the negotiation matrix is testable without
//! hardware.

use crate::format::StreamFormat;
use crate::output::PassthroughFormat;

/// IEC 61937 carrier a passthrough codec rides on: the PCM-shaped
/// stream the device must accept for the receiver to see bursts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CarrierFormat {
    /// Link sample rate in Hz (192 kHz for E-AC-3 and HBR).
    pub sample_rate: u32,
    /// Link channel count (2 for S/PDIF-style, 8 for HBR).
    pub channels: u16,
    /// Bits per sample on the link. Always 16: IEC 61937 bursts
    /// are 16-bit words even for 24-bit codecs.
    pub bits_per_sample: u16,
    /// Bytes per burst period, preamble and padding included.
    /// One codec frame occupies exactly one burst.
    pub burst_bytes: usize,
}

impl CarrierFormat {
    /// Carrier as a [`StreamFormat`] (rate/channels), for clock
    /// accounting in carrier frames.
    pub fn stream_format(self) -> StreamFormat {
        // Carrier constants below are all in StreamFormat's range.
        StreamFormat::new(self.sample_rate, self.channels).expect("carrier format is valid")
    }

    /// Carrier frames per burst.
    pub const fn burst_frames(self) -> usize {
        self.burst_bytes / (self.channels as usize * 2)
    }
}

impl PassthroughFormat {
    /// Every passthrough format, for probing.
    pub const ALL: [Self; 5] = [Self::Ac3, Self::Eac3, Self::Dts, Self::DtsHd, Self::TrueHd];

    /// IEC 61937 carrier for this codec at 48 kHz content rate
    /// (the 44.1 kHz family scales by 176.4/192 on HBR; content
    /// rates other than 48 kHz are refused at negotiation rather
    /// than silently reclocked).
    pub const fn carrier(self) -> CarrierFormat {
        match self {
            // 1536 content samples per frame, 48 kHz stereo link.
            Self::Ac3 => CarrierFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 16,
                burst_bytes: 6_144,
            },
            // Link runs at 4x content rate (192 kHz), one line.
            Self::Eac3 => CarrierFormat {
                sample_rate: 192_000,
                channels: 2,
                bits_per_sample: 16,
                burst_bytes: 24_576,
            },
            // 512 content samples per core frame.
            Self::Dts => CarrierFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 16,
                burst_bytes: 2_048,
            },
            // HBR: 192 kHz, 8 channels.
            Self::DtsHd => CarrierFormat {
                sample_rate: 192_000,
                channels: 8,
                bits_per_sample: 16,
                burst_bytes: 32_768,
            },
            Self::TrueHd => CarrierFormat {
                sample_rate: 192_000,
                channels: 8,
                bits_per_sample: 16,
                burst_bytes: 61_440,
            },
        }
    }
}

/// What a device declared it can do. Backends fill this from real
/// probes; tests fill it by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCaps {
    /// PCM formats the device accepts without conversion. Empty
    /// means "any PCM, the backend converts" (shared-mode WASAPI,
    /// PipeWire with conversion) — negotiation then reports the
    /// requested format as exact, and the backend owns conversion.
    pub pcm_formats: Vec<StreamFormat>,
    /// The device's preferred PCM format (mix format / graph
    /// rate), used when the requested format is not in
    /// `pcm_formats`. `None` falls back to the first declared
    /// format.
    pub preferred_pcm: Option<StreamFormat>,
    /// Passthrough codecs the device declared (sink IEC 958 codec
    /// list, WASAPI exclusive-format probes).
    pub passthrough: Vec<PassthroughFormat>,
    /// Whether passthrough requires exclusive device access
    /// (WASAPI) vs riding the shared graph (PipeWire).
    pub passthrough_exclusive: bool,
}

impl DeviceCaps {
    /// Caps for a backend that converts PCM itself and declares
    /// no passthrough (ALSA default, null sink).
    pub fn pcm_any() -> Self {
        Self {
            pcm_formats: Vec::new(),
            preferred_pcm: None,
            passthrough: Vec::new(),
            passthrough_exclusive: false,
        }
    }
}

/// What the caller asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiationRequest {
    /// PCM format the pipeline produces (and decodes to, when
    /// passthrough falls back).
    pub pcm: StreamFormat,
    /// Passthrough codec to prefer, when the stream carries one.
    pub passthrough: Option<PassthroughFormat>,
    /// Content sample rate of the passthrough stream. Only the
    /// 48 kHz family carrier is wired; other rates refuse
    /// passthrough explicitly instead of reclocking.
    pub content_sample_rate: u32,
    /// Accept PCM decode when passthrough is unavailable. When
    /// false, an unavailable codec is a refusal, not a fallback.
    pub allow_pcm_fallback: bool,
}

impl NegotiationRequest {
    /// Plain PCM request, no passthrough.
    pub const fn pcm(pcm: StreamFormat) -> Self {
        Self {
            pcm,
            passthrough: None,
            content_sample_rate: 48_000,
            allow_pcm_fallback: true,
        }
    }
}

/// The format a device actually agreed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedFormat {
    /// PCM at this format. `converted` is true when it differs
    /// from the request and the pipeline must resample/remix.
    Pcm {
        /// Agreed PCM format.
        format: StreamFormat,
        /// True when `format` differs from the requested PCM.
        converted: bool,
    },
    /// Bitstream passthrough of `codec` on `carrier`. PCM writes
    /// are refused on such an output; `write_passthrough` frames
    /// each codec frame into one IEC 61937 burst.
    Passthrough {
        /// Agreed codec.
        codec: PassthroughFormat,
        /// Agreed IEC 61937 carrier.
        carrier: CarrierFormat,
        /// True when the device was taken exclusively.
        exclusive: bool,
    },
}

impl NegotiatedFormat {
    /// The stream format clock accounting runs in (PCM format, or
    /// carrier rate/channels for passthrough).
    pub fn stream_format(self) -> StreamFormat {
        match self {
            Self::Pcm { format, .. } => format,
            Self::Passthrough { carrier, .. } => carrier.stream_format(),
        }
    }

    /// Whether this is a passthrough agreement.
    pub const fn is_passthrough(self) -> bool {
        matches!(self, Self::Passthrough { .. })
    }
}

/// Negotiation outcome plus the human-readable reason, so a
/// fallback is visible in logs and UI instead of silent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Negotiation {
    /// What was agreed.
    pub format: NegotiatedFormat,
    /// Why: exact match, device conversion, codec not declared,
    /// exclusive access refused, ...
    pub reason: String,
}

/// Why negotiation refused outright.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NegotiationRefusal {
    /// Passthrough was required (`allow_pcm_fallback = false`)
    /// and the device does not declare the codec.
    PassthroughNotDeclared {
        /// Codec that was required.
        codec: PassthroughFormat,
    },
    /// Passthrough content rate has no wired carrier.
    UnsupportedContentRate {
        /// Codec that was required.
        codec: PassthroughFormat,
        /// Content rate that was asked for.
        content_sample_rate: u32,
    },
    /// The device declared no usable PCM format at all.
    NoPcmFormat,
}

impl std::fmt::Display for NegotiationRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PassthroughNotDeclared { codec } => {
                write!(f, "device does not declare {} passthrough", codec.name())
            }
            Self::UnsupportedContentRate {
                codec,
                content_sample_rate,
            } => write!(
                f,
                "{} passthrough at {content_sample_rate} Hz content rate has no wired carrier \
                 (48 kHz family only)",
                codec.name()
            ),
            Self::NoPcmFormat => write!(f, "device declared no PCM format"),
        }
    }
}

impl std::error::Error for NegotiationRefusal {}

/// Pick the agreed format for `request` against `caps`. Pure:
/// same inputs, same agreement, on every backend and in tests.
pub fn negotiate(
    caps: &DeviceCaps,
    request: NegotiationRequest,
) -> Result<Negotiation, NegotiationRefusal> {
    if let Some(codec) = request.passthrough {
        if request.content_sample_rate != 48_000 {
            if request.allow_pcm_fallback {
                return pcm_negotiation(
                    caps,
                    request,
                    format!(
                        "{} passthrough at {} Hz has no wired carrier; decoding to PCM",
                        codec.name(),
                        request.content_sample_rate
                    ),
                );
            }
            return Err(NegotiationRefusal::UnsupportedContentRate {
                codec,
                content_sample_rate: request.content_sample_rate,
            });
        }
        if caps.passthrough.contains(&codec) {
            return Ok(Negotiation {
                format: NegotiatedFormat::Passthrough {
                    codec,
                    carrier: codec.carrier(),
                    exclusive: caps.passthrough_exclusive,
                },
                reason: format!(
                    "device declares {} passthrough{}",
                    codec.name(),
                    if caps.passthrough_exclusive {
                        " (exclusive)"
                    } else {
                        ""
                    }
                ),
            });
        }
        if !request.allow_pcm_fallback {
            return Err(NegotiationRefusal::PassthroughNotDeclared { codec });
        }
        return pcm_negotiation(
            caps,
            request,
            format!(
                "device does not declare {} passthrough; decoding to PCM",
                codec.name()
            ),
        );
    }
    pcm_negotiation(caps, request, "PCM requested".to_string())
}

fn pcm_negotiation(
    caps: &DeviceCaps,
    request: NegotiationRequest,
    reason: String,
) -> Result<Negotiation, NegotiationRefusal> {
    if caps.pcm_formats.is_empty() {
        // Backend converts: requested format is the agreement.
        return Ok(Negotiation {
            format: NegotiatedFormat::Pcm {
                format: request.pcm,
                converted: false,
            },
            reason,
        });
    }
    if caps.pcm_formats.contains(&request.pcm) {
        return Ok(Negotiation {
            format: NegotiatedFormat::Pcm {
                format: request.pcm,
                converted: false,
            },
            reason: format!("{reason}; device takes the requested PCM format exactly"),
        });
    }
    // Nearest declared format: prefer the device's own preference,
    // else same channels at the closest rate, else closest rate.
    let chosen = caps
        .preferred_pcm
        .filter(|preferred| caps.pcm_formats.contains(preferred))
        .unwrap_or_else(|| {
            *caps
                .pcm_formats
                .iter()
                .min_by_key(|format| {
                    let channel_penalty = if format.channels() == request.pcm.channels() {
                        0u64
                    } else {
                        1_000_000
                    };
                    channel_penalty
                        + (format.sample_rate() as i64 - request.pcm.sample_rate() as i64)
                            .unsigned_abs()
                })
                .expect("pcm_formats checked non-empty")
        });
    Ok(Negotiation {
        format: NegotiatedFormat::Pcm {
            format: chosen,
            converted: chosen != request.pcm,
        },
        reason: format!(
            "{reason}; device PCM is {} Hz/{}ch, pipeline converts from {} Hz/{}ch",
            chosen.sample_rate(),
            chosen.channels(),
            request.pcm.sample_rate(),
            request.pcm.channels()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(rate: u32, channels: u16) -> StreamFormat {
        StreamFormat::new(rate, channels).unwrap()
    }

    fn caps() -> DeviceCaps {
        DeviceCaps {
            pcm_formats: vec![fmt(48_000, 2), fmt(44_100, 2), fmt(48_000, 6)],
            preferred_pcm: Some(fmt(48_000, 2)),
            passthrough: vec![PassthroughFormat::Ac3, PassthroughFormat::Eac3],
            passthrough_exclusive: true,
        }
    }

    #[test]
    fn declared_passthrough_wins_with_carrier() {
        let request = NegotiationRequest {
            passthrough: Some(PassthroughFormat::Eac3),
            ..NegotiationRequest::pcm(fmt(48_000, 6))
        };
        let agreed = negotiate(&caps(), request).unwrap();
        assert_eq!(
            agreed.format,
            NegotiatedFormat::Passthrough {
                codec: PassthroughFormat::Eac3,
                carrier: PassthroughFormat::Eac3.carrier(),
                exclusive: true,
            }
        );
        assert_eq!(agreed.format.stream_format(), fmt(192_000, 2));
    }

    #[test]
    fn undeclared_passthrough_falls_back_visibly_or_refuses() {
        let mut request = NegotiationRequest {
            passthrough: Some(PassthroughFormat::TrueHd),
            ..NegotiationRequest::pcm(fmt(48_000, 2))
        };
        let agreed = negotiate(&caps(), request).unwrap();
        assert!(matches!(
            agreed.format,
            NegotiatedFormat::Pcm {
                converted: false,
                ..
            }
        ));
        assert!(agreed.reason.contains("TrueHD"), "{}", agreed.reason);

        request.allow_pcm_fallback = false;
        assert_eq!(
            negotiate(&caps(), request),
            Err(NegotiationRefusal::PassthroughNotDeclared {
                codec: PassthroughFormat::TrueHd
            })
        );
    }

    #[test]
    fn pcm_exact_nearest_and_backend_converts() {
        let exact = negotiate(&caps(), NegotiationRequest::pcm(fmt(44_100, 2))).unwrap();
        assert_eq!(
            exact.format,
            NegotiatedFormat::Pcm {
                format: fmt(44_100, 2),
                converted: false
            }
        );
        // 96 kHz stereo is not declared; preferred 48 kHz wins and
        // conversion is declared, not hidden.
        let converted = negotiate(&caps(), NegotiationRequest::pcm(fmt(96_000, 2))).unwrap();
        assert_eq!(
            converted.format,
            NegotiatedFormat::Pcm {
                format: fmt(48_000, 2),
                converted: true
            }
        );
        let any = negotiate(
            &DeviceCaps::pcm_any(),
            NegotiationRequest::pcm(fmt(96_000, 2)),
        )
        .unwrap();
        assert_eq!(
            any.format,
            NegotiatedFormat::Pcm {
                format: fmt(96_000, 2),
                converted: false
            }
        );
    }

    #[test]
    fn non_48k_passthrough_content_refuses_or_falls_back() {
        let mut request = NegotiationRequest {
            passthrough: Some(PassthroughFormat::Ac3),
            content_sample_rate: 44_100,
            ..NegotiationRequest::pcm(fmt(44_100, 2))
        };
        let agreed = negotiate(&caps(), request).unwrap();
        assert!(!agreed.format.is_passthrough());
        request.allow_pcm_fallback = false;
        assert!(matches!(
            negotiate(&caps(), request),
            Err(NegotiationRefusal::UnsupportedContentRate { .. })
        ));
    }

    #[test]
    fn carriers_are_consistent() {
        for codec in PassthroughFormat::ALL {
            let carrier = codec.carrier();
            assert_eq!(carrier.bits_per_sample, 16);
            assert_eq!(
                carrier.burst_frames() * carrier.channels as usize * 2,
                carrier.burst_bytes,
                "{}",
                codec.name()
            );
        }
        assert_eq!(PassthroughFormat::Ac3.carrier().burst_frames(), 1_536);
        assert_eq!(PassthroughFormat::TrueHd.carrier().burst_frames(), 3_840);
    }
}
