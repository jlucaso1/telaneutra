//! IEC 61937 burst framing for passthrough: one codec frame in,
//! one burst-period of carrier bytes out.
//!
//! A burst is a 4-word preamble (`Pa Pb Pc Pd`, little-endian
//! 16-bit words on the link), the codec frame byte-swapped into
//! 16-bit words (the bitstreams are big-endian; the link words are
//! little-endian), and zero padding to the carrier's burst period.
//! The receiver syncs on `Pa/Pb`, reads the data type from `Pc`
//! and the payload length in bits from `Pd`.
//!
//! Framing is pure and loopback-testable: [`parse_burst`] is the
//! exact inverse of [`frame_burst`], which is how the fake device
//! and the tests prove what a receiver would see. Syncword
//! validation rejects payloads that are not the codec they claim
//! to be before they reach a receiver at full volume.

use crate::error::AudioError;
use crate::output::PassthroughFormat;

/// Burst preamble sync words.
pub const PA: u16 = 0xF872;
/// Second preamble sync word.
pub const PB: u16 = 0x4E1F;

/// IEC 61937 data type (`Pc` low bits) for a codec. DTS has three
/// types by frame size; the core type used here is type I, which
/// receivers accept for the 512-sample core frames this crate
/// frames. TrueHD/DTS-HD ride HBR bursts (MAT / DTS-HD packing is
/// the payload's own structure; the burst envelope is this).
pub const fn data_type(codec: PassthroughFormat) -> u16 {
    match codec {
        PassthroughFormat::Ac3 => 0x01,
        PassthroughFormat::Dts => 0x0B,
        PassthroughFormat::DtsHd => 0x11,
        PassthroughFormat::Eac3 => 0x15,
        PassthroughFormat::TrueHd => 0x16,
    }
}

/// Codec for an IEC 61937 data type, when this crate knows it.
pub const fn codec_for_data_type(data_type: u16) -> Option<PassthroughFormat> {
    match data_type & 0x1F {
        0x01 => Some(PassthroughFormat::Ac3),
        0x0B..=0x0D => Some(PassthroughFormat::Dts),
        0x11 => Some(PassthroughFormat::DtsHd),
        0x15 => Some(PassthroughFormat::Eac3),
        0x16 => Some(PassthroughFormat::TrueHd),
        _ => None,
    }
}

/// Whether `payload` starts with `codec`'s syncword. A payload
/// that fails this is not that codec, whatever the container said.
pub fn has_sync(codec: PassthroughFormat, payload: &[u8]) -> bool {
    match codec {
        // AC-3 / E-AC-3 syncframe: 0x0B77.
        PassthroughFormat::Ac3 | PassthroughFormat::Eac3 => {
            payload.len() >= 2 && payload[0] == 0x0B && payload[1] == 0x77
        }
        // DTS core sync: 0x7FFE8001 (14-bit-packed variants are
        // not framed here; they need unpacking first).
        PassthroughFormat::Dts | PassthroughFormat::DtsHd => {
            payload.len() >= 4 && payload[..4] == [0x7F, 0xFE, 0x80, 0x01]
        }
        // TrueHD major sync sits 4 bytes into the access unit:
        // 0xF8726FBA after the 16-bit length + 16-bit check.
        PassthroughFormat::TrueHd => {
            payload.len() >= 8 && payload[4..8] == [0xF8, 0x72, 0x6F, 0xBA]
        }
    }
}

/// Frame one codec frame into one IEC 61937 burst on `codec`'s
/// carrier. The result is exactly `carrier.burst_bytes` long.
///
/// Refuses typed when the payload has no syncword for the codec
/// or cannot fit the burst (a frame that big belongs to a
/// different carrier, e.g. E-AC-3 offered as AC-3).
pub fn frame_burst(codec: PassthroughFormat, payload: &[u8]) -> Result<Vec<u8>, AudioError> {
    let carrier = codec.carrier();
    if payload.is_empty() || !has_sync(codec, payload) {
        return Err(AudioError::InvalidPacket {
            size: payload.len(),
        });
    }
    if payload.len() + 8 > carrier.burst_bytes {
        return Err(AudioError::InvalidPacket {
            size: payload.len(),
        });
    }
    let mut burst = vec![0u8; carrier.burst_bytes];
    let words = [PA, PB, data_type(codec), (payload.len() * 8) as u16];
    for (index, word) in words.iter().enumerate() {
        burst[index * 2..index * 2 + 2].copy_from_slice(&word.to_le_bytes());
    }
    // Byte-swap payload into link words; an odd trailing byte
    // pairs with a zero pad byte (Pd still counts real bits).
    for (index, pair) in payload.chunks(2).enumerate() {
        let offset = 8 + index * 2;
        burst[offset] = *pair.get(1).unwrap_or(&0);
        burst[offset + 1] = pair[0];
    }
    Ok(burst)
}

/// One parsed burst: the codec it declares and its payload,
/// un-swapped back to codec byte order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBurst {
    /// Codec from the `Pc` data type.
    pub codec: PassthroughFormat,
    /// Codec frame bytes, exactly `Pd / 8` of them.
    pub payload: Vec<u8>,
}

/// Parse one IEC 61937 burst (the receiver's view). `burst` may
/// be longer than one period; only the first burst is read.
/// Returns `None` on bad sync, unknown data type, or a payload
/// length that overruns the buffer.
pub fn parse_burst(burst: &[u8]) -> Option<ParsedBurst> {
    if burst.len() < 8 {
        return None;
    }
    let word = |index: usize| u16::from_le_bytes([burst[index * 2], burst[index * 2 + 1]]);
    if word(0) != PA || word(1) != PB {
        return None;
    }
    let codec = codec_for_data_type(word(2))?;
    let payload_bits = word(3) as usize;
    if payload_bits % 8 != 0 {
        return None;
    }
    let payload_len = payload_bits / 8;
    if 8 + payload_len > burst.len() {
        return None;
    }
    let mut payload = Vec::with_capacity(payload_len);
    for index in 0..payload_len.div_ceil(2) {
        let offset = 8 + index * 2;
        // Inverse of frame_burst's swap; the pad byte of an odd
        // final pair is dropped by the payload_len bound.
        if payload.len() < payload_len {
            payload.push(burst[offset + 1]);
        }
        if payload.len() < payload_len {
            payload.push(burst[offset]);
        }
    }
    Some(ParsedBurst { codec, payload })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ac3_frame(bytes: usize) -> Vec<u8> {
        let mut frame = vec![0xA5u8; bytes];
        frame[0] = 0x0B;
        frame[1] = 0x77;
        frame
    }

    #[test]
    fn burst_roundtrips_every_codec() {
        let payloads: [(PassthroughFormat, Vec<u8>); 5] = [
            (PassthroughFormat::Ac3, ac3_frame(1_280)),
            (PassthroughFormat::Eac3, ac3_frame(2_048)),
            (
                PassthroughFormat::Dts,
                [vec![0x7F, 0xFE, 0x80, 0x01], vec![0x3C; 1_004]].concat(),
            ),
            (
                PassthroughFormat::DtsHd,
                [vec![0x7F, 0xFE, 0x80, 0x01], vec![0x3C; 4_092]].concat(),
            ),
            (
                PassthroughFormat::TrueHd,
                [
                    vec![0x00, 0x10, 0x00, 0x00, 0xF8, 0x72, 0x6F, 0xBA],
                    vec![0x5A; 2_040],
                ]
                .concat(),
            ),
        ];
        for (codec, payload) in payloads {
            let burst = frame_burst(codec, &payload).unwrap();
            assert_eq!(burst.len(), codec.carrier().burst_bytes, "{}", codec.name());
            // Padding after the payload is silence, not garbage: a
            // receiver that loses sync hears zeros, not noise.
            assert!(burst[8 + payload.len() + 1..].iter().all(|b| *b == 0));
            let parsed = parse_burst(&burst).expect("burst parses");
            assert_eq!(parsed.codec, codec);
            assert_eq!(parsed.payload, payload, "{}", codec.name());
        }
    }

    #[test]
    fn odd_payload_roundtrips() {
        let payload = ac3_frame(1_281);
        let burst = frame_burst(PassthroughFormat::Ac3, &payload).unwrap();
        assert_eq!(parse_burst(&burst).unwrap().payload, payload);
    }

    #[test]
    fn bad_sync_and_oversize_refuse_typed() {
        assert!(frame_burst(PassthroughFormat::Ac3, &[0u8; 512]).is_err());
        assert!(frame_burst(PassthroughFormat::Ac3, &ac3_frame(6_200)).is_err());
        assert!(frame_burst(PassthroughFormat::Dts, &ac3_frame(512)).is_err());
        assert!(parse_burst(&[0u8; 64]).is_none());
        assert!(parse_burst(&[]).is_none());
    }
}
