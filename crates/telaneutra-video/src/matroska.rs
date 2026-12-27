//! Pure Matroska/WebM demuxer over a [`RangeReader`].
//!
//! Parses EBML structure — header, SeekHead, Info, Tracks, Cues,
//! Clusters and block headers — without copying media payloads: blocks
//! are returned as [`ByteRange`]s into the source. That keeps the same
//! code usable over files, memory and HTTP range readers.
//!
//! Hostile-input rules: every offset/size addition is checked, elements
//! must fit their parent, strings/counts/sizes are capped by
//! [`DemuxLimits`], unknown-size is accepted only where the spec allows
//! it (Segment, Cluster), and parsing is iterative with fixed depth —
//! there is no recursion for a crafted file to blow up. Arbitrary bytes
//! produce errors, never panics (see the fuzz-style tests).

use crate::caps::{Codec, CodecConfig};
use crate::color::{
    Chromaticity, Cicp, ColorDescription, ColorRange, ContentLightLevel, HdrMetadata,
    MasteringDisplay,
};
use crate::reader::{ByteRange, RangeReader, ReaderError};
use crate::time::{Rational, TimeDelta, Timestamp};
use std::fmt;

// EBML / Matroska element IDs.
mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const DOC_TYPE_VERSION: u32 = 0x4287;
    pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const MUXING_APP: u32 = 0x4D80;
    pub const WRITING_APP: u32 = 0x5741;
    pub const TITLE: u32 = 0x7BA9;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_ENABLED: u32 = 0xB9;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE: u32 = 0x0022_B59C;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const DEFAULT_DURATION: u32 = 0x0023_E383;
    pub const VIDEO: u32 = 0xE0;
    pub const AUDIO: u32 = 0xE1;
    pub const FLAG_INTERLACED: u32 = 0x9A;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const DISPLAY_WIDTH: u32 = 0x54B0;
    pub const DISPLAY_HEIGHT: u32 = 0x54BA;
    pub const COLOUR: u32 = 0x55B0;
    pub const COLOUR_MATRIX: u32 = 0x55B1;
    pub const COLOUR_BITS_PER_CHANNEL: u32 = 0x55B2;
    pub const COLOUR_RANGE: u32 = 0x55B9;
    pub const COLOUR_TRANSFER: u32 = 0x55BA;
    pub const COLOUR_PRIMARIES: u32 = 0x55BB;
    pub const COLOUR_MAX_CLL: u32 = 0x55BC;
    pub const COLOUR_MAX_FALL: u32 = 0x55BD;
    pub const MASTERING_METADATA: u32 = 0x55D0;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const CLUSTER_TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub const CUE_BLOCK_NUMBER: u32 = 0x5378;

    /// IDs that live directly under Segment; used to terminate an
    /// unknown-size Cluster.
    pub const SEGMENT_LEVEL: &[u32] = &[
        SEEK_HEAD,
        INFO,
        TRACKS,
        CLUSTER,
        CUES,
        0x1941_A469, // Attachments
        0x1043_A770, // Chapters
        0x1254_C367, // Tags
    ];
}

/// Hard caps applied while parsing. Defaults suit real files; tighten
/// for untrusted sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemuxLimits {
    /// Maximum track entries.
    pub max_tracks: usize,
    /// Maximum cue points.
    pub max_cues: usize,
    /// Maximum SeekHead entries.
    pub max_seek_entries: usize,
    /// Maximum blocks parsed from one cluster.
    pub max_blocks_per_cluster: usize,
    /// Maximum laced frames in one block.
    pub max_laced_frames: usize,
    /// Maximum bytes in any string element.
    pub max_string_len: u64,
    /// Maximum bytes in a metadata element payload we will read.
    pub max_metadata_element_len: u64,
    /// Maximum block frame payload a caller may read through us.
    pub max_frame_payload_len: u64,
    /// Maximum top-level elements scanned while looking for sections.
    pub max_top_level_elements: usize,
}

impl Default for DemuxLimits {
    fn default() -> Self {
        Self {
            max_tracks: 64,
            max_cues: 100_000,
            max_seek_entries: 1_024,
            max_blocks_per_cluster: 100_000,
            max_laced_frames: 256,
            max_string_len: 1_024,
            max_metadata_element_len: 16 * 1024 * 1024,
            max_frame_payload_len: 64 * 1024 * 1024,
            max_top_level_elements: 100_000,
        }
    }
}

/// Document type from the EBML header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocType {
    /// Matroska (`.mkv` / `.mka`).
    Matroska,
    /// WebM.
    WebM,
}

/// Segment-level metadata from the Info element.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SegmentInfo {
    /// Nanoseconds per timestamp tick. Default 1_000_000 (1 ms).
    pub timestamp_scale: u64,
    /// Duration in timestamp ticks, when signalled.
    pub duration_ticks: Option<f64>,
    /// Muxing application string.
    pub muxing_app: Option<String>,
    /// Writing application string.
    pub writing_app: Option<String>,
    /// Title.
    pub title: Option<String>,
}

/// Track kind (Matroska TrackType values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TrackType {
    /// Video (1).
    Video,
    /// Audio (2).
    Audio,
    /// Subtitle (17).
    Subtitle,
    /// Anything else, preserved.
    Other(u64),
}

impl TrackType {
    fn from_value(v: u64) -> Self {
        match v {
            1 => Self::Video,
            2 => Self::Audio,
            17 => Self::Subtitle,
            other => Self::Other(other),
        }
    }
}

/// Colour information from a video track's Colour element.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ColourInfo {
    /// MatrixCoefficients code point.
    pub matrix: Option<u8>,
    /// TransferCharacteristics code point.
    pub transfer: Option<u8>,
    /// Primaries code point.
    pub primaries: Option<u8>,
    /// Range, when signalled unambiguously.
    pub range: Option<ColorRange>,
    /// Bits per channel.
    pub bits_per_channel: Option<u8>,
    /// MaxCLL, nits.
    pub max_cll_nits: Option<u16>,
    /// MaxFALL, nits.
    pub max_fall_nits: Option<u16>,
    /// Mastering display metadata, when complete.
    pub mastering: Option<MasteringDisplay>,
}

impl ColourInfo {
    /// Convert to the crate's colour description. Missing code points
    /// become "unspecified" (2) rather than a guessed default; range
    /// defaults to limited, the broadcast convention.
    pub fn to_color_description(&self) -> ColorDescription {
        let cicp = Cicp::from_code_points(
            self.primaries.unwrap_or(2),
            self.transfer.unwrap_or(2),
            self.matrix.unwrap_or(2),
            matches!(self.range, Some(ColorRange::Full)),
        );
        let content_light = match (self.max_cll_nits, self.max_fall_nits) {
            (Some(cll), Some(fall)) => Some(ContentLightLevel {
                max_cll_nits: cll,
                max_fall_nits: fall,
            }),
            _ => None,
        };
        ColorDescription {
            cicp,
            chroma_location: crate::color::ChromaLocation::Left,
            hdr: HdrMetadata {
                mastering: self.mastering,
                content_light,
            },
        }
    }
}

/// Video-specific track data.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VideoTrackInfo {
    /// Coded width.
    pub pixel_width: Option<u32>,
    /// Coded height.
    pub pixel_height: Option<u32>,
    /// Display width.
    pub display_width: Option<u32>,
    /// Display height.
    pub display_height: Option<u32>,
    /// Interlaced flag.
    pub interlaced: bool,
    /// Colour element, when present.
    pub colour: Option<ColourInfo>,
}

/// Audio-specific track data.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioTrackInfo {
    /// Sampling frequency in Hz.
    pub sampling_frequency: Option<f64>,
    /// Channel count.
    pub channels: Option<u32>,
    /// Bit depth.
    pub bit_depth: Option<u32>,
}

/// One track.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// Track number (block headers reference this).
    pub number: u64,
    /// Track UID.
    pub uid: Option<u64>,
    /// Track kind.
    pub track_type: TrackType,
    /// CodecID string, e.g. `V_MPEG4/ISO/AVC`.
    pub codec_id: String,
    /// CodecPrivate payload range, when present. Not copied.
    pub codec_private: Option<ByteRange>,
    /// Language tag.
    pub language: Option<String>,
    /// Track name.
    pub name: Option<String>,
    /// Enabled flag (default true).
    pub enabled: bool,
    /// Default flag (default true).
    pub default: bool,
    /// Forced flag.
    pub forced: bool,
    /// Default frame duration in nanoseconds, when signalled.
    pub default_duration_ns: Option<u64>,
    /// Video data for video tracks.
    pub video: Option<VideoTrackInfo>,
    /// Audio data for audio tracks.
    pub audio: Option<AudioTrackInfo>,
}

impl Track {
    /// Map the CodecID to a describable codec, when known.
    pub fn codec(&self) -> Option<Codec> {
        match self.codec_id.as_str() {
            "V_MPEG4/ISO/AVC" => Some(Codec::H264),
            "V_MPEGH/ISO/HEVC" => Some(Codec::H265),
            "V_AV1" => Some(Codec::Av1),
            "V_VP9" => Some(Codec::Vp9),
            "V_VP8" => Some(Codec::Vp8),
            "V_MPEG2" => Some(Codec::Mpeg2),
            _ => None,
        }
    }

    /// Capability-negotiation config for this track, when it is a video
    /// track with known codec and dimensions.
    pub fn codec_config(&self) -> Option<CodecConfig> {
        let codec = self.codec()?;
        let video = self.video?;
        let width = video.pixel_width?;
        let height = video.pixel_height?;
        let colour = video.colour.unwrap_or_default();
        let mut config = CodecConfig::new(codec, width, height);
        config.bit_depth = colour.bits_per_channel.unwrap_or(8);
        config.hdr = matches!(colour.transfer, Some(16) | Some(18));
        config.framerate = self
            .default_duration_ns
            .filter(|&d| d > 0 && d <= u32::MAX as u64)
            .and_then(|d| Rational::new(1_000_000_000, d as u32));
        Some(config)
    }
}

/// One cue position (per track).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CueTrackPosition {
    /// Track number.
    pub track: u64,
    /// Cluster position relative to segment data start.
    pub cluster_position: u64,
    /// Block position relative to cluster data start.
    pub relative_position: Option<u64>,
    /// Block number within the cluster.
    pub block_number: Option<u64>,
}

/// One cue point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuePoint {
    /// Cue time in timestamp ticks.
    pub time_ticks: u64,
    /// Positions, usually one per track.
    pub positions: Vec<CueTrackPosition>,
}

/// A SeekHead entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekEntry {
    /// Element ID sought.
    pub element_id: u32,
    /// Position relative to segment data start.
    pub position: u64,
}

/// Lacing mode of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lacing {
    /// One frame.
    None,
    /// Xiph-style lace sizes.
    Xiph,
    /// Equal-size frames.
    Fixed,
    /// EBML vint lace sizes.
    Ebml,
}

/// One block (SimpleBlock or Block in a BlockGroup): header metadata
/// plus frame payload ranges. Payloads are not copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Track number.
    pub track: u64,
    /// Absolute presentation timestamp.
    pub pts: Timestamp,
    /// Block duration from BlockGroup, when signalled.
    pub duration: Option<TimeDelta>,
    /// Keyframe flag.
    pub keyframe: bool,
    /// Invisible flag.
    pub invisible: bool,
    /// Lacing mode.
    pub lacing: Lacing,
    /// Frame payload ranges, in order.
    pub frames: Vec<ByteRange>,
}

/// A parsed cluster: block metadata plus where parsing stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster {
    /// Cluster timestamp in ticks.
    pub timestamp_ticks: u64,
    /// Byte range of the cluster element (header included). For
    /// unknown-size clusters this ends where the next segment-level
    /// element begins.
    pub range: ByteRange,
    /// Blocks in file order.
    pub blocks: Vec<Block>,
    /// Offset of the next element after this cluster, when known.
    pub next_offset: Option<u64>,
}

/// Where a seek lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekTarget {
    /// Cue time as media timestamp.
    pub cue_time: Timestamp,
    /// Absolute offset of the cluster element.
    pub cluster_offset: u64,
    /// Absolute offset of the block, when the cue carries a relative
    /// position.
    pub block_offset: Option<u64>,
}

/// A parsed EBML element header. Exposed for fuzzing and tooling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EbmlElementHeader {
    /// Element ID, marker bits included.
    pub id: u32,
    /// Header length in bytes (ID + size vint).
    pub header_len: usize,
    /// Payload size, or `None` for unknown-size.
    pub size: Option<u64>,
}

/// Parse an EBML element header from the front of `bytes`.
///
/// Fuzz-friendly: any input yields `Ok` or `Err`, never a panic.
/// `UnexpectedEof` means more bytes could complete the header.
pub fn parse_ebml_header(bytes: &[u8]) -> std::result::Result<EbmlElementHeader, DemuxError> {
    let first = *bytes
        .first()
        .ok_or(DemuxError::UnexpectedEof { offset: 0 })?;
    if first == 0 {
        return Err(DemuxError::InvalidElementId {
            offset: 0,
            byte: first,
        });
    }
    let id_width = first.leading_zeros() as usize + 1;
    if id_width > 4 {
        return Err(DemuxError::InvalidElementId {
            offset: 0,
            byte: first,
        });
    }
    if bytes.len() < id_width + 1 {
        return Err(DemuxError::UnexpectedEof { offset: 0 });
    }
    let mut id: u32 = 0;
    for &b in &bytes[..id_width] {
        id = (id << 8) | b as u32;
    }
    let size_first = bytes[id_width];
    if size_first == 0 {
        return Err(DemuxError::InvalidElementSize { offset: 0 });
    }
    let size_width = size_first.leading_zeros() as usize + 1;
    if size_width > 8 {
        return Err(DemuxError::InvalidElementSize { offset: 0 });
    }
    if bytes.len() < id_width + size_width {
        return Err(DemuxError::UnexpectedEof { offset: 0 });
    }
    let mut value: u64 = (size_first & vint_data_mask(size_width)) as u64;
    for &b in &bytes[id_width + 1..id_width + size_width] {
        value = (value << 8) | b as u64;
    }
    let unknown = value == (1u64 << (7 * size_width)) - 1;
    Ok(EbmlElementHeader {
        id,
        header_len: id_width + size_width,
        size: if unknown { None } else { Some(value) },
    })
}

/// Data-bit mask for a vint of the given width: the marker bit and
/// everything above it are stripped. Width 8 has no data bits in the
/// first byte.
const fn vint_data_mask(width: usize) -> u8 {
    if width >= 8 { 0 } else { 0xFF >> width }
}

/// Demux failures. Offsets point at the offending element.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DemuxError {
    /// Underlying reader failure.
    Reader(ReaderError),
    /// File ended inside a structure.
    UnexpectedEof {
        /// Offset where more bytes were needed.
        offset: u64,
    },
    /// Element ID vint is malformed.
    InvalidElementId {
        /// Element offset.
        offset: u64,
        /// First byte at that offset (0 = hole/zero padding,
        /// small values = payload byte, i.e. misaligned parse).
        byte: u8,
    },
    /// Element size vint is malformed.
    InvalidElementSize {
        /// Element offset.
        offset: u64,
    },
    /// Unknown-size used where the spec forbids it.
    UnknownSizeNotAllowed {
        /// Element ID.
        id: u32,
        /// Element offset.
        offset: u64,
    },
    /// Element extends past its parent or the file.
    ElementExceedsParent {
        /// Element ID.
        id: u32,
        /// Element offset.
        offset: u64,
    },
    /// First element is not the EBML header.
    MissingEbmlHeader,
    /// DocType is neither matroska nor webm.
    UnsupportedDocType(String),
    /// No Segment element after the EBML header.
    MissingSegment,
    /// A configured limit was exceeded.
    LimitExceeded {
        /// Which limit, e.g. `"tracks"`.
        what: &'static str,
        /// The cap.
        cap: u64,
    },
    /// String element is not valid UTF-8.
    InvalidUtf8 {
        /// Element offset.
        offset: u64,
    },
    /// Numeric element has an illegal width or value.
    InvalidNumber {
        /// Element offset.
        offset: u64,
    },
    /// Track entry missing number/codec, or duplicated number.
    InvalidTrack {
        /// Element offset.
        offset: u64,
    },
    /// Block header/lacing is malformed.
    InvalidBlock {
        /// Block offset.
        offset: u64,
    },
    /// Timestamp arithmetic overflowed.
    TimestampOverflow,
}

impl fmt::Display for DemuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reader(e) => write!(f, "{e}"),
            Self::UnexpectedEof { offset } => write!(f, "unexpected EOF at {offset}"),
            Self::InvalidElementId { offset, byte } => {
                write!(f, "invalid element ID {byte:#04x} at {offset}")
            }
            Self::InvalidElementSize { offset } => {
                write!(f, "invalid element size at {offset}")
            }
            Self::UnknownSizeNotAllowed { id, offset } => {
                write!(
                    f,
                    "unknown size not allowed for element {id:#x} at {offset}"
                )
            }
            Self::ElementExceedsParent { id, offset } => {
                write!(f, "element {id:#x} at {offset} exceeds its parent")
            }
            Self::MissingEbmlHeader => write!(f, "missing EBML header"),
            Self::UnsupportedDocType(dt) => write!(f, "unsupported DocType {dt:?}"),
            Self::MissingSegment => write!(f, "missing Segment element"),
            Self::LimitExceeded { what, cap } => {
                write!(f, "limit exceeded: {what} (cap {cap})")
            }
            Self::InvalidUtf8 { offset } => write!(f, "invalid UTF-8 string at {offset}"),
            Self::InvalidNumber { offset } => write!(f, "invalid number at {offset}"),
            Self::InvalidTrack { offset } => write!(f, "invalid track entry at {offset}"),
            Self::InvalidBlock { offset } => write!(f, "invalid block at {offset}"),
            Self::TimestampOverflow => write!(f, "timestamp overflow"),
        }
    }
}

impl std::error::Error for DemuxError {}

impl From<ReaderError> for DemuxError {
    fn from(e: ReaderError) -> Self {
        Self::Reader(e)
    }
}

type Result<T> = std::result::Result<T, DemuxError>;

/// An element located in the source.
#[derive(Debug, Clone, Copy)]
struct Element {
    id: u32,
    offset: u64,
    data_offset: u64,
    size: Option<u64>,
}

impl Element {
    /// Payload range; unknown-size extends to `parent_end`.
    fn data_range(&self, parent_end: u64) -> ByteRange {
        let end = self.end(parent_end);
        ByteRange {
            offset: self.data_offset,
            len: end.saturating_sub(self.data_offset),
        }
    }

    /// End offset; unknown-size extends to `parent_end`.
    fn end(&self, parent_end: u64) -> u64 {
        match self.size {
            Some(size) => self.data_offset.saturating_add(size),
            None => parent_end,
        }
    }

    fn require_known_size(&self) -> Result<u64> {
        self.size.ok_or(DemuxError::UnknownSizeNotAllowed {
            id: self.id,
            offset: self.offset,
        })
    }
}

/// Low-level element reader over the source.
struct Parser<'a, R: RangeReader> {
    reader: &'a R,
    limits: DemuxLimits,
}

impl<R: RangeReader> Parser<'_, R> {
    /// Read the element header at `offset`, bounded by `parent_end`.
    /// `Ok(None)` when `offset == parent_end` (clean end of parent).
    fn element_at(&self, offset: u64, parent_end: u64) -> Result<Option<Element>> {
        if offset == parent_end {
            return Ok(None);
        }
        if offset > parent_end {
            return Err(DemuxError::ElementExceedsParent { id: 0, offset });
        }
        let available = parent_end - offset;
        let to_read = available.min(12) as usize;
        let mut buf = [0u8; 12];
        self.reader.read_exact_at(offset, &mut buf[..to_read])?;
        let header = parse_ebml_header(&buf[..to_read]).map_err(|e| match e {
            DemuxError::UnexpectedEof { .. } => DemuxError::UnexpectedEof { offset },
            DemuxError::InvalidElementId { byte, .. } => {
                DemuxError::InvalidElementId { offset, byte }
            }
            DemuxError::InvalidElementSize { .. } => DemuxError::InvalidElementSize { offset },
            other => other,
        })?;
        let data_offset = offset.checked_add(header.header_len as u64).ok_or(
            DemuxError::ElementExceedsParent {
                id: header.id,
                offset,
            },
        )?;
        if data_offset > parent_end {
            return Err(DemuxError::ElementExceedsParent {
                id: header.id,
                offset,
            });
        }
        if let Some(size) = header.size {
            let end = data_offset
                .checked_add(size)
                .ok_or(DemuxError::ElementExceedsParent {
                    id: header.id,
                    offset,
                })?;
            if end > parent_end {
                return Err(DemuxError::ElementExceedsParent {
                    id: header.id,
                    offset,
                });
            }
        }
        Ok(Some(Element {
            id: header.id,
            offset,
            data_offset,
            size: header.size,
        }))
    }

    fn read_uint(&self, element: &Element, parent_end: u64) -> Result<u64> {
        let range = element.data_range(parent_end);
        if range.len > 8 {
            return Err(DemuxError::InvalidNumber {
                offset: element.offset,
            });
        }
        let mut buf = [0u8; 8];
        self.reader
            .read_exact_at(range.offset, &mut buf[..range.len as usize])?;
        let mut value: u64 = 0;
        for &b in &buf[..range.len as usize] {
            value = (value << 8) | b as u64;
        }
        Ok(value)
    }

    fn read_float(&self, element: &Element, parent_end: u64) -> Result<f64> {
        let range = element.data_range(parent_end);
        match range.len {
            4 => {
                let mut buf = [0u8; 4];
                self.reader.read_exact_at(range.offset, &mut buf)?;
                Ok(f32::from_be_bytes(buf) as f64)
            }
            8 => {
                let mut buf = [0u8; 8];
                self.reader.read_exact_at(range.offset, &mut buf)?;
                Ok(f64::from_be_bytes(buf))
            }
            _ => Err(DemuxError::InvalidNumber {
                offset: element.offset,
            }),
        }
    }

    fn read_string(&self, element: &Element, parent_end: u64) -> Result<String> {
        let range = element.data_range(parent_end);
        if range.len > self.limits.max_string_len {
            return Err(DemuxError::LimitExceeded {
                what: "string length",
                cap: self.limits.max_string_len,
            });
        }
        let bytes = self.reader.read_range(range, self.limits.max_string_len)?;
        // Strings may be NUL-padded.
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8(bytes[..end].to_vec()).map_err(|_| DemuxError::InvalidUtf8 {
            offset: element.offset,
        })
    }

    /// Iterate children of a known-size master element, calling `f` for
    /// each. Children must have known sizes (only Segment/Cluster may
    /// be unknown-size, and neither nests here).
    fn for_each_child<F>(&self, parent: &Element, parent_end: u64, mut f: F) -> Result<()>
    where
        F: FnMut(&Element, u64) -> Result<()>,
    {
        let range = parent.data_range(parent_end);
        let end = range.end();
        let mut offset = range.offset;
        let mut count = 0usize;
        while let Some(child) = self.element_at(offset, end)? {
            child.require_known_size()?;
            count += 1;
            if count > self.limits.max_top_level_elements {
                return Err(DemuxError::LimitExceeded {
                    what: "child elements",
                    cap: self.limits.max_top_level_elements as u64,
                });
            }
            f(&child, end)?;
            offset = child.end(end);
        }
        Ok(())
    }
}

/// The demuxer. Open once, then query tracks/cues and read clusters.
pub struct MatroskaDemuxer<R: RangeReader> {
    reader: R,
    limits: DemuxLimits,
    doc_type: DocType,
    doc_type_version: u64,
    segment_data_offset: u64,
    segment_end: u64,
    info: SegmentInfo,
    tracks: Vec<Track>,
    cues: Vec<CuePoint>,
    seek_entries: Vec<SeekEntry>,
    first_cluster_offset: Option<u64>,
}

impl<R: RangeReader> MatroskaDemuxer<R> {
    /// Open with default limits.
    pub fn open(reader: R) -> Result<Self> {
        Self::open_with_limits(reader, DemuxLimits::default())
    }

    /// Open with explicit limits. Parses the EBML header, then scans
    /// segment-level elements up to the first cluster, then follows
    /// SeekHead entries for sections not yet seen (Cues usually live
    /// after the clusters). If Cues are still missing and clusters have
    /// known sizes, a bounded linear scan continues past them.
    pub fn open_with_limits(reader: R, limits: DemuxLimits) -> Result<Self> {
        let parser = Parser {
            reader: &reader,
            limits,
        };
        let file_len = reader.len();
        let header = parser
            .element_at(0, file_len)?
            .ok_or(DemuxError::MissingEbmlHeader)?;
        if header.id != id::EBML {
            return Err(DemuxError::MissingEbmlHeader);
        }
        header.require_known_size()?;
        let mut doc_type = None;
        let mut doc_type_version = 0u64;
        parser.for_each_child(&header, file_len, |child, end| {
            match child.id {
                id::DOC_TYPE => {
                    let name = parser.read_string(child, end)?;
                    doc_type = Some(match name.as_str() {
                        "matroska" => DocType::Matroska,
                        "webm" => DocType::WebM,
                        _ => return Err(DemuxError::UnsupportedDocType(name)),
                    });
                }
                id::DOC_TYPE_VERSION | id::DOC_TYPE_READ_VERSION => {
                    doc_type_version = parser.read_uint(child, end)?;
                }
                _ => {}
            }
            Ok(())
        })?;
        let doc_type = doc_type.ok_or(DemuxError::MissingEbmlHeader)?;

        let segment_offset = header.end(file_len);
        let segment = parser
            .element_at(segment_offset, file_len)?
            .ok_or(DemuxError::MissingSegment)?;
        if segment.id != id::SEGMENT {
            return Err(DemuxError::MissingSegment);
        }
        let segment_end = segment.end(file_len);
        let segment_data_offset = segment.data_offset;

        let mut demuxer = Self {
            reader,
            limits,
            doc_type,
            doc_type_version,
            segment_data_offset,
            segment_end,
            info: SegmentInfo {
                timestamp_scale: 1_000_000,
                ..SegmentInfo::default()
            },
            tracks: Vec::new(),
            cues: Vec::new(),
            seek_entries: Vec::new(),
            first_cluster_offset: None,
        };
        demuxer.scan_sections(segment_data_offset, true)?;
        demuxer.follow_seek_head()?;
        if demuxer.cues.is_empty()
            && let Some(cluster_offset) = demuxer.first_cluster_offset
        {
            // No SeekHead route to Cues: continue the linear scan past
            // known-size clusters, bounded by the element cap.
            demuxer.scan_sections(cluster_offset, false)?;
        }
        demuxer.cues.sort_by_key(|c| c.time_ticks);
        Ok(demuxer)
    }

    fn parser(&self) -> Parser<'_, R> {
        Parser {
            reader: &self.reader,
            limits: self.limits,
        }
    }

    /// Scan segment-level elements from `start`. With
    /// `stop_at_cluster`, records the first cluster and returns;
    /// otherwise skips known-size clusters looking for later sections.
    fn scan_sections(&mut self, start: u64, stop_at_cluster: bool) -> Result<()> {
        let parser = Parser {
            reader: &self.reader,
            limits: self.limits,
        };
        let mut offset = start;
        let mut scanned = 0usize;
        while let Some(element) = parser.element_at(offset, self.segment_end)? {
            scanned += 1;
            if scanned > self.limits.max_top_level_elements {
                return Err(DemuxError::LimitExceeded {
                    what: "top-level elements",
                    cap: self.limits.max_top_level_elements as u64,
                });
            }
            match element.id {
                id::CLUSTER => {
                    if self.first_cluster_offset.is_none() {
                        self.first_cluster_offset = Some(element.offset);
                    }
                    if stop_at_cluster || element.size.is_none() {
                        return Ok(());
                    }
                }
                id::SEEK_HEAD if self.seek_entries.is_empty() => {
                    self.seek_entries = self.parse_seek_head(&element)?;
                }
                id::INFO => self.info = self.parse_info(&element)?,
                id::TRACKS if self.tracks.is_empty() => {
                    self.tracks = self.parse_tracks(&element)?;
                }
                id::CUES if self.cues.is_empty() => {
                    self.cues = self.parse_cues(&element)?;
                }
                _ => {
                    // Unknown / Void / CRC / Tags / ... : skip. An
                    // unknown-size element here cannot be skipped.
                    element.require_known_size()?;
                }
            }
            offset = element.end(self.segment_end);
        }
        Ok(())
    }

    /// Follow SeekHead entries for sections not yet parsed. Entries
    /// pointing at the wrong element ID are ignored (a stale SeekHead
    /// must not break an otherwise readable file); parse errors inside
    /// a correctly identified section propagate.
    fn follow_seek_head(&mut self) -> Result<()> {
        let entries = self.seek_entries.clone();
        for entry in entries {
            let wanted = match entry.element_id {
                id::INFO if self.info.duration_ticks.is_none() => true,
                id::TRACKS if self.tracks.is_empty() => true,
                id::CUES if self.cues.is_empty() => true,
                id::CLUSTER if self.first_cluster_offset.is_none() => true,
                _ => false,
            };
            if !wanted {
                continue;
            }
            let Some(offset) = self.segment_data_offset.checked_add(entry.position) else {
                continue;
            };
            if offset >= self.segment_end {
                continue;
            }
            let parser = self.parser();
            let Ok(Some(element)) = parser.element_at(offset, self.segment_end) else {
                continue;
            };
            if element.id != entry.element_id {
                continue;
            }
            match element.id {
                id::INFO => self.info = self.parse_info(&element)?,
                id::TRACKS => self.tracks = self.parse_tracks(&element)?,
                id::CUES => self.cues = self.parse_cues(&element)?,
                id::CLUSTER => self.first_cluster_offset = Some(element.offset),
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_seek_head(&self, element: &Element) -> Result<Vec<SeekEntry>> {
        let parser = self.parser();
        let mut entries = Vec::new();
        parser.for_each_child(element, self.segment_end, |seek, end| {
            if seek.id != id::SEEK {
                return Ok(());
            }
            if entries.len() >= self.limits.max_seek_entries {
                return Err(DemuxError::LimitExceeded {
                    what: "seek entries",
                    cap: self.limits.max_seek_entries as u64,
                });
            }
            let mut seek_id = None;
            let mut position = None;
            parser.for_each_child(seek, end, |child, child_end| {
                match child.id {
                    id::SEEK_ID => {
                        let range = child.data_range(child_end);
                        if range.len == 0 || range.len > 4 {
                            return Err(DemuxError::InvalidNumber {
                                offset: child.offset,
                            });
                        }
                        let bytes = self.reader.read_range(range, 4)?;
                        let mut value: u32 = 0;
                        for &b in &bytes {
                            value = (value << 8) | b as u32;
                        }
                        seek_id = Some(value);
                    }
                    id::SEEK_POSITION => position = Some(parser.read_uint(child, child_end)?),
                    _ => {}
                }
                Ok(())
            })?;
            if let (Some(element_id), Some(position)) = (seek_id, position) {
                entries.push(SeekEntry {
                    element_id,
                    position,
                });
            }
            Ok(())
        })?;
        Ok(entries)
    }

    fn parse_info(&self, element: &Element) -> Result<SegmentInfo> {
        let parser = self.parser();
        let mut info = SegmentInfo {
            timestamp_scale: 1_000_000,
            ..SegmentInfo::default()
        };
        parser.for_each_child(element, self.segment_end, |child, end| {
            match child.id {
                id::TIMESTAMP_SCALE => {
                    let scale = parser.read_uint(child, end)?;
                    if scale == 0 || scale > 1_000_000_000 {
                        return Err(DemuxError::InvalidNumber {
                            offset: child.offset,
                        });
                    }
                    info.timestamp_scale = scale;
                }
                id::DURATION => {
                    let ticks = parser.read_float(child, end)?;
                    if !ticks.is_finite() || ticks < 0.0 {
                        return Err(DemuxError::InvalidNumber {
                            offset: child.offset,
                        });
                    }
                    info.duration_ticks = Some(ticks);
                }
                id::MUXING_APP => info.muxing_app = Some(parser.read_string(child, end)?),
                id::WRITING_APP => info.writing_app = Some(parser.read_string(child, end)?),
                id::TITLE => info.title = Some(parser.read_string(child, end)?),
                _ => {}
            }
            Ok(())
        })?;
        Ok(info)
    }

    fn parse_tracks(&self, element: &Element) -> Result<Vec<Track>> {
        let parser = self.parser();
        let mut tracks: Vec<Track> = Vec::new();
        parser.for_each_child(element, self.segment_end, |entry, end| {
            if entry.id != id::TRACK_ENTRY {
                return Ok(());
            }
            if tracks.len() >= self.limits.max_tracks {
                return Err(DemuxError::LimitExceeded {
                    what: "tracks",
                    cap: self.limits.max_tracks as u64,
                });
            }
            let track = self.parse_track_entry(entry, end)?;
            if tracks.iter().any(|t: &Track| t.number == track.number) {
                return Err(DemuxError::InvalidTrack {
                    offset: entry.offset,
                });
            }
            tracks.push(track);
            Ok(())
        })?;
        Ok(tracks)
    }

    fn parse_track_entry(&self, entry: &Element, parent_end: u64) -> Result<Track> {
        let parser = self.parser();
        let mut number = None;
        let mut uid = None;
        let mut track_type = TrackType::Other(0);
        let mut codec_id = None;
        let mut codec_private = None;
        let mut language = None;
        let mut name = None;
        let mut enabled = true;
        let mut default = true;
        let mut forced = false;
        let mut default_duration_ns = None;
        let mut video = None;
        let mut audio = None;
        parser.for_each_child(entry, parent_end, |child, end| {
            match child.id {
                id::TRACK_NUMBER => number = Some(parser.read_uint(child, end)?),
                id::TRACK_UID => uid = Some(parser.read_uint(child, end)?),
                id::TRACK_TYPE => track_type = TrackType::from_value(parser.read_uint(child, end)?),
                id::CODEC_ID => codec_id = Some(parser.read_string(child, end)?),
                id::CODEC_PRIVATE => {
                    let range = child.data_range(end);
                    if range.len > self.limits.max_metadata_element_len {
                        return Err(DemuxError::LimitExceeded {
                            what: "codec private",
                            cap: self.limits.max_metadata_element_len,
                        });
                    }
                    codec_private = Some(range);
                }
                id::LANGUAGE => language = Some(parser.read_string(child, end)?),
                id::NAME => name = Some(parser.read_string(child, end)?),
                id::FLAG_ENABLED => enabled = parser.read_uint(child, end)? != 0,
                id::FLAG_DEFAULT => default = parser.read_uint(child, end)? != 0,
                id::FLAG_FORCED => forced = parser.read_uint(child, end)? != 0,
                id::DEFAULT_DURATION => default_duration_ns = Some(parser.read_uint(child, end)?),
                id::VIDEO => video = Some(self.parse_video(child, end)?),
                id::AUDIO => audio = Some(self.parse_audio(child, end)?),
                _ => {}
            }
            Ok(())
        })?;
        match (number, codec_id) {
            (Some(number), Some(codec_id)) if number > 0 => Ok(Track {
                number,
                uid,
                track_type,
                codec_id,
                codec_private,
                language,
                name,
                enabled,
                default,
                forced,
                default_duration_ns,
                video,
                audio,
            }),
            _ => Err(DemuxError::InvalidTrack {
                offset: entry.offset,
            }),
        }
    }

    fn parse_video(&self, element: &Element, parent_end: u64) -> Result<VideoTrackInfo> {
        let parser = self.parser();
        let mut video = VideoTrackInfo::default();
        parser.for_each_child(element, parent_end, |child, end| {
            match child.id {
                id::PIXEL_WIDTH => video.pixel_width = Some(parser.read_uint(child, end)? as u32),
                id::PIXEL_HEIGHT => video.pixel_height = Some(parser.read_uint(child, end)? as u32),
                id::DISPLAY_WIDTH => {
                    video.display_width = Some(parser.read_uint(child, end)? as u32)
                }
                id::DISPLAY_HEIGHT => {
                    video.display_height = Some(parser.read_uint(child, end)? as u32)
                }
                id::FLAG_INTERLACED => video.interlaced = parser.read_uint(child, end)? != 0,
                id::COLOUR => video.colour = Some(self.parse_colour(child, end)?),
                _ => {}
            }
            Ok(())
        })?;
        Ok(video)
    }

    fn parse_colour(&self, element: &Element, parent_end: u64) -> Result<ColourInfo> {
        let parser = self.parser();
        let mut colour = ColourInfo::default();
        parser.for_each_child(element, parent_end, |child, end| {
            match child.id {
                id::COLOUR_MATRIX => colour.matrix = Some(parser.read_uint(child, end)? as u8),
                id::COLOUR_TRANSFER => colour.transfer = Some(parser.read_uint(child, end)? as u8),
                id::COLOUR_PRIMARIES => {
                    colour.primaries = Some(parser.read_uint(child, end)? as u8)
                }
                id::COLOUR_BITS_PER_CHANNEL => {
                    colour.bits_per_channel = Some(parser.read_uint(child, end)? as u8)
                }
                id::COLOUR_RANGE => {
                    colour.range = match parser.read_uint(child, end)? {
                        1 => Some(ColorRange::Limited),
                        2 => Some(ColorRange::Full),
                        _ => None,
                    };
                }
                id::COLOUR_MAX_CLL => {
                    colour.max_cll_nits = Some(parser.read_uint(child, end)? as u16)
                }
                id::COLOUR_MAX_FALL => {
                    colour.max_fall_nits = Some(parser.read_uint(child, end)? as u16)
                }
                id::MASTERING_METADATA => {
                    colour.mastering = self.parse_mastering(child, end)?;
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(colour)
    }

    fn parse_mastering(
        &self,
        element: &Element,
        parent_end: u64,
    ) -> Result<Option<MasteringDisplay>> {
        let parser = self.parser();
        // 0x55D1..=0x55DA: R/G/B/white xy, luminance max/min (floats).
        let mut values = [None::<f64>; 10];
        parser.for_each_child(element, parent_end, |child, end| {
            if (0x55D1..=0x55DA).contains(&child.id) {
                values[(child.id - 0x55D1) as usize] = Some(parser.read_float(child, end)?);
            }
            Ok(())
        })?;
        let [rx, ry, gx, gy, bx, by, wx, wy, lmax, lmin] = values;
        let (
            Some(rx),
            Some(ry),
            Some(gx),
            Some(gy),
            Some(bx),
            Some(by),
            Some(wx),
            Some(wy),
            Some(lmax),
            Some(lmin),
        ) = (rx, ry, gx, gy, bx, by, wx, wy, lmax, lmin)
        else {
            return Ok(None);
        };
        let chroma = |x: f64, y: f64| Chromaticity::new(x as f32, y as f32).ok();
        let (Some(r), Some(g), Some(b), Some(w)) = (
            chroma(rx, ry),
            chroma(gx, gy),
            chroma(bx, by),
            chroma(wx, wy),
        ) else {
            return Ok(None);
        };
        let mastering = MasteringDisplay {
            primaries: [r, g, b],
            white_point: w,
            max_luminance_nits: lmax as f32,
            min_luminance_nits: lmin as f32,
        };
        Ok(mastering.validate().ok().map(|()| mastering))
    }

    fn parse_audio(&self, element: &Element, parent_end: u64) -> Result<AudioTrackInfo> {
        let parser = self.parser();
        let mut audio = AudioTrackInfo::default();
        parser.for_each_child(element, parent_end, |child, end| {
            match child.id {
                id::SAMPLING_FREQUENCY => {
                    audio.sampling_frequency = Some(parser.read_float(child, end)?)
                }
                id::CHANNELS => audio.channels = Some(parser.read_uint(child, end)? as u32),
                id::BIT_DEPTH => audio.bit_depth = Some(parser.read_uint(child, end)? as u32),
                _ => {}
            }
            Ok(())
        })?;
        Ok(audio)
    }

    fn parse_cues(&self, element: &Element) -> Result<Vec<CuePoint>> {
        let parser = self.parser();
        let mut cues = Vec::new();
        parser.for_each_child(element, self.segment_end, |point, end| {
            if point.id != id::CUE_POINT {
                return Ok(());
            }
            if cues.len() >= self.limits.max_cues {
                return Err(DemuxError::LimitExceeded {
                    what: "cues",
                    cap: self.limits.max_cues as u64,
                });
            }
            let mut time_ticks = None;
            let mut positions = Vec::new();
            parser.for_each_child(point, end, |child, child_end| {
                match child.id {
                    id::CUE_TIME => time_ticks = Some(parser.read_uint(child, child_end)?),
                    id::CUE_TRACK_POSITIONS => {
                        let mut track = None;
                        let mut cluster_position = None;
                        let mut relative_position = None;
                        let mut block_number = None;
                        parser.for_each_child(child, child_end, |pos, pos_end| {
                            match pos.id {
                                id::CUE_TRACK => track = Some(parser.read_uint(pos, pos_end)?),
                                id::CUE_CLUSTER_POSITION => {
                                    cluster_position = Some(parser.read_uint(pos, pos_end)?)
                                }
                                id::CUE_RELATIVE_POSITION => {
                                    relative_position = Some(parser.read_uint(pos, pos_end)?)
                                }
                                id::CUE_BLOCK_NUMBER => {
                                    block_number = Some(parser.read_uint(pos, pos_end)?)
                                }
                                _ => {}
                            }
                            Ok(())
                        })?;
                        if let (Some(track), Some(cluster_position)) = (track, cluster_position) {
                            positions.push(CueTrackPosition {
                                track,
                                cluster_position,
                                relative_position,
                                block_number,
                            });
                        }
                    }
                    _ => {}
                }
                Ok(())
            })?;
            if let Some(time_ticks) = time_ticks {
                cues.push(CuePoint {
                    time_ticks,
                    positions,
                });
            }
            Ok(())
        })?;
        Ok(cues)
    }

    /// Document type.
    pub fn doc_type(&self) -> DocType {
        self.doc_type
    }

    /// DocTypeVersion from the EBML header.
    pub fn doc_type_version(&self) -> u64 {
        self.doc_type_version
    }

    /// Segment Info.
    pub fn info(&self) -> &SegmentInfo {
        &self.info
    }

    /// All tracks, in file order.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Cue points, sorted by time.
    pub fn cues(&self) -> &[CuePoint] {
        &self.cues
    }

    /// SeekHead entries as stored.
    pub fn seek_entries(&self) -> &[SeekEntry] {
        &self.seek_entries
    }

    /// Absolute offset of the first cluster, when found.
    pub fn first_cluster_offset(&self) -> Option<u64> {
        self.first_cluster_offset
    }

    /// The underlying reader, for payload reads via frame ranges.
    pub fn reader(&self) -> &R {
        &self.reader
    }

    /// Stream duration from Info, when signalled.
    pub fn duration(&self) -> Option<Timestamp> {
        let ticks = self.info.duration_ticks?;
        let ns = ticks * self.info.timestamp_scale as f64;
        if ns.is_finite() && ns >= 0.0 && ns <= i64::MAX as f64 {
            Some(Timestamp::from_nanos(ns as i64))
        } else {
            None
        }
    }

    /// Convert timestamp ticks to a media timestamp.
    pub fn ticks_to_timestamp(&self, ticks: i64) -> Result<Timestamp> {
        let ns = ticks as i128 * self.info.timestamp_scale as i128;
        if ns < i64::MIN as i128 || ns > i64::MAX as i128 {
            return Err(DemuxError::TimestampOverflow);
        }
        Ok(Timestamp::from_nanos(ns as i64))
    }

    /// Find the seek target for `time`: the last cue at or before it,
    /// preferring a position for `track` when given.
    pub fn seek(&self, time: Timestamp, track: Option<u64>) -> Option<SeekTarget> {
        let scale = self.info.timestamp_scale as i128;
        let target_ticks = time.as_nanos() as i128 / scale;
        let index = self
            .cues
            .partition_point(|cue| (cue.time_ticks as i128) <= target_ticks);
        let cue = self.cues.get(index.checked_sub(1)?)?;
        let position = cue
            .positions
            .iter()
            .find(|p| track.is_none_or(|t| p.track == t))
            .or_else(|| cue.positions.first())?;
        let cluster_offset = self
            .segment_data_offset
            .checked_add(position.cluster_position)?;
        let block_offset = position.relative_position.and_then(|rel| {
            // Relative to cluster data start; the cluster header length
            // is unknown until parsed, so resolve by reading it.
            let parser = self.parser();
            let element = parser.element_at(cluster_offset, self.segment_end).ok()??;
            element.data_offset.checked_add(rel)
        });
        Some(SeekTarget {
            cue_time: self
                .ticks_to_timestamp(cue.time_ticks as i64)
                .unwrap_or(Timestamp::ZERO),
            cluster_offset,
            block_offset,
        })
    }

    /// Parse the cluster at absolute `offset` (from
    /// [`Self::first_cluster_offset`], a seek target, or the previous
    /// cluster's `next_offset`). Block payloads are ranges, not copies.
    pub fn cluster_at(&self, offset: u64) -> Result<Cluster> {
        let parser = self.parser();
        let element = parser
            .element_at(offset, self.segment_end)?
            .ok_or(DemuxError::UnexpectedEof { offset })?;
        if element.id != id::CLUSTER {
            return Err(DemuxError::InvalidBlock { offset });
        }
        let unknown_size = element.size.is_none();
        let cluster_end = element.end(self.segment_end);
        let mut timestamp_ticks = 0u64;
        let mut blocks = Vec::new();
        let mut cursor = element.data_offset;
        let mut next_offset = None;
        while let Some(child) = parser.element_at(cursor, cluster_end)? {
            if unknown_size && id::SEGMENT_LEVEL.contains(&child.id) {
                next_offset = Some(child.offset);
                break;
            }
            child.require_known_size()?;
            match child.id {
                id::CLUSTER_TIMESTAMP => {
                    timestamp_ticks = parser.read_uint(&child, cluster_end)?;
                }
                id::SIMPLE_BLOCK => {
                    if blocks.len() >= self.limits.max_blocks_per_cluster {
                        return Err(DemuxError::LimitExceeded {
                            what: "blocks per cluster",
                            cap: self.limits.max_blocks_per_cluster as u64,
                        });
                    }
                    blocks.push(self.parse_block(&child, cluster_end, timestamp_ticks, None)?);
                }
                id::BLOCK_GROUP => {
                    if blocks.len() >= self.limits.max_blocks_per_cluster {
                        return Err(DemuxError::LimitExceeded {
                            what: "blocks per cluster",
                            cap: self.limits.max_blocks_per_cluster as u64,
                        });
                    }
                    let mut block = None;
                    let mut duration = None;
                    parser.for_each_child(&child, cluster_end, |inner, end| {
                        match inner.id {
                            id::BLOCK => {
                                block =
                                    Some(self.parse_block(inner, end, timestamp_ticks, None)?);
                            }
                            id::BLOCK_DURATION => {
                                let ticks = parser.read_uint(inner, end)?;
                                duration = Some(TimeDelta::from_nanos(
                                    (ticks as i128 * self.info.timestamp_scale as i128)
                                        .clamp(0, i64::MAX as i128)
                                        as i64,
                                ));
                            }
                            _ => {}
                        }
                        Ok(())
                    })?;
                    if let Some(mut block) = block {
                        block.duration = duration;
                        blocks.push(block);
                    }
                }
                _ => {}
            }
            cursor = child.end(cluster_end);
        }
        if next_offset.is_none() && cursor < self.segment_end {
            next_offset = Some(cursor);
        }
        let range_end = next_offset.unwrap_or(cluster_end);
        Ok(Cluster {
            timestamp_ticks,
            range: ByteRange {
                offset: element.offset,
                len: range_end.saturating_sub(element.offset),
            },
            blocks,
            next_offset,
        })
    }

    fn parse_block(
        &self,
        element: &Element,
        parent_end: u64,
        cluster_timestamp_ticks: u64,
        duration: Option<TimeDelta>,
    ) -> Result<Block> {
        let range = element.data_range(parent_end);
        let invalid = DemuxError::InvalidBlock {
            offset: element.offset,
        };
        if range.len < 4 {
            return Err(invalid);
        }
        // Header is at most 8 (track vint) + 2 + 1 + 1 + lace sizes;
        // lace size bytes are read on demand below.
        let head_len = range.len.min(12) as usize;
        let mut head = [0u8; 12];
        self.reader
            .read_exact_at(range.offset, &mut head[..head_len])?;
        let first = head[0];
        if first == 0 {
            return Err(invalid);
        }
        let track_width = first.leading_zeros() as usize + 1;
        if track_width > 8 || range.len < (track_width + 3) as u64 {
            return Err(invalid);
        }
        let mut track: u64 = (first & vint_data_mask(track_width)) as u64;
        for &b in &head[1..track_width] {
            track = (track << 8) | b as u64;
        }
        if track == 0 {
            return Err(invalid);
        }
        let timecode = i16::from_be_bytes([head[track_width], head[track_width + 1]]);
        let flags = head[track_width + 2];
        let keyframe = flags & 0x80 != 0;
        let invisible = flags & 0x08 != 0;
        let lacing = match (flags >> 1) & 0x03 {
            0 => Lacing::None,
            1 => Lacing::Xiph,
            2 => Lacing::Fixed,
            _ => Lacing::Ebml,
        };
        let mut cursor = range.offset + (track_width + 3) as u64;
        let block_end = range.end();

        let frames = if lacing == Lacing::None {
            vec![ByteRange {
                offset: cursor,
                len: block_end - cursor,
            }]
        } else {
            if cursor >= block_end {
                return Err(invalid);
            }
            let mut count_buf = [0u8; 1];
            self.reader.read_exact_at(cursor, &mut count_buf)?;
            cursor += 1;
            let frame_count = count_buf[0] as usize + 1;
            if frame_count > self.limits.max_laced_frames {
                return Err(DemuxError::LimitExceeded {
                    what: "laced frames",
                    cap: self.limits.max_laced_frames as u64,
                });
            }
            let sizes =
                self.read_lace_sizes(lacing, frame_count, &mut cursor, block_end, element.offset)?;
            let mut frames = Vec::with_capacity(frame_count);
            let mut frame_offset = cursor;
            for size in sizes {
                let end = frame_offset.checked_add(size).ok_or(invalid.clone())?;
                if end > block_end {
                    return Err(invalid);
                }
                frames.push(ByteRange {
                    offset: frame_offset,
                    len: size,
                });
                frame_offset = end;
            }
            if frame_offset != block_end {
                return Err(invalid);
            }
            frames
        };

        let ticks = cluster_timestamp_ticks as i128 + timecode as i128;
        let pts = self
            .ticks_to_timestamp(i64::try_from(ticks).map_err(|_| DemuxError::TimestampOverflow)?)?;
        Ok(Block {
            track,
            pts,
            duration,
            keyframe,
            invisible,
            lacing,
            frames,
        })
    }

    /// Read lace sizes for `frame_count` frames, advancing `cursor`
    /// past the lace header. Returns every frame's size.
    fn read_lace_sizes(
        &self,
        lacing: Lacing,
        frame_count: usize,
        cursor: &mut u64,
        block_end: u64,
        block_offset: u64,
    ) -> Result<Vec<u64>> {
        let invalid = DemuxError::InvalidBlock {
            offset: block_offset,
        };
        let mut sizes: Vec<u64> = Vec::with_capacity(frame_count);
        match lacing {
            Lacing::Fixed => {
                let remaining = block_end - *cursor;
                if frame_count == 0 || !remaining.is_multiple_of(frame_count as u64) {
                    return Err(invalid);
                }
                sizes.resize(frame_count, remaining / frame_count as u64);
            }
            Lacing::Xiph => {
                for _ in 0..frame_count - 1 {
                    let mut size: u64 = 0;
                    loop {
                        if *cursor >= block_end {
                            return Err(invalid);
                        }
                        let mut buf = [0u8; 1];
                        self.reader.read_exact_at(*cursor, &mut buf)?;
                        *cursor += 1;
                        size = size.checked_add(buf[0] as u64).ok_or(invalid.clone())?;
                        if buf[0] < 255 {
                            break;
                        }
                    }
                    sizes.push(size);
                }
                let used: u64 = sizes.iter().sum();
                let remaining = (block_end - *cursor).checked_sub(used).ok_or(invalid)?;
                sizes.push(remaining);
            }
            Lacing::Ebml => {
                let first = self.read_unsigned_vint(cursor, block_end, block_offset)?;
                sizes.push(first);
                let mut previous = first as i128;
                for _ in 1..frame_count - 1 {
                    let delta = self.read_signed_vint(cursor, block_end, block_offset)?;
                    previous += delta as i128;
                    if previous < 0 {
                        return Err(invalid);
                    }
                    sizes.push(previous as u64);
                }
                let used: u64 = sizes.iter().sum();
                let remaining = (block_end - *cursor).checked_sub(used).ok_or(invalid)?;
                sizes.push(remaining);
            }
            Lacing::None => return Err(invalid),
        }
        Ok(sizes)
    }

    fn read_unsigned_vint(
        &self,
        cursor: &mut u64,
        block_end: u64,
        block_offset: u64,
    ) -> Result<u64> {
        let invalid = DemuxError::InvalidBlock {
            offset: block_offset,
        };
        if *cursor >= block_end {
            return Err(invalid);
        }
        let mut first = [0u8; 1];
        self.reader.read_exact_at(*cursor, &mut first)?;
        if first[0] == 0 {
            return Err(invalid);
        }
        let width = first[0].leading_zeros() as usize + 1;
        if width > 8 || *cursor + width as u64 > block_end {
            return Err(invalid);
        }
        let mut buf = [0u8; 8];
        self.reader.read_exact_at(*cursor, &mut buf[..width])?;
        *cursor += width as u64;
        let mut value: u64 = (buf[0] & vint_data_mask(width)) as u64;
        for &b in &buf[1..width] {
            value = (value << 8) | b as u64;
        }
        Ok(value)
    }

    fn read_signed_vint(&self, cursor: &mut u64, block_end: u64, block_offset: u64) -> Result<i64> {
        // Signed vint: unsigned value minus bias 2^(7*width-1)-1. The
        // width must be known, so peek before consuming.
        let invalid = DemuxError::InvalidBlock {
            offset: block_offset,
        };
        if *cursor >= block_end {
            return Err(invalid);
        }
        let mut first = [0u8; 1];
        self.reader.read_exact_at(*cursor, &mut first)?;
        if first[0] == 0 {
            return Err(invalid);
        }
        let width = first[0].leading_zeros() as usize + 1;
        let value = self.read_unsigned_vint(cursor, block_end, block_offset)?;
        let bias = (1i128 << (7 * width - 1)) - 1;
        let signed = value as i128 - bias;
        i64::try_from(signed).map_err(|_| invalid)
    }

    /// Read one frame payload of a block, capped by
    /// [`DemuxLimits::max_frame_payload_len`].
    pub fn read_frame(&self, block: &Block, index: usize) -> Result<Vec<u8>> {
        let range = block
            .frames
            .get(index)
            .copied()
            .ok_or(DemuxError::InvalidBlock { offset: 0 })?;
        self.read_frame_range(range)
    }

    /// Read one frame payload by range, for callers that already
    /// hold the range and must not clone the whole [`Block`]
    /// (its `frames` vec) per packet.
    pub fn read_frame_range(&self, range: ByteRange) -> Result<Vec<u8>> {
        Ok(self
            .reader
            .read_range(range, self.limits.max_frame_payload_len)?)
    }

    /// [`Self::read_frame_range`] into a recycled buffer (the
    /// per-packet path; see `RangeReader::read_range_into`).
    pub fn read_frame_range_into(&self, range: ByteRange, buf: &mut Vec<u8>) -> Result<()> {
        Ok(self
            .reader
            .read_range_into(range, self.limits.max_frame_payload_len, buf)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Minimal EBML writer for fixtures. ---
    fn id_bytes(id: u32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        bytes[start..].to_vec()
    }

    fn size_bytes(len: usize) -> Vec<u8> {
        for width in 1..=8usize {
            if (len as u64) < (1u64 << (7 * width)) - 1 {
                let mut value = len as u64 | (1u64 << (7 * width));
                let mut out = vec![0u8; width];
                for i in (0..width).rev() {
                    out[i] = value as u8;
                    value >>= 8;
                }
                return out;
            }
        }
        unreachable!()
    }

    fn el(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = id_bytes(id);
        out.extend(size_bytes(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn unknown_size_el(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = id_bytes(id);
        out.push(0xFF);
        out.extend_from_slice(payload);
        out
    }

    fn concat(parts: &[Vec<u8>]) -> Vec<u8> {
        parts.concat()
    }

    fn uint_el(id: u32, value: u64) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let start = bytes.iter().position(|&b| b != 0).unwrap_or(7);
        el(id, &bytes[start..])
    }

    fn uint_el_fixed(id: u32, value: u64, width: usize) -> Vec<u8> {
        el(id, &value.to_be_bytes()[8 - width..])
    }

    fn str_el(id: u32, value: &str) -> Vec<u8> {
        el(id, value.as_bytes())
    }

    fn f64_el(id: u32, value: f64) -> Vec<u8> {
        el(id, &value.to_be_bytes())
    }

    fn simple_block(track: u8, timecode: i16, flags: u8, extra: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut body = vec![0x80 | track];
        body.extend(timecode.to_be_bytes());
        body.push(flags);
        body.extend_from_slice(extra);
        body.extend_from_slice(payload);
        el(id::SIMPLE_BLOCK, &body)
    }

    struct Sample {
        bytes: Vec<u8>,
    }

    fn build_sample(unknown_segment: bool, unknown_cluster: bool, with_seek_head: bool) -> Sample {
        let mastering = el(
            id::MASTERING_METADATA,
            &concat(&[
                f64_el(0x55D1, 0.708),
                f64_el(0x55D2, 0.292),
                f64_el(0x55D3, 0.170),
                f64_el(0x55D4, 0.797),
                f64_el(0x55D5, 0.131),
                f64_el(0x55D6, 0.046),
                f64_el(0x55D7, 0.3127),
                f64_el(0x55D8, 0.3290),
                f64_el(0x55D9, 1000.0),
                f64_el(0x55DA, 0.0001),
            ]),
        );
        let colour = el(
            id::COLOUR,
            &concat(&[
                uint_el(id::COLOUR_MATRIX, 9),
                uint_el(id::COLOUR_BITS_PER_CHANNEL, 10),
                uint_el(id::COLOUR_RANGE, 1),
                uint_el(id::COLOUR_TRANSFER, 16),
                uint_el(id::COLOUR_PRIMARIES, 9),
                uint_el(id::COLOUR_MAX_CLL, 1000),
                uint_el(id::COLOUR_MAX_FALL, 400),
                mastering,
            ]),
        );
        let video = el(
            id::VIDEO,
            &concat(&[
                uint_el(id::PIXEL_WIDTH, 1920),
                uint_el(id::PIXEL_HEIGHT, 1080),
                colour,
            ]),
        );
        let track1 = el(
            id::TRACK_ENTRY,
            &concat(&[
                uint_el(id::TRACK_NUMBER, 1),
                uint_el(id::TRACK_TYPE, 1),
                str_el(id::CODEC_ID, "V_MPEGH/ISO/HEVC"),
                el(id::CODEC_PRIVATE, &[1, 2, 3]),
                uint_el(id::DEFAULT_DURATION, 40_000_000),
                video,
            ]),
        );
        let audio = el(
            id::AUDIO,
            &concat(&[
                f64_el(id::SAMPLING_FREQUENCY, 48_000.0),
                uint_el(id::CHANNELS, 2),
            ]),
        );
        let track2 = el(
            id::TRACK_ENTRY,
            &concat(&[
                uint_el(id::TRACK_NUMBER, 2),
                uint_el(id::TRACK_TYPE, 2),
                str_el(id::CODEC_ID, "A_AAC"),
                str_el(id::LANGUAGE, "por"),
                audio,
            ]),
        );
        let tracks = el(id::TRACKS, &concat(&[track1, track2]));
        let info = el(
            id::INFO,
            &concat(&[
                uint_el(id::TIMESTAMP_SCALE, 1_000_000),
                f64_el(id::DURATION, 60_000.0),
                str_el(id::MUXING_APP, "telaneutra-test"),
            ]),
        );

        let cluster_timestamp = uint_el(id::CLUSTER_TIMESTAMP, 1000);
        let first_block_rel = cluster_timestamp.len() as u64;
        // Xiph lacing, 2 frames "ab" + "cde": flags lacing=01, count=1, size=2.
        let laced = simple_block(1, 40, 0x02, &[1, 2], b"abcde");
        let block_group = el(
            id::BLOCK_GROUP,
            &concat(&[
                {
                    let mut body = vec![0x81u8];
                    body.extend(80i16.to_be_bytes());
                    body.push(0x80);
                    body.extend_from_slice(b"bg");
                    el(id::BLOCK, &body)
                },
                uint_el(id::BLOCK_DURATION, 40),
            ]),
        );
        let cluster_payload = concat(&[
            cluster_timestamp,
            simple_block(1, 0, 0x80, &[], b"frame0"),
            laced,
            simple_block(2, 0, 0x00, &[], b"audio"),
            block_group,
        ]);
        let cluster = if unknown_cluster {
            unknown_size_el(id::CLUSTER, &cluster_payload)
        } else {
            el(id::CLUSTER, &cluster_payload)
        };

        let seek_head = |positions: [(u32, u64); 4]| {
            let seeks: Vec<Vec<u8>> = positions
                .iter()
                .map(|(seek_id, pos)| {
                    el(
                        id::SEEK,
                        &concat(&[
                            el(id::SEEK_ID, &id_bytes(*seek_id)),
                            uint_el_fixed(id::SEEK_POSITION, *pos, 4),
                        ]),
                    )
                })
                .collect();
            el(id::SEEK_HEAD, &concat(&seeks))
        };
        let placeholder = seek_head([
            (id::INFO, 0),
            (id::TRACKS, 0),
            (id::CUES, 0),
            (id::CLUSTER, 0),
        ]);
        let seek_head_len = if with_seek_head { placeholder.len() } else { 0 };
        let info_pos = seek_head_len as u64;
        let tracks_pos = info_pos + info.len() as u64;
        let cluster_pos = tracks_pos + tracks.len() as u64;
        let cues_pos = cluster_pos + cluster.len() as u64;

        let cue = |time: u64| {
            el(
                id::CUE_POINT,
                &concat(&[
                    uint_el(id::CUE_TIME, time),
                    el(
                        id::CUE_TRACK_POSITIONS,
                        &concat(&[
                            uint_el(id::CUE_TRACK, 1),
                            uint_el_fixed(id::CUE_CLUSTER_POSITION, cluster_pos, 4),
                            uint_el_fixed(id::CUE_RELATIVE_POSITION, first_block_rel, 4),
                        ]),
                    ),
                ]),
            )
        };
        let cues = el(id::CUES, &concat(&[cue(1000), cue(5000)]));

        let mut segment_content = Vec::new();
        if with_seek_head {
            segment_content.extend(seek_head([
                (id::INFO, info_pos),
                (id::TRACKS, tracks_pos),
                (id::CUES, cues_pos),
                (id::CLUSTER, cluster_pos),
            ]));
        }
        segment_content.extend(&info);
        segment_content.extend(&tracks);
        segment_content.extend(&cluster);
        segment_content.extend(&cues);
        let segment = if unknown_segment {
            unknown_size_el(id::SEGMENT, &segment_content)
        } else {
            el(id::SEGMENT, &segment_content)
        };
        let header = el(
            id::EBML,
            &concat(&[
                uint_el(0x4286, 1),
                uint_el(0x42F7, 4),
                uint_el(0x42F2, 8),
                str_el(id::DOC_TYPE, "matroska"),
                uint_el(id::DOC_TYPE_VERSION, 4),
                uint_el(id::DOC_TYPE_READ_VERSION, 2),
            ]),
        );
        Sample {
            bytes: concat(&[header, segment]),
        }
    }

    #[test]
    fn parses_sample_file() {
        let sample = build_sample(false, false, true);
        let demuxer = MatroskaDemuxer::open(sample.bytes.clone()).expect("open");
        assert_eq!(demuxer.doc_type(), DocType::Matroska);
        assert_eq!(demuxer.info().timestamp_scale, 1_000_000);
        assert_eq!(demuxer.duration(), Some(Timestamp::from_secs(60)));
        assert_eq!(demuxer.tracks().len(), 2);

        let video = &demuxer.tracks()[0];
        assert_eq!(video.codec(), Some(Codec::H265));
        let config = video.codec_config().expect("config");
        assert_eq!(
            (config.width, config.height, config.bit_depth),
            (1920, 1080, 10)
        );
        assert!(config.hdr);
        assert_eq!(config.framerate, Rational::new(25, 1));
        let colour = video
            .video
            .expect("video info")
            .colour
            .expect("colour")
            .to_color_description();
        assert_eq!(colour.cicp, Cicp::BT2020_PQ_LIMITED);
        assert!(colour.hdr.mastering.is_some());
        assert_eq!(colour.hdr.content_light.map(|c| c.max_cll_nits), Some(1000));

        let audio = &demuxer.tracks()[1];
        assert_eq!(audio.language.as_deref(), Some("por"));
        assert_eq!(
            audio.audio.expect("audio info").sampling_frequency,
            Some(48_000.0)
        );

        assert_eq!(demuxer.cues().len(), 2);
        let target = demuxer
            .seek(Timestamp::from_secs(3), Some(1))
            .expect("seek");
        assert_eq!(target.cue_time, Timestamp::from_secs(1));
        assert_eq!(Some(target.cluster_offset), demuxer.first_cluster_offset());
        let block_offset = target.block_offset.expect("block offset");
        assert_eq!(sample.bytes[block_offset as usize], 0xA3);

        let cluster = demuxer
            .cluster_at(demuxer.first_cluster_offset().expect("cluster"))
            .expect("parse cluster");
        assert_eq!(cluster.timestamp_ticks, 1000);
        assert_eq!(cluster.blocks.len(), 4);
        assert_eq!(cluster.blocks[0].pts, Timestamp::from_secs(1));
        assert!(cluster.blocks[0].keyframe);
        assert_eq!(
            demuxer.read_frame(&cluster.blocks[0], 0).expect("frame"),
            b"frame0"
        );
        let laced = &cluster.blocks[1];
        assert_eq!(laced.lacing, Lacing::Xiph);
        assert_eq!(laced.pts, Timestamp::from_millis(1040));
        assert_eq!(demuxer.read_frame(laced, 0).expect("lace 0"), b"ab");
        assert_eq!(demuxer.read_frame(laced, 1).expect("lace 1"), b"cde");
        assert_eq!(cluster.blocks[2].track, 2);
        assert_eq!(cluster.blocks[3].duration, Some(TimeDelta::from_millis(40)));
        assert_eq!(cluster.blocks[3].pts, Timestamp::from_millis(1080));
    }

    #[test]
    fn unknown_size_segment_and_cluster_via_seek_head() {
        let sample = build_sample(true, true, true);
        let demuxer = MatroskaDemuxer::open(sample.bytes.clone()).expect("open");
        assert_eq!(demuxer.cues().len(), 2, "cues found through SeekHead");
        let cluster = demuxer
            .cluster_at(demuxer.first_cluster_offset().expect("cluster"))
            .expect("cluster");
        assert_eq!(cluster.blocks.len(), 4);
        let next = cluster.next_offset.expect("next");
        assert_eq!(
            &sample.bytes[next as usize..next as usize + 4],
            &[0x1C, 0x53, 0xBB, 0x6B]
        );
    }

    #[test]
    fn cues_after_cluster_without_seek_head() {
        let sample = build_sample(false, false, false);
        let demuxer = MatroskaDemuxer::open(sample.bytes).expect("open");
        assert_eq!(demuxer.cues().len(), 2);
        assert_eq!(demuxer.tracks().len(), 2);
    }

    #[test]
    fn hostile_inputs_error_without_panicking() {
        // Wrong DocType.
        let header = el(id::EBML, &str_el(id::DOC_TYPE, "avi"));
        assert!(matches!(
            MatroskaDemuxer::open(header),
            Err(DemuxError::UnsupportedDocType(_))
        ));
        // Element claiming to extend past its parent.
        let mut bogus = el(id::EBML, &str_el(id::DOC_TYPE, "matroska"));
        bogus.extend(id_bytes(id::SEGMENT));
        bogus.extend(size_bytes(10));
        bogus.extend(id_bytes(id::INFO));
        bogus.extend(size_bytes(1_000_000));
        bogus.extend([0u8; 4]);
        assert!(MatroskaDemuxer::open(bogus).is_err());
        // Track cap.
        let sample = build_sample(false, false, true);
        let limits = DemuxLimits {
            max_tracks: 1,
            ..DemuxLimits::default()
        };
        assert!(matches!(
            MatroskaDemuxer::open_with_limits(sample.bytes.clone(), limits),
            Err(DemuxError::LimitExceeded { what: "tracks", .. })
        ));
        // String cap.
        let limits = DemuxLimits {
            max_string_len: 2,
            ..DemuxLimits::default()
        };
        assert!(MatroskaDemuxer::open_with_limits(sample.bytes, limits).is_err());
    }

    #[test]
    fn every_truncation_is_safe() {
        let sample = build_sample(true, true, true);
        for len in 0..sample.bytes.len() {
            let slice: &[u8] = &sample.bytes[..len];
            if let Ok(demuxer) = MatroskaDemuxer::open(slice)
                && let Some(offset) = demuxer.first_cluster_offset()
            {
                let _ = demuxer.cluster_at(offset);
                let _ = demuxer.seek(Timestamp::from_secs(2), None);
            }
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        // Deterministic xorshift fuzz: header parser and full open.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2_000 {
            let len = (next() % 512) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = parse_ebml_header(&bytes);
            if let Ok(demuxer) = MatroskaDemuxer::open(bytes)
                && let Some(offset) = demuxer.first_cluster_offset()
            {
                let _ = demuxer.cluster_at(offset);
            }
        }
        // Mutated valid files reach deeper parser states.
        let sample = build_sample(false, false, true);
        for _ in 0..2_000 {
            let mut bytes = sample.bytes.clone();
            for _ in 0..8 {
                let index = (next() as usize) % bytes.len();
                bytes[index] = next() as u8;
            }
            if let Ok(demuxer) = MatroskaDemuxer::open(bytes)
                && let Some(offset) = demuxer.first_cluster_offset()
                && let Ok(cluster) = demuxer.cluster_at(offset)
            {
                for block in &cluster.blocks {
                    for i in 0..block.frames.len() {
                        let _ = demuxer.read_frame(block, i);
                    }
                }
            }
        }
    }
}
