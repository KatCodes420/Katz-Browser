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

use rusty_vp9::{BitReader, Error as Vp9Error, Vp9Decoder, parse_uncompressed_header};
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
}

impl WebmVp9Decoder {
    /// Opens a local WebM file.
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
        if bytes.len() as u64 > MAX_INPUT_BYTES {
            return Err(MediaError::ResourceLimit("input data exceeds 64 MiB"));
        }

        let source = SharedMemorySource { bytes, position: 0 };

        Self::from_source(Box::new(source))
    }

    fn from_source(source: Box<dyn MediaSource>) -> Result<Self, MediaError> {
        let stream = MediaSourceStream::new(source, Default::default());

        let demuxer = MkvReader::try_new(stream, FormatOptions::default())
            .map_err(|error| MediaError::InvalidContainer(error.to_string()))?;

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
        })
    }

    /// Returns the next decoded frame, or `None` after the video ends.
    ///
    /// The decoder is incremental: it does not retain the entire video in
    /// memory. Call this repeatedly to obtain frames in presentation order.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        loop {
            match self.decoder.next_frame() {
                Ok(frame) => {
                    return convert_frame(frame, self.time_base).map(Some);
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

            validate_packet_header(packet.data.as_ref())?;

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
        let stream = MediaSourceStream::new(source, Default::default());

        let demuxer = MkvReader::try_new(stream, FormatOptions::default())
            .map_err(|error| MediaError::InvalidContainer(error.to_string()))?;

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

/// Validate keyframe dimensions before passing the packet to the decoder.
/// Inter frames inherit dimensions from previously validated reference frames.
fn validate_packet_header(data: &[u8]) -> Result<(), MediaError> {
    let mut reader = BitReader::new(data);

    let header = parse_uncompressed_header(&mut reader, &[(0, 0); 8])
        .map_err(|error| MediaError::Decode(error.to_string()))?;

    if header.profile != 0 {
        return Err(MediaError::Unsupported(
            "only VP9 profile 0 is currently supported".into(),
        ));
    }

    if header.show_existing_frame {
        return Ok(());
    }

    if header.key_frame || header.intra_only {
        validate_dimensions(header.width, header.height)?;

        if header.bit_depth != 8 || header.subsampling_x != 1 || header.subsampling_y != 1 {
            return Err(MediaError::Unsupported(
                "only 8-bit 4:2:0 VP9 video is currently supported".into(),
            ));
        }
    }

    Ok(())
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), MediaError> {
    if width == 0
        || height == 0
        || width > MAX_DIMENSION
        || height > MAX_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_PIXELS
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
) -> Result<VideoFrame, MediaError> {
    validate_dimensions(frame.width, frame.height)?;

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
            validate_dimensions(MAX_DIMENSION + 1, 16),
            Err(MediaError::ResourceLimit(_))
        ));
    }
}
