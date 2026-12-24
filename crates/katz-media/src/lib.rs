//! Initial WebM/VP9 media decoding for Katz Browser.
//!
//! The first supported video format is VP9 profile 0 (8-bit, 4:2:0) in
//! WebM. Frames are returned as RGBA8 and retain their original packet PTS.
//!
//! Color conversion currently assumes BT.601 limited-range YUV. The next
//! media iteration will add color metadata handling and additional formats.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rusty_vp9::{BitReader, Error as Vp9Error, FrameHeader, Vp9Decoder, parse_uncompressed_header};
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::codecs::video::well_known::CODEC_ID_VP9;
use symphonia_core::formats::{FormatOptions, FormatReader};
use symphonia_core::io::{MediaSource, MediaSourceStream};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::TimeBase;
use symphonia_format_mkv::MkvReader;
use symphonia_opus::OpusDecoder;

pub const MAX_INPUT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DIMENSION: u32 = 8192;
pub const MAX_PIXELS: u64 = 16_777_216;

/// Maximum bytes read while Symphonia constructs a WebM demuxer.
const MAX_CONTAINER_INITIALIZATION_BYTES: u64 = 1024 * 1024;

struct MediaSourceInitializationBudget {
    active: AtomicBool,
    bytes_read: AtomicU64,
    exceeded: AtomicBool,
}

impl Default for MediaSourceInitializationBudget {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(true),
            bytes_read: AtomicU64::new(0),
            exceeded: AtomicBool::new(false),
        }
    }
}

struct MediaSourceInitializationGuard {
    source: Box<dyn MediaSource>,
    budget: Arc<MediaSourceInitializationBudget>,
}

impl Read for MediaSourceInitializationGuard {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() || !self.budget.active.load(Ordering::Acquire) {
            return self.source.read(buffer);
        }

        let consumed = self.budget.bytes_read.load(Ordering::Relaxed);
        if consumed >= MAX_CONTAINER_INITIALIZATION_BYTES {
            self.budget.exceeded.store(true, Ordering::Release);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "WebM initialization metadata read budget exceeded",
            ));
        }

        let remaining =
            usize::try_from(MAX_CONTAINER_INITIALIZATION_BYTES - consumed).unwrap_or(usize::MAX);
        let allowed = buffer.len().min(remaining);

        let count = self.source.read(&mut buffer[..allowed])?;
        self.budget
            .bytes_read
            .fetch_add(count as u64, Ordering::Relaxed);

        Ok(count)
    }
}

impl Seek for MediaSourceInitializationGuard {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.source.seek(position)
    }
}

impl MediaSource for MediaSourceInitializationGuard {
    fn is_seekable(&self) -> bool {
        // Avoid Symphonia's optional post-cluster seek-position/cue scan.
        // Katz exposes sequential media playback, not demuxer-level seeking.
        false
    }

    fn byte_len(&self) -> Option<u64> {
        self.source.byte_len()
    }
}

const MAX_CONTAINER_ELEMENT_COUNT: u64 = 1_000_000;

const EBML_SEGMENT_ID: u32 = 0x1853_8067;
const EBML_CLUSTER_ID: u32 = 0x1f43_b675;
const EBML_SIMPLE_BLOCK_ID: u32 = 0xa3;
const EBML_BLOCK_GROUP_ID: u32 = 0xa0;
const EBML_BLOCK_ID: u32 = 0xa1;

/// Header-only view of an EBML element. Payload bytes are never buffered.
#[derive(Clone, Copy, Debug)]
struct PreflightElementHeader {
    id: u32,
    start: u64,
    data_start: u64,
    data_size: Option<u64>,
}

type PreflightReader<'a> = std::io::BufReader<&'a mut dyn MediaSource>;

fn preflight_invalid(message: &'static str) -> MediaError {
    MediaError::InvalidContainer(message.to_owned())
}

fn read_preflight_header(
    source: &mut PreflightReader<'_>,
    element_count: &mut u64,
) -> Result<Option<PreflightElementHeader>, MediaError> {
    *element_count = (*element_count)
        .checked_add(1)
        .ok_or(MediaError::ResourceLimit("EBML element count overflow"))?;

    if *element_count > MAX_CONTAINER_ELEMENT_COUNT {
        return Err(MediaError::ResourceLimit(
            "container contains too many EBML elements",
        ));
    }

    let start = source.stream_position()?;

    let mut first = [0_u8; 1];
    if source.read(&mut first)? == 0 {
        return Ok(None);
    }

    let id_width = first[0].leading_zeros() as usize + 1;
    if id_width > 4 {
        return Err(preflight_invalid("invalid EBML element ID width"));
    }

    let mut id = u32::from(first[0]);
    for _ in 1..id_width {
        let mut byte = [0_u8; 1];
        source.read_exact(&mut byte)?;
        id = (id << 8) | u32::from(byte[0]);
    }

    let mut size_first = [0_u8; 1];
    source.read_exact(&mut size_first)?;

    let size_width = size_first[0].leading_zeros() as usize + 1;
    if size_width > 8 {
        return Err(preflight_invalid("invalid EBML element size width"));
    }

    let marker = 1_u8 << (8 - size_width);
    let mut size = u64::from(size_first[0] ^ marker);

    for _ in 1..size_width {
        let mut byte = [0_u8; 1];
        source.read_exact(&mut byte)?;
        size = (size << 8) | u64::from(byte[0]);
    }

    let unknown_size_mask = (1_u64 << (7 * size_width)) - 1;
    let data_size = if size == unknown_size_mask {
        None
    } else {
        Some(size)
    };

    let data_start = source.stream_position()?;

    Ok(Some(PreflightElementHeader {
        id,
        start,
        data_start,
        data_size,
    }))
}

fn preflight_element_end(
    header: PreflightElementHeader,
    parent_end: u64,
) -> Result<u64, MediaError> {
    let size = header
        .data_size
        .ok_or_else(|| preflight_invalid("unexpected unknown-sized EBML child element"))?;

    let end = header
        .data_start
        .checked_add(size)
        .ok_or_else(|| preflight_invalid("EBML element end position overflow"))?;

    if end > parent_end {
        return Err(preflight_invalid(
            "EBML element extends beyond its parent element",
        ));
    }

    Ok(end)
}

fn preflight_skip_element(
    source: &mut PreflightReader<'_>,
    header: PreflightElementHeader,
    parent_end: u64,
) -> Result<(), MediaError> {
    let end = preflight_element_end(header, parent_end)?;
    source.seek(SeekFrom::Start(end))?;
    Ok(())
}

/// Segment-level IDs used by Symphonia's Matroska schema.
///
/// They delimit an unknown-sized Cluster in the same way as Symphonia's
/// EBML iterator: the next Segment child terminates the current Cluster.
fn is_segment_level_element(id: u32) -> bool {
    matches!(
        id,
        0x1941_a469 // Attachments
            | 0x1043_a770 // Chapters
            | EBML_CLUSTER_ID
            | 0x1c53_bb6b // Cues
            | 0x1549_a966 // Info
            | 0x114d_9b74 // SeekHead
            | 0x1254_c367 // Tags
            | 0x1654_ae6b // Tracks
    )
}

fn preflight_block_group(
    source: &mut PreflightReader<'_>,
    group: PreflightElementHeader,
    cluster_end: u64,
    element_count: &mut u64,
) -> Result<(), MediaError> {
    let group_end = preflight_element_end(group, cluster_end)?;
    let mut found_block = false;

    while source.stream_position()? < group_end {
        let child = read_preflight_header(source, element_count)?
            .ok_or_else(|| preflight_invalid("truncated BlockGroup element"))?;

        if child.id == EBML_BLOCK_ID {
            if found_block {
                return Err(preflight_invalid("BlockGroup contains more than one Block"));
            }

            let block_end = preflight_element_end(child, group_end)?;
            let block_size = child
                .data_size
                .expect("preflight_element_end checked the Block size");

            if block_size > MAX_PACKET_BYTES as u64 {
                return Err(MediaError::ResourceLimit(
                    "compressed Matroska block exceeds 16 MiB",
                ));
            }

            found_block = true;
            source.seek(SeekFrom::Start(block_end))?;
        } else {
            // BlockGroup's other fields are scalar or ignored by Symphonia's
            // packet extraction path. Validate and skip them without buffering.
            preflight_skip_element(source, child, group_end)?;
        }
    }

    if source.stream_position()? != group_end {
        return Err(preflight_invalid("BlockGroup element boundary mismatch"));
    }

    if !found_block {
        return Err(preflight_invalid("BlockGroup does not contain a Block"));
    }

    Ok(())
}

fn preflight_cluster(
    source: &mut PreflightReader<'_>,
    cluster: PreflightElementHeader,
    segment_end: u64,
    element_count: &mut u64,
) -> Result<(), MediaError> {
    let unknown_size = cluster.data_size.is_none();
    let cluster_end = match cluster.data_size {
        Some(_) => preflight_element_end(cluster, segment_end)?,
        None => segment_end,
    };

    loop {
        let position = source.stream_position()?;
        if position == cluster_end {
            return Ok(());
        }
        if position > cluster_end {
            return Err(preflight_invalid("Cluster extends beyond its parent"));
        }

        let child = read_preflight_header(source, element_count)?
            .ok_or_else(|| preflight_invalid("truncated Cluster element"))?;

        if is_segment_level_element(child.id) {
            if unknown_size {
                // Leave the Segment-level element for scan_segment.
                source.seek(SeekFrom::Start(child.start))?;
                return Ok(());
            }

            return Err(preflight_invalid(
                "Segment-level element encountered inside a sized Cluster",
            ));
        }

        match child.id {
            EBML_SIMPLE_BLOCK_ID => {
                let block_end = preflight_element_end(child, cluster_end)?;
                let block_size = child
                    .data_size
                    .expect("preflight_element_end checked the SimpleBlock size");

                if block_size > MAX_PACKET_BYTES as u64 {
                    return Err(MediaError::ResourceLimit(
                        "compressed Matroska block exceeds 16 MiB",
                    ));
                }

                source.seek(SeekFrom::Start(block_end))?;
            }
            EBML_BLOCK_GROUP_ID => {
                preflight_block_group(source, child, cluster_end, element_count)?;
            }
            _ => {
                // Timestamp, CRC-32, Void, and all other Cluster children
                // are skipped without allocating their payloads.
                preflight_skip_element(source, child, cluster_end)?;
            }
        }
    }
}

fn preflight_segment(
    source: &mut PreflightReader<'_>,
    segment: PreflightElementHeader,
    source_len: u64,
    element_count: &mut u64,
) -> Result<(), MediaError> {
    let segment_end = match segment.data_size {
        Some(_) => preflight_element_end(segment, source_len)?,
        None => source_len,
    };

    while source.stream_position()? < segment_end {
        let child = read_preflight_header(source, element_count)?
            .ok_or_else(|| preflight_invalid("truncated Segment element"))?;

        if child.id == EBML_CLUSTER_ID {
            preflight_cluster(source, child, segment_end, element_count)?;
        } else {
            // Segment metadata is bounded by the separate initialization
            // read budget. Here we only validate its declared extent.
            preflight_skip_element(source, child, segment_end)?;
        }
    }

    if source.stream_position()? != segment_end {
        return Err(preflight_invalid("Segment element boundary mismatch"));
    }

    Ok(())
}

fn preflight_webm_packet_sizes(source: &mut dyn MediaSource) -> Result<(), MediaError> {
    if !source.is_seekable() {
        return Err(preflight_invalid(
            "WebM packet preflight requires a seekable media source",
        ));
    }

    let source_len = match source.byte_len() {
        Some(length) => length,
        None => source.seek(SeekFrom::End(0))?,
    };

    if source_len > MAX_INPUT_BYTES {
        return Err(MediaError::ResourceLimit("input data exceeds 64 MiB"));
    }

    source.seek(SeekFrom::Start(0))?;
    let mut reader = std::io::BufReader::new(source);

    let mut element_count = 0_u64;
    let mut found_segment = false;

    while reader.stream_position()? < source_len {
        let header = read_preflight_header(&mut reader, &mut element_count)?
            .ok_or_else(|| preflight_invalid("missing WebM Segment"))?;

        if header.id == EBML_SEGMENT_ID {
            preflight_segment(&mut reader, header, source_len, &mut element_count)?;
            found_segment = true;
            break;
        }

        // The EBML header and any preceding top-level elements must have
        // known, bounded sizes.
        preflight_skip_element(&mut reader, header, source_len)?;
    }

    if !found_segment {
        return Err(preflight_invalid("WebM Segment element not found"));
    }

    // Symphonia must begin at the original EBML header.
    reader.seek(SeekFrom::Start(0))?;
    Ok(())
}

fn open_mkv_demuxer(mut source: Box<dyn MediaSource>) -> Result<MkvReader<'static>, MediaError> {
    preflight_webm_packet_sizes(source.as_mut())?;
    let budget = Arc::new(MediaSourceInitializationBudget::default());
    let guarded_source = MediaSourceInitializationGuard {
        source,
        budget: Arc::clone(&budget),
    };

    let stream = MediaSourceStream::new(Box::new(guarded_source), Default::default());
    let result = MkvReader::try_new(stream, FormatOptions::default());

    budget.active.store(false, Ordering::Release);

    // Check independently of `result`: the Matroska reader can stop scanning
    // on some read errors rather than propagate them.
    if budget.exceeded.load(Ordering::Acquire) {
        return Err(MediaError::ResourceLimit(
            "container initialization metadata exceeds 1 MiB",
        ));
    }

    result.map_err(|error| MediaError::InvalidContainer(error.to_string()))
}

#[derive(Debug)]
pub enum MediaError {
    Io(std::io::Error),
    InvalidContainer(String),
    Unsupported(String),
    Decode(String),
    AudioDecode(String),
    ResourceLimit(&'static str),
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "media I/O error: {error}"),
            Self::InvalidContainer(message) => {
                write!(f, "invalid WebM container: {message}")
            }
            Self::Unsupported(message) => write!(f, "unsupported media: {message}"),
            Self::Decode(message) => write!(f, "video decode error: {message}"),
            Self::AudioDecode(message) => write!(f, "audio decode error: {message}"),
            Self::ResourceLimit(message) => {
                write!(f, "media resource limit exceeded: {message}")
            }
        }
    }
}

impl std::error::Error for MediaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for MediaError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A decoded video frame. `pts` is expressed in `time_base` ticks.
#[derive(Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub pts: Option<i64>,
    pub time_base: TimeBase,
    /// Row-major RGBA8 pixel data.
    pub rgba: Vec<u8>,
}

impl VideoFrame {
    /// Returns the presentation timestamp in seconds when available.
    pub fn timestamp_seconds(&self) -> Option<f64> {
        self.pts.map(|pts| {
            pts as f64 * self.time_base.numer.get() as f64 / self.time_base.denom.get() as f64
        })
    }
}

/// A decoded Opus audio packet.
///
/// Samples are interleaved `f32` values. `timestamp_seconds` is the
/// presentation timestamp after applying any packet start trimming.
#[derive(Debug)]
pub struct AudioFrame {
    pub sample_rate: u32,
    pub channels: usize,
    pub timestamp_seconds: Option<f64>,
    pub samples: Vec<f32>,
}

/// Incremental WebM/VP9 decoder.
///
/// Only the selected VP9 video track is decoded. Other tracks, such as audio,
/// are ignored by this first implementation.
pub struct WebmVp9Decoder {
    demuxer: MkvReader<'static>,
    decoder: Vp9Decoder,
    video_track_id: u32,
    time_base: TimeBase,
    demux_eof: bool,
    max_pixels: u64,
    reference_dimensions: [(u32, u32); 8],
}

impl WebmVp9Decoder {
    /// Opens a local WebM file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MediaError> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();

        if file_size > MAX_INPUT_BYTES {
            return Err(MediaError::ResourceLimit("input file exceeds 64 MiB"));
        }

        Self::from_source(Box::new(file), MAX_PIXELS)
    }

    /// Opens WebM data already held in memory.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MediaError> {
        Self::from_vec(bytes.to_vec())
    }

    /// Opens owned WebM data without copying its input buffer.
    pub fn from_vec(bytes: Vec<u8>) -> Result<Self, MediaError> {
        Self::from_shared_bytes(Arc::new(bytes))
    }

    /// Opens WebM data shared with other media decoders.
    ///
    /// Each decoder receives an independent seek position while sharing the
    /// same immutable backing allocation.
    pub fn from_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Self, MediaError> {
        Self::from_shared_bytes_with_pixel_limit(bytes, MAX_PIXELS)
    }

    /// Opens shared WebM data with an explicit decoded-frame pixel ceiling.
    ///
    /// The requested ceiling may tighten, but never relax, the media decoder's
    /// global dimension policy. Frame headers are checked before VP9 decoding.
    pub fn from_shared_bytes_with_pixel_limit(
        bytes: Arc<Vec<u8>>,
        max_pixels: u64,
    ) -> Result<Self, MediaError> {
        if max_pixels == 0 || max_pixels > MAX_PIXELS {
            return Err(MediaError::ResourceLimit(
                "video pixel limit is outside the supported policy",
            ));
        }

        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(MediaError::ResourceLimit("input data exceeds 64 MiB"));
        }

        let source = SharedMemorySource { bytes, position: 0 };

        Self::from_source(Box::new(source), max_pixels)
    }

    fn from_source(source: Box<dyn MediaSource>, max_pixels: u64) -> Result<Self, MediaError> {
        let demuxer = open_mkv_demuxer(source)?;

        let video_track = demuxer
            .tracks()
            .iter()
            .find_map(|track| {
                let is_vp9 = matches!(
                    track.codec_params.as_ref(),
                    Some(CodecParameters::Video(video))
                        if video.codec == CODEC_ID_VP9
                );

                if is_vp9 {
                    track.time_base.map(|time_base| (track.id, time_base))
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                MediaError::Unsupported("WebM file has no VP9 video track with a time base".into())
            })?;

        Ok(Self {
            demuxer,
            decoder: Vp9Decoder::new(),
            video_track_id: video_track.0,
            time_base: video_track.1,
            demux_eof: false,
            max_pixels,
            reference_dimensions: [(0, 0); 8],
        })
    }

    /// Returns the container-reported video duration in seconds.
    ///
    /// Returns `None` when the container does not provide usable duration
    /// metadata.
    pub fn duration_seconds(&self) -> Option<f64> {
        let media_info = self.demuxer.media_info();
        let duration = media_info.duration?;
        let time_base = media_info.time_base?;
        let seconds = time_base.calc_duration(duration)?.as_secs_f64();

        (seconds.is_finite() && seconds > 0.0).then_some(seconds)
    }

    /// Returns the next decoded frame, or `None` after the video ends.
    ///
    /// The decoder is incremental: it does not retain the entire video in
    /// memory. Call this repeatedly to obtain frames in presentation order.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            match self.decoder.next_frame() {
                Ok(frame) => {
                    return convert_frame(frame, self.time_base, self.max_pixels).map(Some);
                }
                Err(Vp9Error::Again) => {
                    // More compressed input is required, or a hidden frame
                    // was consumed. Continue by reading another packet.
                }
                Err(Vp9Error::Eof) => return Ok(None),
                Err(error) => {
                    return Err(MediaError::Decode(error.to_string()));
                }
            }

            if self.demux_eof {
                // The VP9 decoder has been flushed. Continue draining any
                // frames already queued before reporting end-of-stream.
                continue;
            }

            let packet = self
                .demuxer
                .next_packet()
                .map_err(|error| MediaError::InvalidContainer(error.to_string()))?;

            let Some(packet) = packet else {
                self.demux_eof = true;
                self.decoder.flush();
                continue;
            };

            if packet.track_id != self.video_track_id {
                continue;
            }

            if packet.data.as_ref().len() > MAX_PACKET_BYTES {
                return Err(MediaError::ResourceLimit(
                    "compressed video packet exceeds 16 MiB",
                ));
            }

            validate_packet_headers(
                packet.data.as_ref(),
                &mut self.reference_dimensions,
                self.max_pixels,
            )?;

            self.decoder
                .push(packet.data.as_ref(), Some(packet.pts.get()))
                .map_err(|error| MediaError::Decode(error.to_string()))?;
        }
    }
}

/// Incremental WebM/Opus decoder.
///
/// This decoder reads only the selected Opus audio track. Other tracks,
/// including VP9 video, are ignored.
pub struct WebmOpusDecoder {
    demuxer: MkvReader<'static>,
    decoder: OpusDecoder,
    audio_track_id: u32,
    time_base: TimeBase,
}

impl WebmOpusDecoder {
    /// Opens a local WebM file containing an Opus audio track.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, MediaError> {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();

        if file_size > MAX_INPUT_BYTES {
            return Err(MediaError::ResourceLimit("input file exceeds 64 MiB"));
        }

        Self::from_source(Box::new(file))
    }

    /// Opens WebM data already held in memory.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, MediaError> {
        Self::from_shared_bytes(Arc::new(bytes.to_vec()))
    }

    /// Opens WebM data shared with other media decoders.
    pub fn from_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Self, MediaError> {
        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(MediaError::ResourceLimit("input data exceeds 64 MiB"));
        }

        let source = SharedMemorySource { bytes, position: 0 };

        Self::from_source(Box::new(source))
    }

    fn from_source(source: Box<dyn MediaSource>) -> Result<Self, MediaError> {
        let demuxer = open_mkv_demuxer(source)?;

        let (audio_track_id, time_base, codec_params): (u32, TimeBase, AudioCodecParameters) =
            demuxer
                .tracks()
                .iter()
                .find_map(|track| {
                    let params = track.codec_params.as_ref()?.audio()?;

                    if params.codec == CODEC_ID_OPUS {
                        Some((track.id, track.time_base?, params.clone()))
                    } else {
                        None
                    }
                })
                .ok_or_else(|| {
                    MediaError::Unsupported(
                        "WebM file has no Opus audio track with a time base".into(),
                    )
                })?;

        let decoder = OpusDecoder::try_new(&codec_params, &AudioDecoderOptions::default())
            .map_err(|error| MediaError::AudioDecode(error.to_string()))?;

        Ok(Self {
            demuxer,
            decoder,
            audio_track_id,
            time_base,
        })
    }

    /// Returns the next decoded audio packet, or `None` at end of stream.
    ///
    /// The decoder processes packets incrementally and does not retain the
    /// entire audio track in memory.
    pub fn next_frame(&mut self) -> Result<Option<AudioFrame>, MediaError> {
        loop {
            let packet = self
                .demuxer
                .next_packet()
                .map_err(|error| MediaError::InvalidContainer(error.to_string()))?;

            let Some(packet) = packet else {
                return Ok(None);
            };

            if packet.track_id != self.audio_track_id {
                continue;
            }

            if packet.data.as_ref().len() > MAX_PACKET_BYTES {
                return Err(MediaError::ResourceLimit(
                    "compressed audio packet exceeds 16 MiB",
                ));
            }

            let packet_ref = PacketRef::new(
                packet.track_id,
                packet.pts,
                packet.dur,
                packet.data.as_ref(),
            );

            let decoded = self
                .decoder
                .decode_ref(&packet_ref)
                .map_err(|error| MediaError::AudioDecode(error.to_string()))?;

            let sample_rate = decoded.spec().rate();
            let channels = decoded.num_planes();
            let frames = decoded.frames();

            // Opus packets cannot represent more than 120 ms of audio.
            // At 48 kHz, that is 5,760 frames per channel.
            if sample_rate == 0 || channels == 0 || channels > 8 || frames > 5_760 {
                return Err(MediaError::ResourceLimit(
                    "decoded Opus packet exceeds supported audio dimensions",
                ));
            }

            let expected_samples = frames
                .checked_mul(channels)
                .ok_or(MediaError::ResourceLimit("decoded audio size overflow"))?;

            let tick_seconds =
                self.time_base.numer.get() as f64 / self.time_base.denom.get() as f64;

            let trim_start_seconds = packet.trim_start.get() as f64 * tick_seconds;
            let trim_end_seconds = packet.trim_end.get() as f64 * tick_seconds;

            let trim_start_frames = (trim_start_seconds * f64::from(sample_rate))
                .round()
                .max(0.0) as usize;
            let trim_end_frames =
                (trim_end_seconds * f64::from(sample_rate)).round().max(0.0) as usize;

            let start = trim_start_frames.min(frames);
            let end = frames.saturating_sub(trim_end_frames.min(frames));

            if start >= end {
                continue;
            }

            let trimmed = decoded.slice(start..end);
            let trimmed_frames = end - start;
            let trimmed_samples = trimmed_frames
                .checked_mul(channels)
                .ok_or(MediaError::ResourceLimit("trimmed audio size overflow"))?;

            let mut samples = Vec::with_capacity(trimmed_samples);
            trimmed.copy_to_vec_interleaved(&mut samples);

            if samples.len() != trimmed_samples || samples.len() > expected_samples {
                return Err(MediaError::AudioDecode(
                    "decoder returned an unexpected audio buffer length".into(),
                ));
            }

            let timestamp_seconds = packet.pts.get() as f64 * tick_seconds + trim_start_seconds;

            return Ok(Some(AudioFrame {
                sample_rate,
                channels,
                timestamp_seconds: Some(timestamp_seconds),
                samples,
            }));
        }
    }
}

/// Preflight every coded frame in a VP9 packet, in decode order.
///
/// VP9 superframes may contain hidden frames which refresh reference slots.
/// Those frames must be included when tracking dimensions for subsequent
/// packets, even though they do not produce display output.
fn validate_packet_headers(
    data: &[u8],
    reference_dimensions: &mut [(u32, u32); 8],
    max_pixels: u64,
) -> Result<(), MediaError> {
    for frame_data in split_vp9_superframe(data) {
        let mut reader = BitReader::new(frame_data);
        let header = parse_uncompressed_header(&mut reader, reference_dimensions)
            .map_err(|error| MediaError::Decode(error.to_string()))?;

        validate_parsed_vp9_frame_header(&header, reference_dimensions, max_pixels)?;
    }

    Ok(())
}

/// Mirrors rusty_vp9's superframe splitting while retaining borrowed slices.
fn split_vp9_superframe(data: &[u8]) -> Vec<&[u8]> {
    let length = data.len();

    if length >= 2 {
        let marker = data[length - 1];

        if marker & 0xe0 == 0xc0 {
            let frame_count = (marker & 0x7) as usize + 1;
            let magnitude = ((marker >> 3) & 0x3) as usize + 1;
            let index_size = 2 + magnitude * frame_count;

            if length >= index_size && data[length - index_size] == marker {
                let mut frames = Vec::with_capacity(frame_count);
                let mut offset = 0usize;
                let mut index = length - index_size + 1;

                for _ in 0..frame_count {
                    let mut frame_size = 0usize;

                    for byte_index in 0..magnitude {
                        frame_size |= (data[index] as usize) << (byte_index * 8);
                        index += 1;
                    }

                    if let Some(end) = offset.checked_add(frame_size) {
                        if end <= length {
                            frames.push(&data[offset..end]);
                        }
                    }

                    offset = offset.saturating_add(frame_size);
                }

                if !frames.is_empty() {
                    return frames;
                }
            }
        }
    }

    vec![data]
}

/// Validate parsed dimensions and advance the eight VP9 reference dimensions.
///
/// The VP9 parser resolves `frame_size_with_refs` using the supplied reference
/// dimensions, so this also covers inter-frames which inherit their size.
fn validate_parsed_vp9_frame_header(
    header: &FrameHeader,
    reference_dimensions: &mut [(u32, u32); 8],
    max_pixels: u64,
) -> Result<(), MediaError> {
    if header.profile != 0 {
        return Err(MediaError::Unsupported(
            "only VP9 profile 0 is currently supported".into(),
        ));
    }

    if header.show_existing_frame {
        let (width, height) = reference_dimensions[header.frame_to_show as usize];

        if width == 0 || height == 0 {
            return Err(MediaError::Decode(
                "show_existing_frame references an empty frame slot".into(),
            ));
        }

        return validate_dimensions_with_pixel_limit(width, height, max_pixels);
    }

    validate_dimensions_with_pixel_limit(header.width, header.height, max_pixels)?;

    if (header.key_frame || header.intra_only)
        && (header.bit_depth != 8 || header.subsampling_x != 1 || header.subsampling_y != 1)
    {
        return Err(MediaError::Unsupported(
            "only 8-bit 4:2:0 VP9 video is currently supported".into(),
        ));
    }

    // VP9 keyframes refresh every reference slot regardless of the parsed
    // refresh mask. Other frames refresh only the signalled slots.
    let refresh_mask = if header.key_frame {
        0xff
    } else {
        header.refresh_frame_flags
    };

    for (slot, dimensions) in reference_dimensions.iter_mut().enumerate() {
        if refresh_mask & (1 << slot) != 0 {
            *dimensions = (header.width, header.height);
        }
    }

    Ok(())
}

fn validate_dimensions_with_pixel_limit(
    width: u32,
    height: u32,
    max_pixels: u64,
) -> Result<(), MediaError> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > max_pixels
    {
        return Err(MediaError::ResourceLimit(
            "video dimensions exceed the configured limits",
        ));
    }

    Ok(())
}

fn convert_frame(
    frame: rusty_vp9::DecodedFrame,
    time_base: TimeBase,
    max_pixels: u64,
) -> Result<VideoFrame, MediaError> {
    validate_dimensions_with_pixel_limit(frame.width, frame.height, max_pixels)?;

    if frame.bit_depth != 8 || frame.subsampling_x != 1 || frame.subsampling_y != 1 {
        return Err(MediaError::Unsupported(
            "decoded frame is not 8-bit 4:2:0".into(),
        ));
    }

    if frame.planes.len() < 3 || frame.strides.len() < 3 {
        return Err(MediaError::Decode(
            "decoder returned incomplete YUV planes".into(),
        ));
    }

    let width = frame.width as usize;
    let height = frame.height as usize;
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);

    let y_stride = frame.strides[0];
    let u_stride = frame.strides[1];
    let v_stride = frame.strides[2];

    validate_plane(&frame.planes[0], y_stride, width, height)?;
    validate_plane(&frame.planes[1], u_stride, chroma_width, chroma_height)?;
    validate_plane(&frame.planes[2], v_stride, chroma_width, chroma_height)?;

    let pixel_count = width
        .checked_mul(height)
        .ok_or(MediaError::ResourceLimit("decoded pixel count overflow"))?;

    let rgba_capacity = pixel_count
        .checked_mul(4)
        .ok_or(MediaError::ResourceLimit("RGBA buffer size overflow"))?;

    let mut rgba = Vec::with_capacity(rgba_capacity);

    for y in 0..height {
        let y_row = y * y_stride;
        let uv_row = (y / 2) * u_stride;
        let vv_row = (y / 2) * v_stride;

        for x in 0..width {
            let luma = i32::from(frame.planes[0][y_row + x]);
            let u = i32::from(frame.planes[1][uv_row + x / 2]) - 128;
            let v = i32::from(frame.planes[2][vv_row + x / 2]) - 128;

            // BT.601 limited-range YUV to RGB conversion.
            let c = (luma - 16).max(0);
            let r = (298 * c + 409 * v + 128) >> 8;
            let g = (298 * c - 100 * u - 208 * v + 128) >> 8;
            let b = (298 * c + 516 * u + 128) >> 8;

            rgba.push(r.clamp(0, 255) as u8);
            rgba.push(g.clamp(0, 255) as u8);
            rgba.push(b.clamp(0, 255) as u8);
            rgba.push(255);
        }
    }

    Ok(VideoFrame {
        width: frame.width,
        height: frame.height,
        pts: frame.pts,
        time_base,
        rgba,
    })
}

fn validate_plane(
    plane: &[u8],
    stride: usize,
    row_width: usize,
    rows: usize,
) -> Result<(), MediaError> {
    if stride < row_width {
        return Err(MediaError::Decode(
            "decoded plane stride is smaller than its row width".into(),
        ));
    }

    let required = stride
        .checked_mul(rows)
        .ok_or(MediaError::ResourceLimit("decoded plane size overflow"))?;

    if plane.len() < required {
        return Err(MediaError::Decode(
            "decoded plane data is shorter than its declared dimensions".into(),
        ));
    }

    Ok(())
}

/// Seekable media source with shared immutable storage.
#[derive(Debug)]
struct SharedMemorySource {
    bytes: Arc<Vec<u8>>,
    position: u64,
}

impl Read for SharedMemorySource {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let start = usize::try_from(self.position).unwrap_or(usize::MAX);
        let available = self.bytes.len().saturating_sub(start);
        let count = buffer.len().min(available);

        if count > 0 {
            buffer[..count].copy_from_slice(&self.bytes[start..start + count]);
            self.position += count as u64;
        }

        Ok(count)
    }
}

impl Seek for SharedMemorySource {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        let current = i128::from(self.position);
        let length = self.bytes.len() as i128;

        let next = match position {
            SeekFrom::Start(offset) => Some(i128::from(offset)),
            SeekFrom::Current(offset) => current.checked_add(i128::from(offset)),
            SeekFrom::End(offset) => length.checked_add(i128::from(offset)),
        }
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "media seek overflow")
        })?;

        if next < 0 || next > i128::from(u64::MAX) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "media seek position is outside the supported range",
            ));
        }

        self.position = next as u64;
        Ok(self.position)
    }
}

impl MediaSource for SharedMemorySource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9.webm");

    #[test]
    fn demuxer_initialization_read_budget_is_enforced_and_then_released() {
        let bytes = vec![0xA5; MAX_CONTAINER_INITIALIZATION_BYTES as usize + 32];
        let budget = Arc::new(MediaSourceInitializationBudget::default());

        let mut source = MediaSourceInitializationGuard {
            source: Box::new(std::io::Cursor::new(bytes)),
            budget: Arc::clone(&budget),
        };

        assert!(!source.is_seekable());

        let mut buffer = [0_u8; 8192];
        let mut total = 0_u64;

        loop {
            match source.read(&mut buffer) {
                Ok(0) => panic!("test source unexpectedly reached EOF"),
                Ok(count) => total += count as u64,
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                    break;
                }
            }
        }

        assert_eq!(total, MAX_CONTAINER_INITIALIZATION_BYTES);
        assert!(budget.exceeded.load(Ordering::Acquire));

        budget.active.store(false, Ordering::Release);

        let remaining = source
            .read(&mut buffer)
            .expect("normal media reads should resume after initialization");

        assert_eq!(remaining, 32);
        assert_eq!(&buffer[..remaining], &[0xA5; 32]);
    }

    #[test]
    fn decodes_vp9_webm_from_owned_bytes() {
        let mut decoder =
            WebmVp9Decoder::from_vec(FIXTURE.to_vec()).expect("owned WebM data should open");

        let frame = decoder
            .next_frame()
            .expect("first frame should decode")
            .expect("fixture should contain a video frame");

        assert!(frame.width > 0);
        assert!(frame.height > 0);
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4
        );
    }

    #[test]
    fn exposes_container_video_duration() {
        let decoder = WebmVp9Decoder::from_bytes(FIXTURE).expect("test WebM should open");

        let duration = decoder
            .duration_seconds()
            .expect("fixture should expose its container duration");

        assert!(duration.is_finite());
        assert!(duration > 0.0);
        assert!(duration < 10.0);
    }

    #[test]
    fn decodes_vp9_webm_into_timestamped_rgba_frames() {
        let mut decoder = WebmVp9Decoder::from_bytes(FIXTURE).expect("test WebM should open");

        let mut frame_count = 0;
        let mut previous_pts = None;

        while let Some(frame) = decoder.next_frame().expect("frame should decode") {
            assert_eq!(frame.width, 64);
            assert_eq!(frame.height, 48);
            assert_eq!(frame.rgba.len(), 64 * 48 * 4);
            assert!(frame.timestamp_seconds().is_some());

            if let (Some(previous), Some(current)) = (previous_pts, frame.pts) {
                assert!(current >= previous, "frame PTS should not go backwards");
            }

            previous_pts = frame.pts;
            frame_count += 1;
        }

        assert_eq!(frame_count, 5);
    }

    #[test]
    fn vp9_and_opus_decoders_share_one_webm_buffer() {
        use std::sync::Arc;

        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        let shared = Arc::new(AUDIO_FIXTURE.to_vec());

        let mut video = WebmVp9Decoder::from_shared_bytes(Arc::clone(&shared))
            .expect("shared VP9 input should open");

        let mut audio = WebmOpusDecoder::from_shared_bytes(Arc::clone(&shared))
            .expect("shared Opus input should open");

        assert_eq!(
            Arc::strong_count(&shared),
            3,
            "both decoders should retain the same backing allocation"
        );

        let video_frame = video
            .next_frame()
            .expect("VP9 frame should decode")
            .expect("combined fixture should contain video");

        assert_eq!(video_frame.width, 64);
        assert_eq!(video_frame.height, 48);

        let audio_frame = audio
            .next_frame()
            .expect("Opus packet should decode")
            .expect("combined fixture should contain audio");

        assert_eq!(audio_frame.sample_rate, 48_000);
        assert_eq!(audio_frame.channels, 1);
        assert!(!audio_frame.samples.is_empty());
    }

    #[test]
    fn decodes_all_vp9_frames_from_combined_opus_webm() {
        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        let mut decoder =
            WebmVp9Decoder::from_bytes(AUDIO_FIXTURE).expect("combined WebM should open");
        let mut timestamps = Vec::new();

        while let Some(frame) = decoder.next_frame().expect("VP9 frame should decode") {
            assert_eq!(frame.width, 64);
            assert_eq!(frame.height, 48);

            let timestamp = frame
                .timestamp_seconds()
                .expect("combined fixture video frame should have a timestamp");
            assert!(timestamp.is_finite());

            if let Some(previous) = timestamps.last() {
                assert!(
                    timestamp >= *previous - 0.001,
                    "video timestamps must not move backwards"
                );
            }

            timestamps.push(timestamp);
        }

        assert_eq!(
            timestamps.len(),
            15,
            "combined VP9/Opus fixture should decode all 15 video frames; got {timestamps:?}"
        );
    }

    #[test]
    fn decodes_opus_webm_into_timestamped_interleaved_audio() {
        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        let mut decoder =
            WebmOpusDecoder::from_bytes(AUDIO_FIXTURE).expect("WebM Opus fixture should open");

        let mut total_frames = 0_usize;
        let mut packet_count = 0_usize;
        let mut previous_timestamp = None;
        let mut squared_sum = 0.0_f64;
        let mut peak = 0.0_f32;
        let mut sample_count = 0_usize;

        while let Some(frame) = decoder.next_frame().expect("Opus packet should decode") {
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 1);
            assert!(!frame.samples.is_empty());
            assert_eq!(frame.samples.len() % frame.channels, 0);

            let timestamp = frame
                .timestamp_seconds
                .expect("audio packet should have a PTS");
            assert!(timestamp.is_finite());

            if let Some(previous) = previous_timestamp {
                assert!(
                    timestamp >= previous - 0.001,
                    "audio timestamps should not move backwards"
                );
            }
            previous_timestamp = Some(timestamp);

            total_frames += frame.samples.len() / frame.channels;
            packet_count += 1;

            for &sample in &frame.samples {
                peak = peak.max(sample.abs());
                squared_sum += f64::from(sample) * f64::from(sample);
                sample_count += 1;
            }
        }

        assert!(packet_count > 10, "expected multiple decoded Opus packets");
        assert!(
            total_frames > 48_000 && total_frames < 80_000,
            "expected approximately 1.5 seconds of audio, got {total_frames} frames"
        );
        assert!(sample_count > 0);

        let rms = (squared_sum / sample_count as f64).sqrt();
        assert!(peak > 0.02, "decoded audio should not be silent");
        assert!(rms > 0.005, "decoded audio RMS should be measurable");
    }

    fn assert_malformed_webm_rejected_without_panicking(label: &str, bytes: &[u8]) {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let video = catch_unwind(AssertUnwindSafe(|| WebmVp9Decoder::from_bytes(bytes)));
        assert!(
            matches!(video, Ok(Err(_))),
            "{label}: VP9 decoder should return an error without panicking"
        );

        let audio = catch_unwind(AssertUnwindSafe(|| WebmOpusDecoder::from_bytes(bytes)));
        assert!(
            matches!(audio, Ok(Err(_))),
            "{label}: Opus decoder should return an error without panicking"
        );
    }

    #[test]
    fn malformed_and_truncated_webm_is_rejected_without_panicking() {
        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        assert_malformed_webm_rejected_without_panicking("empty input", &[]);
        assert_malformed_webm_rejected_without_panicking("zero-filled input", &[0; 32]);
        assert_malformed_webm_rejected_without_panicking(
            "truncated EBML header",
            &[0x1a, 0x45, 0xdf, 0xa3],
        );

        for (name, fixture) in [
            ("VP9 fixture", FIXTURE),
            ("VP9 and Opus fixture", AUDIO_FIXTURE),
        ] {
            let truncation_points = [
                0,
                1,
                4,
                8,
                fixture.len() / 4,
                fixture.len() / 2,
                fixture.len() - 1,
            ];

            for length in truncation_points {
                assert!(
                    length < fixture.len(),
                    "test truncation must shorten the fixture"
                );

                assert_malformed_webm_rejected_without_panicking(
                    &format!("{name} truncated at {length} bytes"),
                    &fixture[..length],
                );
            }
        }
    }

    #[test]
    fn renderer_pixel_limit_rejects_invalid_policy_values_at_open() {
        for invalid_limit in [0, MAX_PIXELS + 1, u64::MAX] {
            let result = WebmVp9Decoder::from_shared_bytes_with_pixel_limit(
                Arc::new(FIXTURE.to_vec()),
                invalid_limit,
            );

            assert!(
                matches!(result, Err(MediaError::ResourceLimit(_))),
                "pixel limit {invalid_limit} should be rejected before container decoding"
            );
        }
    }

    fn block_codec_payload_range(
        reader: &mut PreflightReader<'_>,
        block: PreflightElementHeader,
        parent_end: u64,
        wanted_track: u32,
    ) -> Option<std::ops::Range<usize>> {
        let block_end = preflight_element_end(block, parent_end).ok()?;
        let block_size = block.data_size?;
        let block_start = usize::try_from(block.data_start).ok()?;

        if block_size < 5 || block_size > MAX_PACKET_BYTES as u64 {
            reader.seek(SeekFrom::Start(block_end)).ok()?;
            return None;
        }

        reader.seek(SeekFrom::Start(block.data_start)).ok()?;

        let mut first = [0_u8; 1];
        reader.read_exact(&mut first).ok()?;

        let track_width = first[0].leading_zeros() as usize + 1;
        if track_width > 8 || u64::try_from(track_width + 3).ok()? >= block_size {
            reader.seek(SeekFrom::Start(block_end)).ok()?;
            return None;
        }

        let mut track = u64::from(first[0] & (0xff_u8 >> track_width));
        for _ in 1..track_width {
            let mut byte = [0_u8; 1];
            reader.read_exact(&mut byte).ok()?;
            track = (track << 8) | u64::from(byte[0]);
        }

        // Skip the signed relative timestamp and block flags.
        let mut block_header = [0_u8; 3];
        reader.read_exact(&mut block_header).ok()?;

        let payload_start = usize::try_from(reader.stream_position().ok()?).ok()?;
        let payload_end = usize::try_from(block_end).ok()?;

        reader.seek(SeekFrom::Start(block_end)).ok()?;

        if track == u64::from(wanted_track) && payload_start < payload_end {
            let _ = block_start;
            Some(payload_start..payload_end)
        } else {
            None
        }
    }

    fn find_codec_payload_range(bytes: &[u8], wanted_track: u32) -> Option<std::ops::Range<usize>> {
        let mut source = SharedMemorySource {
            bytes: Arc::new(bytes.to_vec()),
            position: 0,
        };
        let source_len = bytes.len() as u64;
        let mut reader = std::io::BufReader::new(&mut source as &mut dyn MediaSource);
        let mut element_count = 0_u64;

        let segment = loop {
            let header = read_preflight_header(&mut reader, &mut element_count).ok()??;

            if header.id == EBML_SEGMENT_ID {
                break header;
            }

            preflight_skip_element(&mut reader, header, source_len).ok()?;
        };

        let segment_end = match segment.data_size {
            Some(_) => preflight_element_end(segment, source_len).ok()?,
            None => source_len,
        };

        while reader.stream_position().ok()? < segment_end {
            let child = read_preflight_header(&mut reader, &mut element_count).ok()??;

            if child.id != EBML_CLUSTER_ID {
                preflight_skip_element(&mut reader, child, segment_end).ok()?;
                continue;
            }

            let unknown_cluster_size = child.data_size.is_none();
            let cluster_end = match child.data_size {
                Some(_) => preflight_element_end(child, segment_end).ok()?,
                None => segment_end,
            };

            loop {
                let position = reader.stream_position().ok()?;
                if position == cluster_end {
                    break;
                }
                if position > cluster_end {
                    return None;
                }

                let block_child = read_preflight_header(&mut reader, &mut element_count).ok()??;

                if is_segment_level_element(block_child.id) {
                    if unknown_cluster_size {
                        reader.seek(SeekFrom::Start(block_child.start)).ok()?;
                        break;
                    }
                    return None;
                }

                match block_child.id {
                    EBML_SIMPLE_BLOCK_ID => {
                        if let Some(range) = block_codec_payload_range(
                            &mut reader,
                            block_child,
                            cluster_end,
                            wanted_track,
                        ) {
                            return Some(range);
                        }
                    }
                    EBML_BLOCK_GROUP_ID => {
                        let group_end = preflight_element_end(block_child, cluster_end).ok()?;

                        while reader.stream_position().ok()? < group_end {
                            let nested =
                                read_preflight_header(&mut reader, &mut element_count).ok()??;

                            if nested.id == EBML_BLOCK_ID {
                                if let Some(range) = block_codec_payload_range(
                                    &mut reader,
                                    nested,
                                    group_end,
                                    wanted_track,
                                ) {
                                    return Some(range);
                                }
                            } else {
                                preflight_skip_element(&mut reader, nested, group_end).ok()?;
                            }
                        }

                        if reader.stream_position().ok()? != group_end {
                            return None;
                        }
                    }
                    _ => {
                        preflight_skip_element(&mut reader, block_child, cluster_end).ok()?;
                    }
                }
            }
        }

        None
    }

    #[test]
    fn corrupt_vp9_packet_header_returns_decode_error_without_panicking() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let decoder =
            WebmVp9Decoder::from_bytes(FIXTURE).expect("original VP9 fixture should open");
        let video_track = decoder.video_track_id;

        let range = find_codec_payload_range(FIXTURE, video_track)
            .expect("fixture should contain a VP9 block");

        assert!(
            range.len() >= 4,
            "VP9 payload should contain a frame header and coded data"
        );

        let mut corrupted = FIXTURE.to_vec();

        // VP9 frame_marker is the first two bits. Zero is not the valid marker.
        corrupted[range.start] = 0x00;

        let mut decoder = WebmVp9Decoder::from_bytes(&corrupted)
            .expect("container structure should remain valid after payload corruption");

        let outcome = catch_unwind(AssertUnwindSafe(|| decoder.next_frame()));

        assert!(
            matches!(outcome, Ok(Err(MediaError::Decode(_)))),
            "corrupt VP9 header should return MediaError::Decode without panicking"
        );
    }

    #[test]
    fn corrupt_opus_packet_returns_audio_error_without_panicking() {
        use std::panic::{AssertUnwindSafe, catch_unwind};

        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        let decoder = WebmOpusDecoder::from_bytes(AUDIO_FIXTURE)
            .expect("original combined VP9/Opus fixture should open");
        let audio_track = decoder.audio_track_id;

        let range = find_codec_payload_range(AUDIO_FIXTURE, audio_track)
            .expect("fixture should contain an Opus block");

        assert!(
            range.len() >= 2,
            "Opus packet should contain at least its TOC and frame-count bytes"
        );

        let mut corrupted = AUDIO_FIXTURE.to_vec();

        // Code 3 with a zero frame count is not a valid Opus packet.
        corrupted[range.start] = 0xff;
        corrupted[range.start + 1] = 0x00;

        let mut decoder = WebmOpusDecoder::from_bytes(&corrupted)
            .expect("container structure should remain valid after payload corruption");

        let outcome = catch_unwind(AssertUnwindSafe(|| decoder.next_frame()));

        assert!(
            matches!(outcome, Ok(Err(MediaError::AudioDecode(_)))),
            "corrupt Opus packet should return MediaError::AudioDecode without panicking"
        );
    }

    #[test]
    fn renderer_pixel_limit_rejects_oversized_keyframe_before_decode() {
        let mut decoder = WebmVp9Decoder::from_shared_bytes_with_pixel_limit(
            Arc::new(FIXTURE.to_vec()),
            64 * 48 - 1,
        )
        .expect("fixture should open with a lower pixel ceiling");

        assert!(matches!(
            decoder.next_frame(),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn renderer_pixel_limit_accepts_all_frames_from_combined_fixture() {
        const AUDIO_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/tiny-vp9-opus.webm");

        let mut decoder = WebmVp9Decoder::from_shared_bytes_with_pixel_limit(
            Arc::new(AUDIO_FIXTURE.to_vec()),
            64 * 48,
        )
        .expect("combined fixture should open at its exact pixel boundary");

        let mut frame_count = 0;

        while let Some(frame) = decoder
            .next_frame()
            .expect("bounded VP9 frame should decode")
        {
            assert_eq!(frame.width, 64);
            assert_eq!(frame.height, 48);
            frame_count += 1;
        }

        assert_eq!(frame_count, 15);
    }

    #[test]
    fn vp9_header_validation_tracks_and_limits_reference_dimensions() {
        let mut reference_dimensions = [(0, 0); 8];

        let key_header = FrameHeader {
            profile: 0,
            key_frame: true,
            width: 64,
            height: 48,
            bit_depth: 8,
            subsampling_x: 1,
            subsampling_y: 1,
            ..FrameHeader::default()
        };

        validate_parsed_vp9_frame_header(&key_header, &mut reference_dimensions, 64 * 48)
            .expect("keyframe should fit the inclusive pixel limit");

        assert_eq!(reference_dimensions, [(64, 48); 8]);

        let inter_header = FrameHeader {
            profile: 0,
            width: 64,
            height: 48,
            refresh_frame_flags: 0b0000_0010,
            ..FrameHeader::default()
        };

        assert!(matches!(
            validate_parsed_vp9_frame_header(&inter_header, &mut reference_dimensions, 64 * 48 - 1,),
            Err(MediaError::ResourceLimit(_))
        ));

        validate_parsed_vp9_frame_header(&inter_header, &mut reference_dimensions, 64 * 48)
            .expect("inherited frame should fit at the inclusive boundary");

        assert_eq!(reference_dimensions[1], (64, 48));

        let show_existing_header = FrameHeader {
            profile: 0,
            show_existing_frame: true,
            frame_to_show: 1,
            ..FrameHeader::default()
        };

        assert!(matches!(
            validate_parsed_vp9_frame_header(
                &show_existing_header,
                &mut reference_dimensions,
                64 * 48 - 1,
            ),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn vp9_superframe_split_preserves_coded_frame_order() {
        // Two frame payloads followed by a two-frame, one-byte-size index.
        let packet = [0x10, 0x20, 0x30, 0xc1, 0x02, 0x01, 0xc1];
        let frames = split_vp9_superframe(&packet);

        assert_eq!(frames, vec![&packet[0..2], &packet[2..3]]);
    }

    #[test]
    fn rejects_input_over_the_configured_file_limit() {
        let oversized = vec![0_u8; MAX_INPUT_BYTES as usize + 1];

        assert!(matches!(
            WebmVp9Decoder::from_bytes(&oversized),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn rejects_excessive_video_dimensions() {
        assert!(matches!(
            validate_dimensions_with_pixel_limit(MAX_DIMENSION + 1, 16, MAX_PIXELS),
            Err(MediaError::ResourceLimit(_))
        ));
    }
}

#[cfg(test)]
mod ebml_preflight_tests {
    use super::*;

    fn encode_element_size(size: usize) -> Vec<u8> {
        let size = size as u64;

        for width in 1..=8 {
            let data_bits = 7 * width;
            let reserved_unknown = (1_u64 << data_bits) - 1;

            if size < reserved_unknown {
                let encoded = size | (1_u64 << data_bits);
                return (0..width)
                    .rev()
                    .map(|shift| (encoded >> (shift * 8)) as u8)
                    .collect();
            }
        }

        panic!("test EBML element is too large");
    }

    fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut result = id.to_vec();
        result.extend(encode_element_size(payload.len()));
        result.extend_from_slice(payload);
        result
    }

    fn unknown_master(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut result = id.to_vec();
        result.push(0xff);
        result.extend_from_slice(payload);
        result
    }

    fn source_for(bytes: Vec<u8>) -> SharedMemorySource {
        SharedMemorySource {
            bytes: Arc::new(bytes),
            position: 0,
        }
    }

    fn encode_size_vint_with_width(value: u64, width: usize) -> Vec<u8> {
        assert!((1..=8).contains(&width));

        let data_bits = 7 * width;
        let maximum = (1_u64 << data_bits) - 1;
        assert!(value <= maximum);

        let encoded = value | (1_u64 << data_bits);

        (0..width)
            .rev()
            .map(|shift| (encoded >> (shift * 8)) as u8)
            .collect()
    }

    fn header_for_size_vint(
        width: usize,
        value: u64,
    ) -> Result<PreflightElementHeader, MediaError> {
        let mut bytes = vec![0xec];
        bytes.extend(encode_size_vint_with_width(value, width));

        let mut source = source_for(bytes);
        let mut reader = std::io::BufReader::new(&mut source as &mut dyn MediaSource);
        let mut count = 0;

        read_preflight_header(&mut reader, &mut count)?
            .ok_or_else(|| preflight_invalid("test header unexpectedly missing"))
    }

    fn source_with_void_cluster_children(child_count: usize) -> SharedMemorySource {
        let mut payload = Vec::with_capacity(child_count * 2);

        for _ in 0..child_count {
            payload.extend_from_slice(&[0xec, 0x80]);
        }

        let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &payload);
        source_for(wrap_in_unknown_segment(&cluster))
    }

    fn wrap_in_unknown_segment(payload: &[u8]) -> Vec<u8> {
        unknown_master(&[0x18, 0x53, 0x80, 0x67], payload)
    }

    #[test]
    fn rejects_oversized_simple_block_before_demuxing() {
        let payload = vec![0_u8; MAX_PACKET_BYTES + 1];
        let block = element(&[0xa3], &payload);
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &block);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn rejects_oversized_block_inside_block_group_before_demuxing() {
        let payload = vec![0_u8; MAX_PACKET_BYTES + 1];
        let block = element(&[0xa1], &payload);
        let group = element(&[0xa0], &block);
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &group);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn accepts_unknown_cluster_followed_by_segment_sibling_and_another_cluster() {
        let small_block = element(&[0xa3], &[0x81, 0x00, 0x00, 0x00]);
        let first_cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &small_block);
        let tracks = element(&[0x16, 0x54, 0xae, 0x6b], &[]);
        let second_cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &small_block);

        let mut segment_payload = first_cluster;
        segment_payload.extend(tracks);
        segment_payload.extend(second_cluster);

        let mut source = source_for(wrap_in_unknown_segment(&segment_payload));

        assert!(preflight_webm_packet_sizes(&mut source).is_ok());
        assert_eq!(source.position, 0);
    }

    #[test]
    fn rejects_unknown_sized_simple_block() {
        let mut block = vec![0xa3, 0xff];
        block.extend_from_slice(&[0x81, 0x00, 0x00, 0x00]);

        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &block);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_block_extent_past_cluster_boundary() {
        let mut block = vec![0xa3];
        block.extend(encode_element_size(100));
        block.push(0x81);

        let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &block);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_truncated_element_id() {
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &[0x1f]);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(preflight_webm_packet_sizes(&mut source).is_err());
    }

    #[test]
    fn rejects_truncated_element_size() {
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &[0xa3]);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(preflight_webm_packet_sizes(&mut source).is_err());
    }

    #[test]
    fn rejects_zero_prefixed_element_id_vint() {
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &[0x00]);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_zero_prefixed_element_size_vint() {
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &[0xa3, 0x00]);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_metadata_element_past_cluster_boundary() {
        let mut void = vec![0xec];
        void.extend(encode_element_size(64));

        let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &void);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_block_group_without_block() {
        let void = element(&[0xec], &[]);
        let group = element(&[0xa0], &void);
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &group);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn rejects_block_group_with_duplicate_blocks() {
        let block = element(&[0xa1], &[0x81, 0x00, 0x00, 0x00]);
        let mut group_payload = block.clone();
        group_payload.extend_from_slice(&block);

        let group = element(&[0xa0], &group_payload);
        let cluster = unknown_master(&[0x1f, 0x43, 0xb6, 0x75], &group);
        let mut source = source_for(wrap_in_unknown_segment(&cluster));

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn accepts_all_supported_element_id_widths() {
        for width in 1..=4 {
            let mut id_bytes = vec![0x80_u8 >> (width - 1)];
            for index in 1..width {
                id_bytes.push(index as u8);
            }

            let expected_id = id_bytes
                .iter()
                .fold(0_u32, |id, byte| (id << 8) | u32::from(*byte));

            let mut bytes = id_bytes;
            bytes.push(0x80); // Zero-sized element.

            let mut source = source_for(bytes);
            let mut reader = std::io::BufReader::new(&mut source as &mut dyn MediaSource);
            let mut count = 0;

            let header = read_preflight_header(&mut reader, &mut count)
                .unwrap()
                .unwrap();

            assert_eq!(header.id, expected_id, "ID width {width}");
            assert_eq!(header.data_size, Some(0), "ID width {width}");
        }
    }

    #[test]
    fn recognizes_unknown_size_vint_at_every_supported_width() {
        for width in 1..=8 {
            let data_bits = 7 * width;
            let unknown_size = (1_u64 << data_bits) - 1;

            let header = header_for_size_vint(width, unknown_size)
                .unwrap_or_else(|error| panic!("width {width}: {error}"));

            assert_eq!(header.data_size, None, "size width {width}");
        }
    }

    #[test]
    fn recognizes_maximum_known_size_vint_at_every_supported_width() {
        for width in 1..=8 {
            let data_bits = 7 * width;
            let unknown_size = (1_u64 << data_bits) - 1;
            let maximum_known_size = unknown_size - 1;

            let header = header_for_size_vint(width, maximum_known_size)
                .unwrap_or_else(|error| panic!("width {width}: {error}"));

            assert_eq!(
                header.data_size,
                Some(maximum_known_size),
                "size width {width}"
            );
        }
    }

    #[test]
    fn rejects_truncated_multibyte_size_vints() {
        for width in 2..=8 {
            let marker = 1_u8 << (8 - width);
            let bytes = vec![0xec, marker];

            let mut source = source_for(bytes);
            let mut reader = std::io::BufReader::new(&mut source as &mut dyn MediaSource);
            let mut count = 0;

            assert!(
                read_preflight_header(&mut reader, &mut count).is_err(),
                "truncated size VINT width {width} was accepted"
            );
        }
    }

    #[test]
    fn rejects_element_end_integer_overflow() {
        let header = PreflightElementHeader {
            id: EBML_SIMPLE_BLOCK_ID,
            start: u64::MAX - 2,
            data_start: u64::MAX - 2,
            data_size: Some(3),
        };

        assert!(matches!(
            preflight_element_end(header, u64::MAX),
            Err(MediaError::InvalidContainer(_))
        ));
    }

    #[test]
    fn accepts_container_at_exact_element_count_limit() {
        // One Segment header + one Cluster header + MAX-2 child headers.
        let child_count = (MAX_CONTAINER_ELEMENT_COUNT - 2) as usize;
        let mut source = source_with_void_cluster_children(child_count);

        assert!(
            preflight_webm_packet_sizes(&mut source).is_ok(),
            "container at exact element-count limit was rejected"
        );
        assert_eq!(source.position, 0);
    }

    #[test]
    fn rejects_container_with_too_many_elements() {
        // One Segment header + one Cluster header + MAX-1 child headers.
        let child_count = (MAX_CONTAINER_ELEMENT_COUNT - 1) as usize;
        let mut source = source_with_void_cluster_children(child_count);

        assert!(matches!(
            preflight_webm_packet_sizes(&mut source),
            Err(MediaError::ResourceLimit(_))
        ));
    }

    #[test]
    fn every_truncated_prefix_of_a_valid_file_is_panic_free() {
        let block = element(&[0xa3], &[0x81, 0x00, 0x00, 0x00]);
        let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &block);
        let fixture = wrap_in_unknown_segment(&cluster);

        for end in 0..fixture.len() {
            let mut source = source_for(fixture[..end].to_vec());
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = preflight_webm_packet_sizes(&mut source);
            }));

            assert!(
                outcome.is_ok(),
                "preflight panicked on truncated fixture prefix of {end} bytes"
            );
        }
    }

    #[test]
    fn deterministic_malformed_payloads_are_panic_free() {
        let mut state = 0x6d2b_79f5_u32;

        for case in 0..256 {
            let length = (case * 37) % 192;
            let mut payload = Vec::with_capacity(length);

            for _ in 0..length {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                payload.push((state >> 24) as u8);
            }

            let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &payload);
            let mut source = source_for(wrap_in_unknown_segment(&cluster));

            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = preflight_webm_packet_sizes(&mut source);
            }));

            assert!(
                outcome.is_ok(),
                "preflight panicked on deterministic malformed case {case}"
            );
        }
    }
}
