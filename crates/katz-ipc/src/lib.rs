//! Shared, versioned IPC protocol for Katz browser processes.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

/// Current renderer IPC protocol version.
pub const IPC_PROTOCOL_VERSION: u16 = 14;

/// Maximum serialized message size, excluding the four-byte length prefix.
pub const MAX_IPC_FRAME_BYTES: usize = 64 * 1024;

/// One message exchanged between the browser and renderer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcMessage {
    pub protocol_version: u16,
    pub request_id: u64,
    pub kind: IpcMessageKind,
}

impl IpcMessage {
    /// Validate the protocol version and message-specific field limits.
    pub fn validate(&self) -> io::Result<()> {
        if self.protocol_version != IPC_PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported IPC protocol version",
            ));
        }

        validate_message(self)
    }
}

/// Maximum resource body accepted by the IPC resource broker.
pub const MAX_IPC_RESOURCE_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Maximum media timeline position accepted over renderer IPC (24 hours).
pub const MAX_IPC_HTML_VIDEO_TIME_MICROS: u64 = 86_400_000_000;
/// Maximum distinct HTML video nodes authorized to send media events per document.
pub const MAX_IPC_HTML_VIDEO_NODES: usize = 4;

/// Maximum interleaved f32 samples in one isolated HTML video PCM frame.
/// Opus packets are limited to 5,760 frames per channel and eight channels.
pub const MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES: usize = 5_760 * 8;
/// Maximum raw PCM payload per isolated HTML video IPC frame.
pub const MAX_IPC_HTML_VIDEO_PCM_FRAME_BYTES: usize =
    MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES * std::mem::size_of::<f32>();
pub const MIN_IPC_HTML_VIDEO_PCM_SAMPLE_RATE: u32 = 8_000;
pub const MAX_IPC_HTML_VIDEO_PCM_SAMPLE_RATE: u32 = 192_000;
pub const MAX_IPC_HTML_VIDEO_PCM_CHANNELS: u8 = 8;

/// One validated PCM packet received from an isolated renderer.
#[derive(Clone, Debug, PartialEq)]
pub struct AssembledRendererAudioFrame {
    pub node_index: u32,
    pub frame_id: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub timestamp_micros: u64,
    /// Interleaved little-endian f32 samples decoded into host-native values.
    pub samples: Vec<f32>,
}

/// Maximum top-level document body accepted by the IPC protocol.
pub const MAX_IPC_DOCUMENT_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum pixels in one renderer-produced frame.
pub const MAX_IPC_RENDERER_FRAME_PIXELS: usize = 16 * 1024 * 1024;
/// Maximum width or height of one renderer-produced frame.
pub const MAX_IPC_RENDERER_FRAME_DIMENSION: u32 = 16_384;
/// Maximum raw frame payload (four bytes per pixel).
pub const MAX_IPC_RENDERER_FRAME_BYTES: usize = MAX_IPC_RENDERER_FRAME_PIXELS * 4;

/// Maximum resource body chunk carried by one IPC message.
pub const MAX_IPC_RESOURCE_CHUNK_BYTES: usize = 8 * 1024;

/// Maximum URL or base-URL length accepted in a resource request.
pub const MAX_IPC_RESOURCE_URL_BYTES: usize = 8 * 1024;

/// Maximum resource error detail carried by one IPC message.
pub const MAX_IPC_RESOURCE_ERROR_BYTES: usize = 4 * 1024;

/// Maximum absolute logical-pixel coordinate accepted for renderer input.
pub const MAX_IPC_INPUT_COORDINATE: f64 = 1_000_000.0;
/// Maximum absolute logical-pixel wheel delta accepted for renderer input.
pub const MAX_IPC_INPUT_WHEEL_DELTA: f64 = 1_000_000.0;
/// Maximum keyboard key and physical-code string lengths.
pub const MAX_IPC_INPUT_KEY_BYTES: usize = 256;
pub const MAX_IPC_INPUT_CODE_BYTES: usize = 128;
/// Maximum committed text or keyboard text payload.
pub const MAX_IPC_INPUT_TEXT_BYTES: usize = 16 * 1024;

/// Maximum response Content-Type length.
pub const MAX_IPC_RESOURCE_CONTENT_TYPE_BYTES: usize = 1024;

/// Fetch mode requested by the renderer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceFetchMode {
    NoCors,
    Cors,
}

/// Credentials policy requested by the renderer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceCredentialsMode {
    SameOrigin,
    Include,
}

/// Typed resource-fetch failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceErrorKind {
    InvalidUrl,
    Blocked,
    NotFound,
    Failed,
    TooLarge,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererPixelFormat {
    /// Four bytes per pixel: blue, green, red, unused alpha byte.
    Bgrx8,
}

/// Modifier state accompanying browser-originated input.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserInputModifiers {
    pub shift_key: bool,
    pub ctrl_key: bool,
    pub alt_key: bool,
    pub meta_key: bool,
}

/// Playback command generated by an isolated HTML video element.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HtmlVideoPlaybackCommand {
    Play,
    Pause,
    Seek { resume_after_seek: bool },
}

/// Status emitted by the isolated renderer's HTML video audio decoder.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HtmlVideoAudioStatus {
    Unavailable,
    Ended,
}

/// Versioned browser-renderer process and resource-broker messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum IpcMessageKind {
    RendererHello {
        process_id: u32,
    },
    BrowserReady,

    /// Browser updates the renderer's logical CSS-pixel page viewport.
    ///
    /// The dimensions exclude browser chrome and are bounded by the renderer
    /// frame policy to prevent unbounded surface allocations.
    BrowserViewportResize {
        document_context_id: [u8; 16],
        width: u32,
        height: u32,
    },

    /// Trusted browser audio clock for one isolated HTML video element.
    BrowserHtmlVideoAudioClock {
        document_context_id: [u8; 16],
        node_index: u32,
        media_time_micros: u64,
        audio_available: bool,
        playing: bool,
    },

    /// GUI pointer movement in logical CSS pixels relative to the page viewport.
    BrowserPointerMove {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
        buttons: u16,
        modifiers: BrowserInputModifiers,
    },

    /// GUI mouse-button transition in logical CSS pixels relative to the page viewport.
    BrowserMouseButton {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
        button: i16,
        buttons: u16,
        pressed: bool,
        modifiers: BrowserInputModifiers,
    },

    /// Cancel an in-progress primary mouse press without synthesizing a click.
    BrowserMouseCancel {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
        buttons: u16,
        modifiers: BrowserInputModifiers,
    },

    /// A touch gesture crossed the drag threshold in the browser host.
    ///
    /// The renderer preserves an HTML video timeline capture when present;
    /// otherwise it cancels the compatibility mouse press without a click.
    BrowserTouchDragStart {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
        modifiers: BrowserInputModifiers,
    },

    /// End a touch drag. An active video timeline capture commits its seek.
    BrowserTouchDragEnd {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
    },

    /// GUI wheel delta in logical CSS pixels, using Winit's sign convention.
    BrowserWheel {
        document_context_id: [u8; 16],
        client_x: f64,
        client_y: f64,
        delta_x: f64,
        delta_y: f64,
    },

    /// Keyboard transition; text is the optional text supplied with the key event.
    BrowserKeyboardEvent {
        document_context_id: [u8; 16],
        key: String,
        code: String,
        pressed: bool,
        repeat: bool,
        modifiers: BrowserInputModifiers,
        text: Option<String>,
    },

    /// Committed text, including text committed through the platform IME.
    BrowserTextInput {
        document_context_id: [u8; 16],
        text: String,
    },

    /// A renderer document asks the browser to navigate its top-level context.
    RendererNavigationRequest {
        document_context_id: [u8; 16],
        destination: String,
    },

    RendererHtmlVideoPlayback {
        document_context_id: [u8; 16],
        node_index: u32,
        command: HtmlVideoPlaybackCommand,
        media_time_micros: u64,
    },

    /// Renderer announces a raw interleaved f32 PCM payload immediately
    /// following this header. The payload is bounded and context-bound.
    RendererHtmlVideoPcmFrameStart {
        document_context_id: [u8; 16],
        node_index: u32,
        frame_id: u64,
        sample_rate: u32,
        channels: u8,
        timestamp_micros: u64,
        sample_count: u32,
        byte_len: u32,
    },

    /// Renderer reports the state of the isolated HTML video audio decoder.
    RendererHtmlVideoAudioStatus {
        document_context_id: [u8; 16],
        node_index: u32,
        status: HtmlVideoAudioStatus,
        media_time_micros: u64,
        playing: bool,
    },

    /// Renderer announces a raw binary frame immediately following this header.
    RendererFrameStart {
        document_context_id: [u8; 16],
        frame_id: u64,
        width: u32,
        height: u32,
        pixel_format: RendererPixelFormat,
        byte_len: u32,
    },

    /// Browser assigns a provisional document identity to the renderer.
    DocumentContextAssigned {
        document_context_id: [u8; 16],
        document_url: String,
    },

    /// Browser begins transferring the top-level document body.
    DocumentResponseStart {
        document_context_id: [u8; 16],
        content_type: String,
        total_bytes: u32,
    },

    /// One ordered chunk of the top-level document body.
    DocumentResponseChunk {
        document_context_id: [u8; 16],
        offset: u32,
        bytes: Vec<u8>,
    },

    /// Browser completes the top-level document transfer.
    DocumentResponseComplete {
        document_context_id: [u8; 16],
        total_bytes: u32,
    },

    /// Browser reports a top-level document transfer failure.
    DocumentResponseFailure {
        document_context_id: [u8; 16],
        error: ResourceErrorKind,
        message: String,
        limit: Option<u32>,
    },

    /// Renderer confirms that its provisional document is ready to commit.
    DocumentContextReadyToCommit {
        document_context_id: [u8; 16],
    },

    /// Browser confirms that the provisional document navigation committed.
    DocumentContextCommitted {
        document_context_id: [u8; 16],
    },

    /// Browser revokes a document identity after failure or replacement.
    DocumentContextRevoked {
        document_context_id: [u8; 16],
    },

    Shutdown,
    ShutdownAck,

    /// Renderer request. Origin is deliberately absent: the browser derives
    /// it from its own committed browsing-context state.
    ResourceRequest {
        /// Browser-issued identity of the document authorized to request the resource.
        document_context_id: [u8; 16],
        src: String,
        base_url: Option<String>,
        mode: ResourceFetchMode,
        credentials_mode: ResourceCredentialsMode,
        max_bytes: u32,
    },

    ResourceCancel {
        document_context_id: [u8; 16],
    },

    ResourceCancelled {
        document_context_id: [u8; 16],
    },

    ResourceResponseStart {
        content_type: String,
        final_url: Option<String>,
        cors_validated: bool,
        total_bytes: u32,
    },

    ResourceResponseChunk {
        offset: u32,
        bytes: Vec<u8>,
    },

    ResourceResponseComplete {
        total_bytes: u32,
    },

    ResourceFailure {
        error: ResourceErrorKind,
        message: String,
        limit: Option<u32>,
    },
}

fn validate_message(message: &IpcMessage) -> io::Result<()> {
    let invalid = |detail: &str| io::Error::new(io::ErrorKind::InvalidData, detail.to_owned());
    let valid_input_identity =
        |context_id: &[u8; 16]| message.request_id == 0 && context_id.iter().any(|byte| *byte != 0);
    let valid_input_position = |x: f64, y: f64| {
        x.is_finite()
            && y.is_finite()
            && x.abs() <= MAX_IPC_INPUT_COORDINATE
            && y.abs() <= MAX_IPC_INPUT_COORDINATE
    };
    let valid_input_buttons = |buttons: u16| buttons & !0x1f == 0;

    match &message.kind {
        IpcMessageKind::BrowserHtmlVideoAudioClock {
            document_context_id,
            media_time_micros,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "HTML video audio clock must use control ID zero and a nonzero context",
                ));
            }
            if *media_time_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS {
                return Err(invalid("HTML video audio clock exceeds media-time policy"));
            }
        }
        IpcMessageKind::BrowserViewportResize {
            document_context_id,
            width,
            height,
        } => {
            if message.request_id != 0 || document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid(
                    "viewport resize must use control ID zero and a nonzero context",
                ));
            }

            let pixel_count = (*width as usize).checked_mul(*height as usize);
            if *width == 0
                || *height == 0
                || *width > MAX_IPC_RENDERER_FRAME_DIMENSION
                || *height > MAX_IPC_RENDERER_FRAME_DIMENSION
                || pixel_count.is_none_or(|count| count > MAX_IPC_RENDERER_FRAME_PIXELS)
            {
                return Err(invalid(
                    "viewport dimensions are outside renderer frame policy",
                ));
            }
        }
        IpcMessageKind::BrowserPointerMove {
            document_context_id,
            client_x,
            client_y,
            buttons,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "pointer move must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y) {
                return Err(invalid("pointer coordinates are outside policy"));
            }
            if !valid_input_buttons(*buttons) {
                return Err(invalid("pointer buttons mask is outside policy"));
            }
        }
        IpcMessageKind::BrowserMouseButton {
            document_context_id,
            client_x,
            client_y,
            button,
            buttons,
            pressed,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "mouse button must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y) {
                return Err(invalid("mouse coordinates are outside policy"));
            }
            let button_mask = match *button {
                0 => 1,
                1 => 4,
                2 => 2,
                3 => 8,
                4 => 16,
                _ => return Err(invalid("mouse button is outside policy")),
            };
            if !valid_input_buttons(*buttons) {
                return Err(invalid("mouse buttons mask is outside policy"));
            }
            if (*buttons & button_mask != 0) != *pressed {
                return Err(invalid("mouse button state disagrees with buttons mask"));
            }
        }
        IpcMessageKind::BrowserMouseCancel {
            document_context_id,
            client_x,
            client_y,
            buttons,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "mouse cancellation must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y) {
                return Err(invalid("mouse cancellation coordinates are outside policy"));
            }
            if !valid_input_buttons(*buttons) {
                return Err(invalid("mouse cancellation buttons mask is outside policy"));
            }
            if *buttons & 1 != 0 {
                return Err(invalid(
                    "mouse cancellation must clear the primary button state",
                ));
            }
        }
        IpcMessageKind::BrowserTouchDragStart {
            document_context_id,
            client_x,
            client_y,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "touch drag start must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y) {
                return Err(invalid("touch drag start coordinates are outside policy"));
            }
        }
        IpcMessageKind::BrowserTouchDragEnd {
            document_context_id,
            client_x,
            client_y,
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "touch drag end must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y) {
                return Err(invalid("touch drag end coordinates are outside policy"));
            }
        }
        IpcMessageKind::BrowserWheel {
            document_context_id,
            client_x,
            client_y,
            delta_x,
            delta_y,
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "wheel input must use control ID zero and a nonzero context",
                ));
            }
            if !valid_input_position(*client_x, *client_y)
                || !delta_x.is_finite()
                || !delta_y.is_finite()
                || delta_x.abs() > MAX_IPC_INPUT_WHEEL_DELTA
                || delta_y.abs() > MAX_IPC_INPUT_WHEEL_DELTA
            {
                return Err(invalid("wheel coordinates or deltas are outside policy"));
            }
        }
        IpcMessageKind::BrowserKeyboardEvent {
            document_context_id,
            key,
            code,
            text,
            ..
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "keyboard input must use control ID zero and a nonzero context",
                ));
            }
            if key.is_empty()
                || key.len() > MAX_IPC_INPUT_KEY_BYTES
                || code.is_empty()
                || code.len() > MAX_IPC_INPUT_CODE_BYTES
                || text
                    .as_ref()
                    .is_some_and(|value| value.len() > MAX_IPC_INPUT_TEXT_BYTES)
            {
                return Err(invalid(
                    "keyboard key, code, or text length is outside policy",
                ));
            }
        }
        IpcMessageKind::BrowserTextInput {
            document_context_id,
            text,
        } => {
            if !valid_input_identity(document_context_id) {
                return Err(invalid(
                    "text input must use control ID zero and a nonzero context",
                ));
            }
            if text.is_empty() || text.len() > MAX_IPC_INPUT_TEXT_BYTES {
                return Err(invalid("committed text length is outside policy"));
            }
        }
        IpcMessageKind::RendererNavigationRequest {
            document_context_id,
            destination,
        } => {
            if message.request_id != 0 || document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid(
                    "renderer navigation must use control ID zero and a nonzero context",
                ));
            }
            if destination.is_empty()
                || destination.len() > MAX_IPC_RESOURCE_URL_BYTES
                || destination.bytes().any(|byte| byte.is_ascii_control())
            {
                return Err(invalid("renderer navigation destination is outside policy"));
            }
        }
        IpcMessageKind::RendererHtmlVideoPlayback {
            document_context_id,
            media_time_micros,
            ..
        } => {
            if message.request_id != 0 || document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid(
                    "HTML video playback command requires control ID zero and a nonzero context",
                ));
            }
            if *media_time_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS {
                return Err(invalid(
                    "HTML video playback position exceeds media-time policy",
                ));
            }
        }
        IpcMessageKind::RendererHtmlVideoAudioStatus {
            document_context_id,
            media_time_micros,
            ..
        } => {
            if message.request_id != 0 || document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid(
                    "HTML video audio status requires control ID zero and a nonzero context",
                ));
            }
            if *media_time_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS {
                return Err(invalid(
                    "HTML video audio status position exceeds media-time policy",
                ));
            }
        }
        IpcMessageKind::RendererHtmlVideoPcmFrameStart {
            document_context_id,
            frame_id,
            sample_rate,
            channels,
            timestamp_micros,
            sample_count,
            byte_len,
            ..
        } => {
            if message.request_id != 0 || document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid(
                    "HTML video PCM frame requires control ID zero and a nonzero context",
                ));
            }
            if *frame_id == 0 {
                return Err(invalid("HTML video PCM frame ID must not be zero"));
            }
            if !(MIN_IPC_HTML_VIDEO_PCM_SAMPLE_RATE..=MAX_IPC_HTML_VIDEO_PCM_SAMPLE_RATE)
                .contains(sample_rate)
            {
                return Err(invalid("HTML video PCM sample rate is outside policy"));
            }
            if *channels == 0 || *channels > MAX_IPC_HTML_VIDEO_PCM_CHANNELS {
                return Err(invalid("HTML video PCM channel count is outside policy"));
            }
            if *timestamp_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS {
                return Err(invalid(
                    "HTML video PCM timestamp exceeds media-time policy",
                ));
            }

            let sample_count = *sample_count as usize;
            let channels = usize::from(*channels);
            if sample_count == 0
                || sample_count > MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES
                || sample_count % channels != 0
                || sample_count / channels > 5_760
            {
                return Err(invalid("HTML video PCM sample count is outside policy"));
            }

            let expected_bytes = sample_count
                .checked_mul(std::mem::size_of::<f32>())
                .ok_or_else(|| invalid("HTML video PCM byte count overflow"))?;
            if expected_bytes > MAX_IPC_HTML_VIDEO_PCM_FRAME_BYTES
                || *byte_len as usize != expected_bytes
            {
                return Err(invalid(
                    "HTML video PCM byte length does not match its sample count",
                ));
            }
        }
        IpcMessageKind::RendererFrameStart {
            document_context_id,
            frame_id,
            width,
            height,
            pixel_format,
            byte_len,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "renderer frame header must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("renderer frame context ID must not be zero"));
            }
            if *frame_id == 0 {
                return Err(invalid("renderer frame ID must not be zero"));
            }
            if *width == 0
                || *height == 0
                || *width > MAX_IPC_RENDERER_FRAME_DIMENSION
                || *height > MAX_IPC_RENDERER_FRAME_DIMENSION
            {
                return Err(invalid("renderer frame dimensions are outside policy"));
            }
            let pixel_count = (*width as usize)
                .checked_mul(*height as usize)
                .ok_or_else(|| invalid("renderer frame pixel count overflow"))?;
            if pixel_count > MAX_IPC_RENDERER_FRAME_PIXELS {
                return Err(invalid("renderer frame exceeds pixel limit"));
            }
            let bytes_per_pixel = match pixel_format {
                RendererPixelFormat::Bgrx8 => 4usize,
            };
            let expected_bytes = pixel_count
                .checked_mul(bytes_per_pixel)
                .ok_or_else(|| invalid("renderer frame byte count overflow"))?;
            if expected_bytes > MAX_IPC_RENDERER_FRAME_BYTES || *byte_len as usize != expected_bytes
            {
                return Err(invalid(
                    "renderer frame byte length does not match its dimensions",
                ));
            }
        }
        IpcMessageKind::ResourceRequest {
            document_context_id,
            src,
            base_url,
            max_bytes,
            ..
        } => {
            if message.request_id == 0 {
                return Err(invalid("resource request ID must not be zero"));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document context ID must not be zero"));
            }
            if src.is_empty() || src.len() > MAX_IPC_RESOURCE_URL_BYTES {
                return Err(invalid("invalid resource source length"));
            }
            if base_url
                .as_ref()
                .is_some_and(|value| value.len() > MAX_IPC_RESOURCE_URL_BYTES)
            {
                return Err(invalid("resource base URL is too long"));
            }
            if *max_bytes == 0 || *max_bytes as usize > MAX_IPC_RESOURCE_BODY_BYTES {
                return Err(invalid("resource byte limit is outside policy"));
            }
        }
        IpcMessageKind::ResourceCancel {
            document_context_id,
        }
        | IpcMessageKind::ResourceCancelled {
            document_context_id,
        } => {
            if message.request_id == 0 {
                return Err(invalid("resource cancellation ID must not be zero"));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("cancellation document context ID must not be zero"));
            }
        }
        IpcMessageKind::ResourceResponseStart {
            content_type,
            final_url,
            total_bytes,
            ..
        } => {
            if message.request_id == 0 {
                return Err(invalid("resource response ID must not be zero"));
            }
            if content_type.len() > MAX_IPC_RESOURCE_CONTENT_TYPE_BYTES {
                return Err(invalid("resource Content-Type is too long"));
            }
            if final_url
                .as_ref()
                .is_some_and(|value| value.len() > MAX_IPC_RESOURCE_URL_BYTES)
            {
                return Err(invalid("resource final URL is too long"));
            }
            if *total_bytes as usize > MAX_IPC_RESOURCE_BODY_BYTES {
                return Err(invalid("resource response exceeds body limit"));
            }
        }
        IpcMessageKind::ResourceResponseChunk { offset, bytes } => {
            if message.request_id == 0 {
                return Err(invalid("resource chunk ID must not be zero"));
            }
            if bytes.is_empty() || bytes.len() > MAX_IPC_RESOURCE_CHUNK_BYTES {
                return Err(invalid("resource chunk size is outside policy"));
            }
            let end = (*offset as usize)
                .checked_add(bytes.len())
                .ok_or_else(|| invalid("resource chunk offset overflow"))?;
            if end > MAX_IPC_RESOURCE_BODY_BYTES {
                return Err(invalid("resource chunk exceeds body limit"));
            }
        }
        IpcMessageKind::ResourceResponseComplete { total_bytes } => {
            if message.request_id == 0 {
                return Err(invalid("resource completion ID must not be zero"));
            }
            if *total_bytes as usize > MAX_IPC_RESOURCE_BODY_BYTES {
                return Err(invalid("completed resource exceeds body limit"));
            }
        }
        IpcMessageKind::ResourceFailure {
            message: detail,
            limit,
            ..
        } => {
            if message.request_id == 0 {
                return Err(invalid("resource failure ID must not be zero"));
            }
            if detail.len() > MAX_IPC_RESOURCE_ERROR_BYTES {
                return Err(invalid("resource error detail is too long"));
            }
            if limit.is_some_and(|value| value as usize > MAX_IPC_RESOURCE_BODY_BYTES) {
                return Err(invalid("resource error limit exceeds policy"));
            }
        }
        IpcMessageKind::DocumentResponseStart {
            document_context_id,
            content_type,
            total_bytes,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "document response start must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document response context ID must not be zero"));
            }
            if content_type.len() > MAX_IPC_RESOURCE_CONTENT_TYPE_BYTES {
                return Err(invalid("document Content-Type is too long"));
            }
            if *total_bytes as usize > MAX_IPC_DOCUMENT_BODY_BYTES {
                return Err(invalid("document response exceeds body limit"));
            }
        }
        IpcMessageKind::DocumentResponseChunk {
            document_context_id,
            offset,
            bytes,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "document response chunk must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document chunk context ID must not be zero"));
            }
            if bytes.is_empty() || bytes.len() > MAX_IPC_RESOURCE_CHUNK_BYTES {
                return Err(invalid("document chunk size is outside policy"));
            }
            let end = (*offset as usize)
                .checked_add(bytes.len())
                .ok_or_else(|| invalid("document chunk offset overflow"))?;
            if end > MAX_IPC_DOCUMENT_BODY_BYTES {
                return Err(invalid("document chunk exceeds body limit"));
            }
        }
        IpcMessageKind::DocumentResponseComplete {
            document_context_id,
            total_bytes,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "document completion must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document completion context ID must not be zero"));
            }
            if *total_bytes as usize > MAX_IPC_DOCUMENT_BODY_BYTES {
                return Err(invalid("completed document exceeds body limit"));
            }
        }
        IpcMessageKind::DocumentResponseFailure {
            document_context_id,
            message: detail,
            limit,
            ..
        } => {
            if message.request_id != 0 {
                return Err(invalid("document failure must use control request ID zero"));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document failure context ID must not be zero"));
            }
            if detail.len() > MAX_IPC_RESOURCE_ERROR_BYTES {
                return Err(invalid("document error detail is too long"));
            }
            if limit.is_some_and(|value| value as usize > MAX_IPC_DOCUMENT_BODY_BYTES) {
                return Err(invalid("document error limit exceeds policy"));
            }
        }
        IpcMessageKind::DocumentContextAssigned {
            document_context_id,
            document_url,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "document assignment must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("assigned document context ID must not be zero"));
            }
            if document_url.is_empty() || document_url.len() > MAX_IPC_RESOURCE_URL_BYTES {
                return Err(invalid("assigned document URL length is outside policy"));
            }
        }
        IpcMessageKind::DocumentContextReadyToCommit {
            document_context_id,
        }
        | IpcMessageKind::DocumentContextCommitted {
            document_context_id,
        }
        | IpcMessageKind::DocumentContextRevoked {
            document_context_id,
        } => {
            if message.request_id != 0 {
                return Err(invalid(
                    "document lifecycle message must use control request ID zero",
                ));
            }
            if document_context_id.iter().all(|byte| *byte == 0) {
                return Err(invalid("document lifecycle context ID must not be zero"));
            }
        }
        _ => {}
    }

    Ok(())
}

/// Maximum temporary buffer used by binary frame transfers.
const RENDERER_FRAME_IO_CHUNK_BYTES: usize = 64 * 1024;

/// A fully received renderer frame using the renderer's packed 0x00RRGGBB pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssembledRendererFrame {
    pub frame_id: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

/// Write one length-prefixed JSON message.
pub fn write_message<W: Write>(writer: &mut W, message: &IpcMessage) -> io::Result<()> {
    if message.protocol_version != IPC_PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported IPC protocol version",
        ));
    }

    validate_message(message)?;

    let payload = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    if payload.is_empty() || payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC message exceeds the permitted frame size",
        ));
    }

    let length = u32::try_from(payload.len())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    writer.write_all(&length.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()
}

/// Read one bounded, length-prefixed JSON message.
pub fn read_message<R: Read>(reader: &mut R) -> io::Result<IpcMessage> {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix)?;

    let length = u32::from_le_bytes(prefix) as usize;

    if length == 0 || length > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid IPC frame size",
        ));
    }

    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload)?;

    let message: IpcMessage = serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    if message.protocol_version != IPC_PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported IPC protocol version",
        ));
    }

    validate_message(&message)?;
    Ok(message)
}

/// Write an isolated HTML video PCM header followed by interleaved f32 samples.
///
/// The caller must hold the transport writer lock for the entire call so that
/// no other IPC message can be interleaved with the raw sample payload.
#[allow(clippy::too_many_arguments)] // Parameters mirror the fixed PCM frame header.
pub fn write_renderer_audio_frame<W: Write>(
    writer: &mut W,
    document_context_id: [u8; 16],
    node_index: u32,
    frame_id: u64,
    sample_rate: u32,
    channels: u8,
    timestamp_micros: u64,
    samples: &[f32],
) -> io::Result<()> {
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTML video PCM samples must be finite",
        ));
    }

    let sample_count = u32::try_from(samples.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "HTML video PCM sample count overflow",
        )
    })?;
    let byte_len = samples
        .len()
        .checked_mul(std::mem::size_of::<f32>())
        .and_then(|length| u32::try_from(length).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTML video PCM byte count overflow",
            )
        })?;

    let header = IpcMessage {
        protocol_version: IPC_PROTOCOL_VERSION,
        request_id: 0,
        kind: IpcMessageKind::RendererHtmlVideoPcmFrameStart {
            document_context_id,
            node_index,
            frame_id,
            sample_rate,
            channels,
            timestamp_micros,
            sample_count,
            byte_len,
        },
    };

    header
        .validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;

    write_message(writer, &header)?;

    const SAMPLES_PER_CHUNK: usize = 2_048;
    let mut buffer = [0_u8; SAMPLES_PER_CHUNK * std::mem::size_of::<f32>()];

    for chunk in samples.chunks(SAMPLES_PER_CHUNK) {
        let chunk_bytes = std::mem::size_of_val(chunk);
        for (index, sample) in chunk.iter().enumerate() {
            let offset = index * std::mem::size_of::<f32>();
            buffer[offset..offset + 4].copy_from_slice(&sample.to_le_bytes());
        }
        writer.write_all(&buffer[..chunk_bytes])?;
    }

    writer.flush()
}

/// Read and validate the raw PCM payload following a decoded PCM frame header.
///
/// The document context and all dimensions are checked before allocating the
/// sample buffer. Non-finite values are rejected before reaching audio output.
pub fn read_renderer_audio_frame_payload<R: Read>(
    reader: &mut R,
    header: IpcMessage,
    expected_context_id: [u8; 16],
) -> io::Result<AssembledRendererAudioFrame> {
    header.validate()?;

    let (
        document_context_id,
        node_index,
        frame_id,
        sample_rate,
        channels,
        timestamp_micros,
        sample_count,
    ) = match header.kind {
        IpcMessageKind::RendererHtmlVideoPcmFrameStart {
            document_context_id,
            node_index,
            frame_id,
            sample_rate,
            channels,
            timestamp_micros,
            sample_count,
            ..
        } if header.request_id == 0 => (
            document_context_id,
            node_index,
            frame_id,
            sample_rate,
            channels,
            timestamp_micros,
            sample_count,
        ),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected an isolated HTML video PCM frame header",
            ));
        }
    };

    if document_context_id != expected_context_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTML video PCM frame document context mismatch",
        ));
    }

    let sample_count = sample_count as usize;
    let mut samples = Vec::new();
    samples.try_reserve_exact(sample_count).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("could not allocate bounded HTML video PCM buffer: {error}"),
        )
    })?;

    const SAMPLES_PER_CHUNK: usize = 2_048;
    let mut buffer = [0_u8; SAMPLES_PER_CHUNK * std::mem::size_of::<f32>()];
    let mut remaining = sample_count;

    while remaining > 0 {
        let chunk_samples = remaining.min(SAMPLES_PER_CHUNK);
        let chunk_bytes = chunk_samples * std::mem::size_of::<f32>();
        reader.read_exact(&mut buffer[..chunk_bytes])?;

        for bytes in buffer[..chunk_bytes].chunks_exact(4) {
            let sample_bytes: [u8; 4] = bytes.try_into().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid PCM sample width")
            })?;
            let sample = f32::from_le_bytes(sample_bytes);
            if !sample.is_finite() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTML video PCM payload contains a non-finite sample",
                ));
            }
            samples.push(sample);
        }

        remaining -= chunk_samples;
    }

    Ok(AssembledRendererAudioFrame {
        node_index,
        frame_id,
        sample_rate,
        channels,
        timestamp_micros,
        samples,
    })
}

/// Write a renderer frame header followed by its raw BGRX8 pixel payload.
///
/// The caller must hold the transport writer lock for the entire call so that
/// resource or lifecycle messages cannot be interleaved with the pixel bytes.
pub fn write_renderer_frame<W: Write>(
    writer: &mut W,
    document_context_id: [u8; 16],
    frame_id: u64,
    width: u32,
    height: u32,
    pixels: &[u32],
) -> io::Result<()> {
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame pixel count overflow"))?;

    if pixels.len() != pixel_count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "renderer frame pixel count does not match its dimensions",
        ));
    }

    let byte_len = pixel_count
        .checked_mul(4)
        .and_then(|length| u32::try_from(length).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "renderer frame byte count overflow",
            )
        })?;

    let header = IpcMessage {
        protocol_version: IPC_PROTOCOL_VERSION,
        request_id: 0,
        kind: IpcMessageKind::RendererFrameStart {
            document_context_id,
            frame_id,
            width,
            height,
            pixel_format: RendererPixelFormat::Bgrx8,
            byte_len,
        },
    };

    header
        .validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;

    write_message(writer, &header)?;

    let pixels_per_chunk = RENDERER_FRAME_IO_CHUNK_BYTES / 4;
    let mut buffer = [0u8; RENDERER_FRAME_IO_CHUNK_BYTES];

    for pixel_chunk in pixels.chunks(pixels_per_chunk) {
        let chunk_bytes = pixel_chunk.len() * 4;

        for (index, pixel) in pixel_chunk.iter().enumerate() {
            let offset = index * 4;
            buffer[offset..offset + 4].copy_from_slice(&pixel.to_le_bytes());
        }

        writer.write_all(&buffer[..chunk_bytes])?;
    }

    writer.flush()
}

/// Read the raw pixel payload following a previously decoded frame header.
///
/// `header` must be the next message read from this stream. The function
/// validates its context and dimensions before allocating the pixel buffer.
pub fn read_renderer_frame_payload<R: Read>(
    reader: &mut R,
    header: IpcMessage,
    expected_context_id: [u8; 16],
) -> io::Result<AssembledRendererFrame> {
    header.validate()?;

    let (document_context_id, frame_id, width, height, pixel_format, byte_len) = match header.kind {
        IpcMessageKind::RendererFrameStart {
            document_context_id,
            frame_id,
            width,
            height,
            pixel_format,
            byte_len,
        } if header.request_id == 0 => (
            document_context_id,
            frame_id,
            width,
            height,
            pixel_format,
            byte_len,
        ),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a renderer frame header",
            ));
        }
    };

    if document_context_id != expected_context_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer frame document context mismatch",
        ));
    }

    if pixel_format != RendererPixelFormat::Bgrx8 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported renderer frame pixel format",
        ));
    }

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "renderer frame pixel count overflow",
            )
        })?;

    let expected_bytes = pixel_count.checked_mul(4).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer frame byte count overflow",
        )
    })?;

    if byte_len as usize != expected_bytes || expected_bytes > MAX_IPC_RENDERER_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer frame payload length does not match its dimensions",
        ));
    }

    let mut pixels = vec![0u32; pixel_count];
    let pixels_per_chunk = RENDERER_FRAME_IO_CHUNK_BYTES / 4;
    let mut buffer = [0u8; RENDERER_FRAME_IO_CHUNK_BYTES];

    for pixel_chunk in pixels.chunks_mut(pixels_per_chunk) {
        let chunk_bytes = pixel_chunk.len() * 4;
        reader.read_exact(&mut buffer[..chunk_bytes])?;

        for (pixel, bytes) in pixel_chunk
            .iter_mut()
            .zip(buffer[..chunk_bytes].chunks_exact(4))
        {
            *pixel = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
    }

    Ok(AssembledRendererFrame {
        frame_id,
        width,
        height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn hello() -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 7,
            kind: IpcMessageKind::RendererHello {
                process_id: std::process::id(),
            },
        }
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn document_context_lifecycle_messages_round_trip() {
        let messages = [
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id: [0x11; 16],
                    document_url: "https://example.test/page".to_owned(),
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextReadyToCommit {
                    document_context_id: [0x22; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextCommitted {
                    document_context_id: [0x23; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextRevoked {
                    document_context_id: [0x33; 16],
                },
            },
        ];

        for original in messages {
            let mut bytes = Vec::new();
            write_message(&mut bytes, &original).unwrap();

            let decoded = read_message(&mut Cursor::new(bytes)).unwrap();
            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn rejects_invalid_document_context_lifecycle_messages() {
        let messages = [
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id: [0; 16],
                    document_url: "https://example.test/".to_owned(),
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextReadyToCommit {
                    document_context_id: [0; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextCommitted {
                    document_context_id: [0; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextRevoked {
                    document_context_id: [0; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id: [1; 16],
                    document_url: "https://example.test/".to_owned(),
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::DocumentContextCommitted {
                    document_context_id: [1; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::DocumentContextRevoked {
                    document_context_id: [1; 16],
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id: [1; 16],
                    document_url: String::new(),
                },
            },
            IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id: [1; 16],
                    document_url: "x".repeat(MAX_IPC_RESOURCE_URL_BYTES + 1),
                },
            },
        ];

        for message in messages {
            assert!(
                message.validate().is_err(),
                "invalid document lifecycle message was accepted: {message:?}"
            );
        }
    }

    #[test]
    fn message_round_trips() {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &hello()).unwrap();
        assert_eq!(read_message(&mut Cursor::new(bytes)).unwrap(), hello());
    }

    #[test]
    fn rejects_unsupported_protocol_version() {
        let bytes = framed(br#"{"protocol_version":99,"request_id":1,"kind":"renderer_hello"}"#);
        assert_eq!(
            read_message(&mut Cursor::new(bytes)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_unknown_fields() {
        let bytes = framed(
            br#"{"protocol_version":1,"request_id":1,"kind":"renderer_hello","extra":true}"#,
        );
        assert_eq!(
            read_message(&mut Cursor::new(bytes)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_unknown_fields_inside_message_variants() {
        let bytes = framed(
            br#"{"protocol_version":1,"request_id":1,"kind":{"renderer_hello":{"process_id":7,"extra":true}}}"#,
        );

        assert_eq!(
            read_message(&mut Cursor::new(bytes)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_unsupported_protocol_version_on_write() {
        let mut message = hello();
        message.protocol_version = 99;

        let mut bytes = Vec::new();
        let error = write_message(&mut bytes, &message).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(bytes.is_empty());
    }

    #[test]
    fn rejects_unknown_message_types() {
        let bytes = framed(br#"{"protocol_version":1,"request_id":1,"kind":"run_arbitrary_code"}"#);
        assert_eq!(
            read_message(&mut Cursor::new(bytes)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_zero_length_frames() {
        assert_eq!(
            read_message(&mut Cursor::new(0u32.to_le_bytes().to_vec()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_oversized_frames_before_reading_payload() {
        let bytes = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_le_bytes();
        assert_eq!(
            read_message(&mut Cursor::new(bytes.to_vec()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_truncated_frame_header() {
        assert_eq!(
            read_message(&mut Cursor::new(vec![1, 0]))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn rejects_truncated_frame_payload() {
        let bytes = vec![5, 0, 0, 0, b'{'];
        assert_eq!(
            read_message(&mut Cursor::new(bytes)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

#[cfg(test)]
mod resource_protocol_tests {
    use super::*;
    use std::io::Cursor;

    fn message(request_id: u64, kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind,
        }
    }

    fn valid_request() -> IpcMessage {
        message(
            7,
            IpcMessageKind::ResourceRequest {
                document_context_id: [1; 16],
                src: "https://cdn.example.test/app.js".to_owned(),
                base_url: Some("https://example.test/".to_owned()),
                mode: ResourceFetchMode::Cors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: MAX_IPC_RESOURCE_BODY_BYTES as u32,
            },
        )
    }

    #[test]
    fn resource_request_round_trips_with_fetch_options() {
        let request = valid_request();
        let mut bytes = Vec::new();

        write_message(&mut bytes, &request).unwrap();

        assert_eq!(read_message(&mut Cursor::new(bytes)).unwrap(), request);
    }

    #[test]
    fn resource_cancel_and_acknowledgement_round_trip_with_context() {
        for kind in [
            IpcMessageKind::ResourceCancel {
                document_context_id: [7; 16],
            },
            IpcMessageKind::ResourceCancelled {
                document_context_id: [7; 16],
            },
        ] {
            let original = message(42, kind);
            let mut bytes = Vec::new();

            write_message(&mut bytes, &original).unwrap();

            assert_eq!(read_message(&mut Cursor::new(bytes)).unwrap(), original);
        }
    }

    #[test]
    fn rejects_zero_document_context_on_cancel_messages() {
        for kind in [
            IpcMessageKind::ResourceCancel {
                document_context_id: [0; 16],
            },
            IpcMessageKind::ResourceCancelled {
                document_context_id: [0; 16],
            },
        ] {
            let error = write_message(&mut Vec::new(), &message(42, kind)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn resource_response_preserves_cors_metadata() {
        let response = message(
            12,
            IpcMessageKind::ResourceResponseStart {
                content_type: "text/javascript; charset=utf-8".to_owned(),
                final_url: Some("https://cdn.example.test/app.js".to_owned()),
                cors_validated: true,
                total_bytes: 4096,
            },
        );

        let mut bytes = Vec::new();
        write_message(&mut bytes, &response).unwrap();

        assert_eq!(read_message(&mut Cursor::new(bytes)).unwrap(), response);
    }

    #[test]
    fn maximum_resource_chunk_is_accepted() {
        let chunk = message(
            9,
            IpcMessageKind::ResourceResponseChunk {
                offset: 0,
                bytes: vec![0x5a; MAX_IPC_RESOURCE_CHUNK_BYTES],
            },
        );

        let mut bytes = Vec::new();
        write_message(&mut bytes, &chunk).unwrap();

        assert_eq!(read_message(&mut Cursor::new(bytes)).unwrap(), chunk);
    }

    #[test]
    fn rejects_zero_resource_request_id() {
        let mut bytes = Vec::new();

        let error = write_message(&mut bytes, &message(0, valid_request().kind)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_zero_document_context_id() {
        let mut request = valid_request();

        if let IpcMessageKind::ResourceRequest {
            document_context_id,
            ..
        } = &mut request.kind
        {
            *document_context_id = [0; 16];
        }

        let error = write_message(&mut Vec::new(), &request).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_resource_request_over_body_limit() {
        let mut request = valid_request();

        if let IpcMessageKind::ResourceRequest { max_bytes, .. } = &mut request.kind {
            *max_bytes = (MAX_IPC_RESOURCE_BODY_BYTES as u32) + 1;
        }

        let error = write_message(&mut Vec::new(), &request).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_resource_chunk_over_chunk_limit() {
        let chunk = message(
            3,
            IpcMessageKind::ResourceResponseChunk {
                offset: 0,
                bytes: vec![0; MAX_IPC_RESOURCE_CHUNK_BYTES + 1],
            },
        );

        let error = write_message(&mut Vec::new(), &chunk).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_resource_chunk_past_body_limit() {
        let chunk = message(
            3,
            IpcMessageKind::ResourceResponseChunk {
                offset: (MAX_IPC_RESOURCE_BODY_BYTES - 1) as u32,
                bytes: vec![1, 2],
            },
        );

        let error = write_message(&mut Vec::new(), &chunk).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_resource_messages_with_zero_id_on_read() {
        let invalid = message(
            0,
            IpcMessageKind::ResourceCancel {
                document_context_id: [1; 16],
            },
        );
        let payload = serde_json::to_vec(&invalid).unwrap();

        let mut framed = Vec::new();
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(&payload);

        let error = read_message(&mut Cursor::new(framed)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}

/// A completely assembled resource response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssembledResourceResponse {
    pub content_type: String,
    pub final_url: Option<String>,
    pub cors_validated: bool,
    pub body: Vec<u8>,
}

/// A resource failure received from the browser process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResourceFailure {
    pub error: ResourceErrorKind,
    pub message: String,
    pub limit: Option<u32>,
}

/// Result of accepting one resource-transfer message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ResourceTransferUpdate {
    Pending,
    Complete(AssembledResourceResponse),
    Failed(ResourceFailure),
}

/// A completely assembled top-level document response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AssembledDocumentResponse {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Result of accepting one document-transfer message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DocumentTransferUpdate {
    Pending,
    Complete(AssembledDocumentResponse),
    Failed(ResourceFailure),
}

#[derive(Debug)]
enum DocumentAssemblyState {
    AwaitingStart,
    Receiving {
        content_type: String,
        total_bytes: usize,
        body: Vec<u8>,
    },
    Finished,
}

#[derive(Debug)]
enum ResourceAssemblyState {
    AwaitingStart,
    Receiving {
        content_type: String,
        final_url: Option<String>,
        cors_validated: bool,
        total_bytes: usize,
        body: Vec<u8>,
    },
    Finished,
}

/// Stateful, bounded receiver for one resource response.
#[derive(Debug)]
pub struct ResourceResponseAssembler {
    request_id: u64,
    max_bytes: usize,
    state: ResourceAssemblyState,
}

impl ResourceResponseAssembler {
    pub fn new(request_id: u64, max_bytes: usize) -> io::Result<Self> {
        if request_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource request ID must not be zero",
            ));
        }

        if max_bytes == 0 || max_bytes > MAX_IPC_RESOURCE_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource assembler limit is outside policy",
            ));
        }

        Ok(Self {
            request_id,
            max_bytes,
            state: ResourceAssemblyState::AwaitingStart,
        })
    }

    /// Accept one message belonging to this resource transfer.
    ///
    /// Invalid sequences permanently finish the assembler. Callers must
    /// discard it after receiving an error.
    pub fn push(&mut self, message: IpcMessage) -> io::Result<ResourceTransferUpdate> {
        let invalid = |detail: &str| io::Error::new(io::ErrorKind::InvalidData, detail.to_owned());

        if message.protocol_version != IPC_PROTOCOL_VERSION {
            self.state = ResourceAssemblyState::Finished;
            return Err(invalid("unsupported resource transfer protocol version"));
        }

        if message.request_id != self.request_id {
            self.state = ResourceAssemblyState::Finished;
            return Err(invalid("resource transfer request ID mismatch"));
        }

        if let Err(error) = validate_message(&message) {
            self.state = ResourceAssemblyState::Finished;
            return Err(error);
        }

        if let IpcMessageKind::ResourceResponseStart { total_bytes, .. } = &message.kind {
            if *total_bytes as usize > self.max_bytes {
                self.state = ResourceAssemblyState::Finished;
                return Err(invalid(
                    "resource response exceeds the requested byte limit",
                ));
            }
        }

        let state = std::mem::replace(&mut self.state, ResourceAssemblyState::Finished);

        match (state, message.kind) {
            (
                ResourceAssemblyState::AwaitingStart,
                IpcMessageKind::ResourceResponseStart {
                    content_type,
                    final_url,
                    cors_validated,
                    total_bytes,
                },
            ) => {
                let total_bytes = total_bytes as usize;

                self.state = ResourceAssemblyState::Receiving {
                    content_type,
                    final_url,
                    cors_validated,
                    total_bytes,
                    body: Vec::with_capacity(total_bytes),
                };

                Ok(ResourceTransferUpdate::Pending)
            }

            (
                ResourceAssemblyState::AwaitingStart,
                IpcMessageKind::ResourceFailure {
                    error,
                    message,
                    limit,
                },
            ) => Ok(ResourceTransferUpdate::Failed(ResourceFailure {
                error,
                message,
                limit,
            })),

            (
                ResourceAssemblyState::Receiving {
                    content_type,
                    final_url,
                    cors_validated,
                    total_bytes,
                    mut body,
                },
                IpcMessageKind::ResourceResponseChunk { offset, bytes },
            ) => {
                if offset as usize != body.len() {
                    return Err(invalid("resource chunks are out of sequence"));
                }

                let end = body
                    .len()
                    .checked_add(bytes.len())
                    .ok_or_else(|| invalid("resource body length overflow"))?;

                if end > total_bytes {
                    return Err(invalid("resource chunks exceed declared response length"));
                }

                body.extend_from_slice(&bytes);

                self.state = ResourceAssemblyState::Receiving {
                    content_type,
                    final_url,
                    cors_validated,
                    total_bytes,
                    body,
                };

                Ok(ResourceTransferUpdate::Pending)
            }

            (
                ResourceAssemblyState::Receiving {
                    content_type,
                    final_url,
                    cors_validated,
                    total_bytes,
                    body,
                },
                IpcMessageKind::ResourceResponseComplete {
                    total_bytes: completed_bytes,
                },
            ) => {
                if completed_bytes as usize != total_bytes || body.len() != total_bytes {
                    return Err(invalid(
                        "resource response completed with an incorrect body length",
                    ));
                }

                Ok(ResourceTransferUpdate::Complete(
                    AssembledResourceResponse {
                        content_type,
                        final_url,
                        cors_validated,
                        body,
                    },
                ))
            }

            _ => Err(invalid("invalid resource response message sequence")),
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, ResourceAssemblyState::Finished)
    }
}

/// Write one complete document response as a contiguous sequence of IPC
/// messages. The caller must not interleave another transfer on this writer.
pub fn write_document_response<W: Write>(
    writer: &mut W,
    document_context_id: [u8; 16],
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    if body.len() > MAX_IPC_DOCUMENT_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "document body exceeds IPC policy",
        ));
    }

    let total_bytes = u32::try_from(body.len()).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "document body length overflow")
    })?;

    write_message(
        writer,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentResponseStart {
                document_context_id,
                content_type: content_type.to_owned(),
                total_bytes,
            },
        },
    )?;

    for (offset, chunk) in (0..body.len())
        .step_by(MAX_IPC_RESOURCE_CHUNK_BYTES)
        .zip(body.chunks(MAX_IPC_RESOURCE_CHUNK_BYTES))
    {
        let offset = u32::try_from(offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "document chunk offset overflow",
            )
        })?;

        write_message(
            writer,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentResponseChunk {
                    document_context_id,
                    offset,
                    bytes: chunk.to_vec(),
                },
            },
        )?;
    }

    write_message(
        writer,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentResponseComplete {
                document_context_id,
                total_bytes,
            },
        },
    )
}

/// Stateful, context-bound receiver for one top-level document transfer.
#[derive(Debug)]
pub struct DocumentResponseAssembler {
    document_context_id: [u8; 16],
    state: DocumentAssemblyState,
}

impl DocumentResponseAssembler {
    /// Create an assembler for one browser-assigned document context.
    pub fn new(document_context_id: [u8; 16]) -> io::Result<Self> {
        if document_context_id.iter().all(|byte| *byte == 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "document context ID must not be zero",
            ));
        }

        Ok(Self {
            document_context_id,
            state: DocumentAssemblyState::AwaitingStart,
        })
    }

    /// Accept one message belonging to this document transfer.
    ///
    /// Invalid sequences permanently finish the assembler. Callers must
    /// discard it after receiving an error.
    pub fn push(&mut self, message: IpcMessage) -> io::Result<DocumentTransferUpdate> {
        let invalid = |detail: &str| io::Error::new(io::ErrorKind::InvalidData, detail.to_owned());

        if matches!(self.state, DocumentAssemblyState::Finished) {
            return Err(invalid("document transfer is already finished"));
        }

        if let Err(error) = message.validate() {
            self.state = DocumentAssemblyState::Finished;
            return Err(error);
        }

        let message_context_id = match &message.kind {
            IpcMessageKind::DocumentResponseStart {
                document_context_id,
                ..
            }
            | IpcMessageKind::DocumentResponseChunk {
                document_context_id,
                ..
            }
            | IpcMessageKind::DocumentResponseComplete {
                document_context_id,
                ..
            }
            | IpcMessageKind::DocumentResponseFailure {
                document_context_id,
                ..
            } => *document_context_id,
            _ => {
                self.state = DocumentAssemblyState::Finished;
                return Err(invalid("unexpected message in document transfer"));
            }
        };

        if message_context_id != self.document_context_id {
            self.state = DocumentAssemblyState::Finished;
            return Err(invalid("document transfer context ID mismatch"));
        }

        let state = std::mem::replace(&mut self.state, DocumentAssemblyState::Finished);

        match (state, message.kind) {
            (
                DocumentAssemblyState::AwaitingStart,
                IpcMessageKind::DocumentResponseStart {
                    content_type,
                    total_bytes,
                    ..
                },
            ) => {
                let total_bytes = total_bytes as usize;

                if total_bytes > MAX_IPC_DOCUMENT_BODY_BYTES {
                    return Err(invalid("document response exceeds body limit"));
                }

                self.state = DocumentAssemblyState::Receiving {
                    content_type,
                    total_bytes,
                    body: Vec::with_capacity(total_bytes),
                };

                Ok(DocumentTransferUpdate::Pending)
            }

            (
                DocumentAssemblyState::AwaitingStart,
                IpcMessageKind::DocumentResponseFailure {
                    error,
                    message,
                    limit,
                    ..
                },
            ) => Ok(DocumentTransferUpdate::Failed(ResourceFailure {
                error,
                message,
                limit,
            })),

            (
                DocumentAssemblyState::Receiving {
                    content_type,
                    total_bytes,
                    mut body,
                },
                IpcMessageKind::DocumentResponseChunk { offset, bytes, .. },
            ) => {
                if offset as usize != body.len() {
                    return Err(invalid("document chunks are out of sequence"));
                }

                let end = body
                    .len()
                    .checked_add(bytes.len())
                    .ok_or_else(|| invalid("document body length overflow"))?;

                if end > total_bytes {
                    return Err(invalid("document chunks exceed declared response length"));
                }

                body.extend_from_slice(&bytes);

                self.state = DocumentAssemblyState::Receiving {
                    content_type,
                    total_bytes,
                    body,
                };

                Ok(DocumentTransferUpdate::Pending)
            }

            (
                DocumentAssemblyState::Receiving {
                    content_type,
                    total_bytes,
                    body,
                },
                IpcMessageKind::DocumentResponseComplete {
                    total_bytes: completed_bytes,
                    ..
                },
            ) => {
                if completed_bytes as usize != total_bytes || body.len() != total_bytes {
                    return Err(invalid(
                        "document transfer completed with an incorrect body length",
                    ));
                }

                Ok(DocumentTransferUpdate::Complete(
                    AssembledDocumentResponse { content_type, body },
                ))
            }

            _ => Err(invalid("invalid document transfer message sequence")),
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state, DocumentAssemblyState::Finished)
    }
}

#[cfg(test)]
mod document_assembler_tests {
    use super::*;
    use std::io::Cursor;

    fn message(_context_id: [u8; 16], kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind,
        }
    }

    fn start(context_id: [u8; 16], total_bytes: u32) -> IpcMessage {
        message(
            context_id,
            IpcMessageKind::DocumentResponseStart {
                document_context_id: context_id,
                content_type: "text/html; charset=utf-8".to_owned(),
                total_bytes,
            },
        )
    }

    fn chunk(context_id: [u8; 16], offset: u32, bytes: &[u8]) -> IpcMessage {
        message(
            context_id,
            IpcMessageKind::DocumentResponseChunk {
                document_context_id: context_id,
                offset,
                bytes: bytes.to_vec(),
            },
        )
    }

    fn complete(context_id: [u8; 16], total_bytes: u32) -> IpcMessage {
        message(
            context_id,
            IpcMessageKind::DocumentResponseComplete {
                document_context_id: context_id,
                total_bytes,
            },
        )
    }

    #[test]
    fn assembles_document_chunks_and_preserves_metadata() {
        let context_id = [7; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        assert_eq!(
            assembler.push(start(context_id, 7)).unwrap(),
            DocumentTransferUpdate::Pending
        );
        assert_eq!(
            assembler.push(chunk(context_id, 0, b"<!ht")).unwrap(),
            DocumentTransferUpdate::Pending
        );
        assert_eq!(
            assembler.push(chunk(context_id, 4, b"ml>")).unwrap(),
            DocumentTransferUpdate::Pending
        );

        let result = assembler.push(complete(context_id, 7)).unwrap();

        assert_eq!(
            result,
            DocumentTransferUpdate::Complete(AssembledDocumentResponse {
                content_type: "text/html; charset=utf-8".to_owned(),
                body: b"<!html>".to_vec(),
            })
        );
        assert!(assembler.is_finished());
    }

    #[test]
    fn accepts_an_empty_document_transfer() {
        let context_id = [8; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        assembler.push(start(context_id, 0)).unwrap();

        assert_eq!(
            assembler.push(complete(context_id, 0)).unwrap(),
            DocumentTransferUpdate::Complete(AssembledDocumentResponse {
                content_type: "text/html; charset=utf-8".to_owned(),
                body: Vec::new(),
            })
        );
    }

    #[test]
    fn accepts_a_document_failure_before_transfer_start() {
        let context_id = [9; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        let failure = ResourceFailure {
            error: ResourceErrorKind::NotFound,
            message: "document not found".to_owned(),
            limit: None,
        };

        assert_eq!(
            assembler
                .push(message(
                    context_id,
                    IpcMessageKind::DocumentResponseFailure {
                        document_context_id: context_id,
                        error: failure.error,
                        message: failure.message.clone(),
                        limit: failure.limit,
                    },
                ))
                .unwrap(),
            DocumentTransferUpdate::Failed(failure)
        );
        assert!(assembler.is_finished());
    }

    #[test]
    fn rejects_zero_document_context_id() {
        assert_eq!(
            DocumentResponseAssembler::new([0; 16]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_a_message_from_another_document_context() {
        let context_id = [1; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        let error = assembler.push(start([2; 16], 0)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(assembler.is_finished());
    }

    #[test]
    fn rejects_chunks_before_response_start() {
        let context_id = [3; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        assert_eq!(
            assembler
                .push(chunk(context_id, 0, b"x"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(assembler.is_finished());
    }

    #[test]
    fn rejects_out_of_order_document_chunks() {
        let context_id = [4; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        assembler.push(start(context_id, 3)).unwrap();

        assert_eq!(
            assembler
                .push(chunk(context_id, 1, b"x"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert!(assembler.is_finished());
    }

    #[test]
    fn rejects_document_completion_before_all_bytes_arrive() {
        let context_id = [5; 16];
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        assembler.push(start(context_id, 3)).unwrap();
        assembler.push(chunk(context_id, 0, b"x")).unwrap();

        assert_eq!(
            assembler.push(complete(context_id, 3)).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(assembler.is_finished());
    }

    #[test]
    fn rejects_document_messages_exceeding_protocol_limits() {
        let context_id = [6; 16];

        let oversized_start = start(context_id, (MAX_IPC_DOCUMENT_BODY_BYTES + 1) as u32);
        assert_eq!(
            oversized_start.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let oversized_chunk = chunk(context_id, (MAX_IPC_DOCUMENT_BODY_BYTES - 1) as u32, b"xx");
        assert_eq!(
            oversized_chunk.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let oversized_error = message(
            context_id,
            IpcMessageKind::DocumentResponseFailure {
                document_context_id: context_id,
                error: ResourceErrorKind::TooLarge,
                message: "too large".to_owned(),
                limit: Some((MAX_IPC_DOCUMENT_BODY_BYTES + 1) as u32),
            },
        );
        assert_eq!(
            oversized_error.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn rejects_document_messages_with_nonzero_request_ids() {
        let context_id = [11; 16];
        let kinds = [
            IpcMessageKind::DocumentResponseStart {
                document_context_id: context_id,
                content_type: "text/html".to_owned(),
                total_bytes: 0,
            },
            IpcMessageKind::DocumentResponseChunk {
                document_context_id: context_id,
                offset: 0,
                bytes: vec![1],
            },
            IpcMessageKind::DocumentResponseComplete {
                document_context_id: context_id,
                total_bytes: 0,
            },
            IpcMessageKind::DocumentResponseFailure {
                document_context_id: context_id,
                error: ResourceErrorKind::Failed,
                message: "failed".to_owned(),
                limit: None,
            },
        ];

        for kind in kinds {
            let invalid = IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind,
            };

            assert_eq!(
                invalid.validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_zero_context_ids_in_document_transfer_messages() {
        let context_id = [0; 16];
        let kinds = [
            IpcMessageKind::DocumentResponseStart {
                document_context_id: context_id,
                content_type: "text/html".to_owned(),
                total_bytes: 0,
            },
            IpcMessageKind::DocumentResponseChunk {
                document_context_id: context_id,
                offset: 0,
                bytes: vec![1],
            },
            IpcMessageKind::DocumentResponseComplete {
                document_context_id: context_id,
                total_bytes: 0,
            },
            IpcMessageKind::DocumentResponseFailure {
                document_context_id: context_id,
                error: ResourceErrorKind::Failed,
                message: "failed".to_owned(),
                limit: None,
            },
        ];

        for kind in kinds {
            assert_eq!(
                message(context_id, kind).validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_oversized_document_metadata_and_empty_chunks() {
        let context_id = [12; 16];

        let oversized_content_type = message(
            context_id,
            IpcMessageKind::DocumentResponseStart {
                document_context_id: context_id,
                content_type: "x".repeat(MAX_IPC_RESOURCE_CONTENT_TYPE_BYTES + 1),
                total_bytes: 0,
            },
        );
        assert_eq!(
            oversized_content_type.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let oversized_error_detail = message(
            context_id,
            IpcMessageKind::DocumentResponseFailure {
                document_context_id: context_id,
                error: ResourceErrorKind::Failed,
                message: "x".repeat(MAX_IPC_RESOURCE_ERROR_BYTES + 1),
                limit: None,
            },
        );
        assert_eq!(
            oversized_error_detail.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let empty_chunk = chunk(context_id, 0, b"");
        assert_eq!(
            empty_chunk.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn writer_and_assembler_transfer_documents_larger_than_resource_limit() {
        let context_id = [13; 16];
        let body = vec![b'x'; MAX_IPC_RESOURCE_BODY_BYTES + 1];

        let mut wire = Vec::new();
        write_document_response(&mut wire, context_id, "text/html; charset=utf-8", &body).unwrap();

        let mut reader = Cursor::new(wire);
        let mut assembler = DocumentResponseAssembler::new(context_id).unwrap();

        let assembled = loop {
            let message = read_message(&mut reader).unwrap();

            match assembler.push(message).unwrap() {
                DocumentTransferUpdate::Pending => {}
                DocumentTransferUpdate::Complete(response) => break response,
                DocumentTransferUpdate::Failed(failure) => {
                    panic!("unexpected document transfer failure: {failure:?}");
                }
            }
        };

        assert_eq!(assembled.content_type, "text/html; charset=utf-8");
        assert_eq!(assembled.body, body);
        assert!(assembler.is_finished());
        assert_eq!(reader.position() as usize, reader.get_ref().len());
    }

    #[test]
    fn document_writer_rejects_oversized_documents_before_writing() {
        let mut wire = Vec::new();
        let body = vec![b'x'; MAX_IPC_DOCUMENT_BODY_BYTES + 1];

        let error = write_document_response(&mut wire, [14; 16], "text/html", &body).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    }

    #[test]
    fn document_transfer_messages_round_trip() {
        let context_id = [10; 16];
        let messages = [
            start(context_id, 3),
            chunk(context_id, 0, b"abc"),
            complete(context_id, 3),
            message(
                context_id,
                IpcMessageKind::DocumentResponseFailure {
                    document_context_id: context_id,
                    error: ResourceErrorKind::Failed,
                    message: "test failure".to_owned(),
                    limit: None,
                },
            ),
        ];

        for expected in messages {
            let mut bytes = Vec::new();
            write_message(&mut bytes, &expected).unwrap();

            let actual = read_message(&mut Cursor::new(bytes)).unwrap();
            assert_eq!(actual, expected);
        }
    }
}

#[cfg(test)]
mod resource_assembler_tests {
    use super::*;

    fn message(request_id: u64, kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind,
        }
    }

    fn start(request_id: u64, total_bytes: u32) -> IpcMessage {
        message(
            request_id,
            IpcMessageKind::ResourceResponseStart {
                content_type: "text/javascript".to_owned(),
                final_url: Some("https://cdn.example.test/app.js".to_owned()),
                cors_validated: true,
                total_bytes,
            },
        )
    }

    fn chunk(request_id: u64, offset: u32, bytes: &[u8]) -> IpcMessage {
        message(
            request_id,
            IpcMessageKind::ResourceResponseChunk {
                offset,
                bytes: bytes.to_vec(),
            },
        )
    }

    fn complete(request_id: u64, total_bytes: u32) -> IpcMessage {
        message(
            request_id,
            IpcMessageKind::ResourceResponseComplete { total_bytes },
        )
    }

    fn assembler(request_id: u64, max_bytes: usize) -> ResourceResponseAssembler {
        ResourceResponseAssembler::new(request_id, max_bytes).unwrap()
    }

    #[test]
    fn assembles_chunks_and_preserves_response_metadata() {
        let mut receiver = assembler(7, 5);

        assert_eq!(
            receiver.push(start(7, 5)).unwrap(),
            ResourceTransferUpdate::Pending
        );
        assert_eq!(
            receiver.push(chunk(7, 0, b"abc")).unwrap(),
            ResourceTransferUpdate::Pending
        );
        assert_eq!(
            receiver.push(chunk(7, 3, b"de")).unwrap(),
            ResourceTransferUpdate::Pending
        );

        let result = receiver.push(complete(7, 5)).unwrap();

        assert_eq!(
            result,
            ResourceTransferUpdate::Complete(AssembledResourceResponse {
                content_type: "text/javascript".to_owned(),
                final_url: Some("https://cdn.example.test/app.js".to_owned()),
                cors_validated: true,
                body: b"abcde".to_vec(),
            })
        );
        assert!(receiver.is_finished());
    }

    #[test]
    fn accepts_a_zero_byte_response() {
        let mut receiver = assembler(8, 16);

        receiver.push(start(8, 0)).unwrap();
        let result = receiver.push(complete(8, 0)).unwrap();

        assert_eq!(
            result,
            ResourceTransferUpdate::Complete(AssembledResourceResponse {
                content_type: "text/javascript".to_owned(),
                final_url: Some("https://cdn.example.test/app.js".to_owned()),
                cors_validated: true,
                body: Vec::new(),
            })
        );
        assert!(receiver.is_finished());
    }

    #[test]
    fn accepts_a_failure_before_response_start() {
        let mut receiver = assembler(9, 128);
        let failure = ResourceFailure {
            error: ResourceErrorKind::Blocked,
            message: "resource blocked by policy".to_owned(),
            limit: None,
        };

        let result = receiver
            .push(message(
                9,
                IpcMessageKind::ResourceFailure {
                    error: failure.error,
                    message: failure.message.clone(),
                    limit: failure.limit,
                },
            ))
            .unwrap();

        assert_eq!(result, ResourceTransferUpdate::Failed(failure));
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_a_chunk_before_response_start() {
        let mut receiver = assembler(10, 16);

        let error = receiver.push(chunk(10, 0, b"x")).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_a_second_response_start() {
        let mut receiver = assembler(11, 16);

        receiver.push(start(11, 2)).unwrap();
        let error = receiver.push(start(11, 2)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_gaps_and_overlapping_chunks() {
        for invalid_offset in [3, 1] {
            let mut receiver = assembler(12, 8);

            receiver.push(start(12, 4)).unwrap();
            receiver.push(chunk(12, 0, b"ab")).unwrap();

            let error = receiver.push(chunk(12, invalid_offset, b"c")).unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(receiver.is_finished());
        }
    }

    #[test]
    fn rejects_chunks_exceeding_declared_response_length() {
        let mut receiver = assembler(13, 8);

        receiver.push(start(13, 2)).unwrap();
        let error = receiver.push(chunk(13, 0, b"abc")).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_completion_before_all_bytes_arrive() {
        let mut receiver = assembler(14, 8);

        receiver.push(start(14, 2)).unwrap();
        receiver.push(chunk(14, 0, b"a")).unwrap();

        let error = receiver.push(complete(14, 2)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_request_id_and_protocol_version_mismatches() {
        let mut wrong_id = assembler(15, 8);
        let error = wrong_id.push(start(16, 1)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(wrong_id.is_finished());

        let mut wrong_version = assembler(17, 8);
        let mut invalid_message = start(17, 1);
        invalid_message.protocol_version += 1;

        let error = wrong_version.push(invalid_message).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(wrong_version.is_finished());
    }

    #[test]
    fn enforces_the_per_request_byte_limit() {
        let mut receiver = assembler(18, 2);

        let error = receiver.push(start(18, 3)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }

    #[test]
    fn rejects_invalid_assembler_limits() {
        assert_eq!(
            ResourceResponseAssembler::new(19, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            ResourceResponseAssembler::new(19, MAX_IPC_RESOURCE_BODY_BYTES + 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            ResourceResponseAssembler::new(0, 8).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn rejects_messages_after_transfer_completion() {
        let mut receiver = assembler(20, 1);

        receiver.push(start(20, 1)).unwrap();
        receiver.push(chunk(20, 0, b"x")).unwrap();
        receiver.push(complete(20, 1)).unwrap();

        let error = receiver.push(complete(20, 1)).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(receiver.is_finished());
    }
}

#[cfg(test)]
mod renderer_frame_protocol_tests {
    use super::*;
    use std::io::Cursor;

    fn frame_message(
        request_id: u64,
        context_id: [u8; 16],
        frame_id: u64,
        width: u32,
        height: u32,
        byte_len: u32,
    ) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::RendererFrameStart {
                document_context_id: context_id,
                frame_id,
                width,
                height,
                pixel_format: RendererPixelFormat::Bgrx8,
                byte_len,
            },
        }
    }

    #[test]
    fn renderer_frame_header_round_trips() {
        let original = frame_message(0, [0x51; 16], 1, 2, 2, 16);
        let mut wire = Vec::new();

        write_message(&mut wire, &original).unwrap();

        assert_eq!(read_message(&mut Cursor::new(wire)).unwrap(), original);
    }

    #[test]
    fn renderer_frame_accepts_exact_pixel_and_byte_limits() {
        let original = frame_message(
            0,
            [0x52; 16],
            1,
            4096,
            4096,
            MAX_IPC_RENDERER_FRAME_BYTES as u32,
        );

        original.validate().unwrap();
    }

    #[test]
    fn renderer_frame_rejects_invalid_control_identity() {
        for original in [
            frame_message(1, [0x51; 16], 1, 2, 2, 16),
            frame_message(0, [0; 16], 1, 2, 2, 16),
            frame_message(0, [0x51; 16], 0, 2, 2, 16),
        ] {
            assert_eq!(
                original.validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn renderer_frame_rejects_invalid_dimensions_and_pixel_count() {
        for (width, height, byte_len) in [
            (0, 2, 0),
            (2, 0, 0),
            (MAX_IPC_RENDERER_FRAME_DIMENSION + 1, 1, 4),
            (4096, 4097, 4096 * 4097 * 4),
        ] {
            let original = frame_message(0, [0x53; 16], 1, width, height, byte_len);

            assert_eq!(
                original.validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn renderer_frame_rejects_byte_length_mismatch() {
        let original = frame_message(0, [0x54; 16], 1, 2, 2, 15);

        assert_eq!(
            original.validate().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[cfg(test)]
mod renderer_frame_transfer_tests {
    use super::*;
    use std::io::Cursor;

    const CONTEXT: [u8; 16] = [0x61; 16];

    #[test]
    fn renderer_frame_binary_payload_round_trips_exact_pixels() {
        let expected = [
            0x00ff_0000,
            0x0000_ff00,
            0x0000_00ff,
            0x00ff_ffff,
            0x0012_3456,
            0x00ab_cdef,
        ];

        let mut wire = Vec::new();
        write_renderer_frame(&mut wire, CONTEXT, 9, 3, 2, &expected).unwrap();

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();
        let frame = read_renderer_frame_payload(&mut reader, header, CONTEXT).unwrap();

        assert_eq!(
            frame,
            AssembledRendererFrame {
                frame_id: 9,
                width: 3,
                height: 2,
                pixels: expected.to_vec(),
            }
        );
    }

    #[test]
    fn renderer_frame_writer_rejects_mismatched_pixel_count_without_writing() {
        let mut wire = Vec::new();

        let error = write_renderer_frame(&mut wire, CONTEXT, 1, 2, 2, &[0x0011_2233, 0x0044_5566])
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    }

    #[test]
    fn renderer_frame_reader_rejects_truncated_binary_payload() {
        let mut wire = Vec::new();

        write_message(
            &mut wire,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::RendererFrameStart {
                    document_context_id: CONTEXT,
                    frame_id: 2,
                    width: 2,
                    height: 2,
                    pixel_format: RendererPixelFormat::Bgrx8,
                    byte_len: 16,
                },
            },
        )
        .unwrap();

        wire.extend_from_slice(&[0x11; 7]);

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();

        let error = read_renderer_frame_payload(&mut reader, header, CONTEXT).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn renderer_frame_reader_rejects_wrong_document_context() {
        let pixels = [0x0011_2233u32, 0x0044_5566];
        let mut wire = Vec::new();

        write_renderer_frame(&mut wire, CONTEXT, 3, 2, 1, &pixels).unwrap();

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();

        let error = read_renderer_frame_payload(&mut reader, header, [0x62; 16]).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn renderer_frame_wire_payload_uses_little_endian_bgrx_bytes() {
        let mut wire = Vec::new();

        write_renderer_frame(&mut wire, CONTEXT, 4, 1, 1, &[0x0012_3456]).unwrap();

        let mut reader = Cursor::new(wire);
        let _header = read_message(&mut reader).unwrap();

        let mut pixel_bytes = [0u8; 4];
        reader.read_exact(&mut pixel_bytes).unwrap();

        assert_eq!(pixel_bytes, [0x56, 0x34, 0x12, 0x00]);
    }
}
#[cfg(test)]
mod browser_input_protocol_tests {
    use super::*;
    use std::io::Cursor;

    const CONTEXT: [u8; 16] = [0x42; 16];

    fn message(request_id: u64, kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind,
        }
    }

    fn sample_kinds(context_id: [u8; 16]) -> Vec<IpcMessageKind> {
        vec![
            IpcMessageKind::BrowserViewportResize {
                document_context_id: context_id,
                width: 1440,
                height: 816,
            },
            IpcMessageKind::BrowserPointerMove {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
                buttons: 1,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseButton {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
                button: 0,
                buttons: 1,
                pressed: true,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseCancel {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
                buttons: 0,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserTouchDragStart {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserTouchDragEnd {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
            },
            IpcMessageKind::BrowserWheel {
                document_context_id: context_id,
                client_x: 120.5,
                client_y: 240.25,
                delta_x: 0.0,
                delta_y: -48.0,
            },
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: context_id,
                key: "A".to_owned(),
                code: "KeyA".to_owned(),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: Some("A".to_owned()),
            },
            IpcMessageKind::BrowserTextInput {
                document_context_id: context_id,
                text: "Hello 世界".to_owned(),
            },
        ]
    }

    #[test]
    fn browser_viewport_resize_rejects_invalid_dimensions() {
        let invalid_dimensions = [
            (0, 100),
            (100, 0),
            (MAX_IPC_RENDERER_FRAME_DIMENSION + 1, 1),
            (1, MAX_IPC_RENDERER_FRAME_DIMENSION + 1),
            (4097, 4096),
        ];

        for (width, height) in invalid_dimensions {
            let resize = message(
                0,
                IpcMessageKind::BrowserViewportResize {
                    document_context_id: CONTEXT,
                    width,
                    height,
                },
            );
            assert!(resize.validate().is_err(), "accepted {width}x{height}");
        }

        let zero_context = message(
            0,
            IpcMessageKind::BrowserViewportResize {
                document_context_id: [0; 16],
                width: 800,
                height: 600,
            },
        );
        assert!(zero_context.validate().is_err());

        let nonzero_request = message(
            1,
            IpcMessageKind::BrowserViewportResize {
                document_context_id: CONTEXT,
                width: 800,
                height: 600,
            },
        );
        assert!(nonzero_request.validate().is_err());
    }

    #[test]
    fn browser_input_messages_round_trip() {
        for kind in sample_kinds(CONTEXT) {
            let original = message(0, kind);
            let mut bytes = Vec::new();

            write_message(&mut bytes, &original).unwrap();
            let decoded = read_message(&mut Cursor::new(bytes)).unwrap();

            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn browser_input_requires_zero_request_id_and_nonzero_context() {
        for kind in sample_kinds(CONTEXT) {
            assert!(message(0, kind.clone()).validate().is_ok());
            assert!(message(1, kind).validate().is_err());
        }

        for kind in sample_kinds([0; 16]) {
            assert!(message(0, kind).validate().is_err());
        }
    }

    #[test]
    fn browser_input_rejects_invalid_coordinates_and_wheel_deltas() {
        for coordinate in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_IPC_INPUT_COORDINATE + 1.0,
        ] {
            let pointer = message(
                0,
                IpcMessageKind::BrowserPointerMove {
                    document_context_id: CONTEXT,
                    client_x: coordinate,
                    client_y: 0.0,
                    buttons: 0,
                    modifiers: BrowserInputModifiers::default(),
                },
            );
            assert!(pointer.validate().is_err());

            let touch_start = message(
                0,
                IpcMessageKind::BrowserTouchDragStart {
                    document_context_id: CONTEXT,
                    client_x: coordinate,
                    client_y: 0.0,
                    modifiers: BrowserInputModifiers::default(),
                },
            );
            assert!(touch_start.validate().is_err());

            let touch_end = message(
                0,
                IpcMessageKind::BrowserTouchDragEnd {
                    document_context_id: CONTEXT,
                    client_x: 0.0,
                    client_y: coordinate,
                },
            );
            assert!(touch_end.validate().is_err());

            let wheel = message(
                0,
                IpcMessageKind::BrowserWheel {
                    document_context_id: CONTEXT,
                    client_x: 0.0,
                    client_y: 0.0,
                    delta_x: coordinate,
                    delta_y: 0.0,
                },
            );
            assert!(wheel.validate().is_err());
        }
    }

    #[test]
    fn browser_input_rejects_invalid_button_values_and_masks() {
        let invalid_masks = [
            IpcMessageKind::BrowserPointerMove {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                buttons: 0x20,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseButton {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                button: 0,
                buttons: 0x20,
                pressed: true,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseButton {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                button: 0,
                buttons: 0,
                pressed: true,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseButton {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                button: 0,
                buttons: 1,
                pressed: false,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseCancel {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                buttons: 1,
                modifiers: BrowserInputModifiers::default(),
            },
            IpcMessageKind::BrowserMouseCancel {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                buttons: 0x20,
                modifiers: BrowserInputModifiers::default(),
            },
        ];

        for kind in invalid_masks {
            assert!(message(0, kind).validate().is_err());
        }

        for button in [-1, 5] {
            let kind = IpcMessageKind::BrowserMouseButton {
                document_context_id: CONTEXT,
                client_x: 0.0,
                client_y: 0.0,
                button,
                buttons: 0,
                pressed: false,
                modifiers: BrowserInputModifiers::default(),
            };
            assert!(message(0, kind).validate().is_err());
        }
    }

    #[test]
    fn browser_input_rejects_invalid_keyboard_and_text_lengths() {
        let invalid_keyboard_messages = [
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: CONTEXT,
                key: String::new(),
                code: "KeyA".to_owned(),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: None,
            },
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: CONTEXT,
                key: "A".to_owned(),
                code: String::new(),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: None,
            },
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: CONTEXT,
                key: "A".repeat(MAX_IPC_INPUT_KEY_BYTES + 1),
                code: "KeyA".to_owned(),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: None,
            },
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: CONTEXT,
                key: "A".to_owned(),
                code: "K".repeat(MAX_IPC_INPUT_CODE_BYTES + 1),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: None,
            },
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: CONTEXT,
                key: "A".to_owned(),
                code: "KeyA".to_owned(),
                pressed: true,
                repeat: false,
                modifiers: BrowserInputModifiers::default(),
                text: Some("x".repeat(MAX_IPC_INPUT_TEXT_BYTES + 1)),
            },
        ];

        for kind in invalid_keyboard_messages {
            assert!(message(0, kind).validate().is_err());
        }

        for text in [String::new(), "x".repeat(MAX_IPC_INPUT_TEXT_BYTES + 1)] {
            let kind = IpcMessageKind::BrowserTextInput {
                document_context_id: CONTEXT,
                text,
            };
            assert!(message(0, kind).validate().is_err());
        }
    }
}

#[cfg(test)]
mod renderer_navigation_protocol_tests {
    use super::*;

    fn valid_message() -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererNavigationRequest {
                document_context_id: [7; 16],
                destination: "https://example.test/next".to_owned(),
            },
        }
    }

    #[test]
    fn navigation_message_round_trips() {
        let message = valid_message();
        message.validate().unwrap();

        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: IpcMessage = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded, message);
        decoded.validate().unwrap();
    }

    #[test]
    fn navigation_rejects_invalid_identity_and_destination() {
        let mut message = valid_message();
        message.request_id = 1;
        assert!(message.validate().is_err());

        let mut message = valid_message();
        message.kind = IpcMessageKind::RendererNavigationRequest {
            document_context_id: [0; 16],
            destination: "https://example.test/next".to_owned(),
        };
        assert!(message.validate().is_err());

        for destination in [
            String::new(),
            "https://example.test/\ninvalid".to_owned(),
            "x".repeat(MAX_IPC_RESOURCE_URL_BYTES + 1),
        ] {
            let mut message = valid_message();
            message.kind = IpcMessageKind::RendererNavigationRequest {
                document_context_id: [7; 16],
                destination,
            };
            assert!(message.validate().is_err());
        }
    }
}

#[cfg(test)]
mod renderer_audio_frame_protocol_tests {
    use super::*;
    use std::io::Cursor;

    const CONTEXT: [u8; 16] = [0x57; 16];

    fn pcm_header(
        context: [u8; 16],
        frame_id: u64,
        sample_rate: u32,
        channels: u8,
        timestamp_micros: u64,
        sample_count: u32,
        byte_len: u32,
    ) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererHtmlVideoPcmFrameStart {
                document_context_id: context,
                node_index: 12,
                frame_id,
                sample_rate,
                channels,
                timestamp_micros,
                sample_count,
                byte_len,
            },
        }
    }

    #[test]
    fn renderer_audio_frame_round_trips_interleaved_f32_samples() {
        let expected = vec![0.0_f32, 0.25, -0.5, 0.75, -1.0, 1.0];
        let mut wire = Vec::new();

        write_renderer_audio_frame(&mut wire, CONTEXT, 12, 9, 48_000, 2, 1_250_000, &expected)
            .unwrap();

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();
        let frame = read_renderer_audio_frame_payload(&mut reader, header, CONTEXT).unwrap();

        assert_eq!(
            frame,
            AssembledRendererAudioFrame {
                node_index: 12,
                frame_id: 9,
                sample_rate: 48_000,
                channels: 2,
                timestamp_micros: 1_250_000,
                samples: expected,
            }
        );
    }

    #[test]
    fn renderer_audio_frame_accepts_exact_sample_limit() {
        let sample_count = MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES;
        pcm_header(
            CONTEXT,
            1,
            48_000,
            8,
            0,
            sample_count as u32,
            (sample_count * 4) as u32,
        )
        .validate()
        .unwrap();
    }

    #[test]
    fn renderer_audio_frame_rejects_invalid_dimensions_and_lengths() {
        let invalid_messages = [
            pcm_header(CONTEXT, 0, 48_000, 2, 0, 2, 8),
            pcm_header(CONTEXT, 1, 7_999, 2, 0, 2, 8),
            pcm_header(CONTEXT, 1, 192_001, 2, 0, 2, 8),
            pcm_header(CONTEXT, 1, 48_000, 0, 0, 2, 8),
            pcm_header(CONTEXT, 1, 48_000, 9, 0, 9, 36),
            pcm_header(CONTEXT, 1, 48_000, 2, 0, 3, 12),
            pcm_header(CONTEXT, 1, 48_000, 2, 0, 2, 7),
            pcm_header(
                CONTEXT,
                1,
                48_000,
                2,
                MAX_IPC_HTML_VIDEO_TIME_MICROS + 1,
                2,
                8,
            ),
            pcm_header(
                CONTEXT,
                1,
                48_000,
                2,
                0,
                (MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES + 1) as u32,
                ((MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES + 1) * 4) as u32,
            ),
            pcm_header(CONTEXT, 1, 48_000, 1, 0, 5_761, 5_761 * 4),
        ];

        for message in invalid_messages {
            assert_eq!(
                message.validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn renderer_audio_frame_rejects_invalid_identity_and_empty_payload() {
        let mut nonzero_request_id = pcm_header(CONTEXT, 1, 48_000, 2, 0, 2, 8);
        nonzero_request_id.request_id = 1;

        let invalid_messages = [
            nonzero_request_id,
            pcm_header([0; 16], 1, 48_000, 2, 0, 2, 8),
            pcm_header(CONTEXT, 1, 48_000, 2, 0, 0, 0),
        ];

        for message in invalid_messages {
            assert_eq!(
                message.validate().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn renderer_audio_frame_accepts_inclusive_policy_boundaries() {
        for (sample_rate, timestamp_micros) in [
            (MIN_IPC_HTML_VIDEO_PCM_SAMPLE_RATE, 0),
            (
                MAX_IPC_HTML_VIDEO_PCM_SAMPLE_RATE,
                MAX_IPC_HTML_VIDEO_TIME_MICROS,
            ),
        ] {
            pcm_header(CONTEXT, 1, sample_rate, 1, timestamp_micros, 1, 4)
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn renderer_audio_frame_writer_rejects_non_finite_samples_without_writing() {
        for invalid_sample in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut wire = Vec::new();

            let error = write_renderer_audio_frame(
                &mut wire,
                CONTEXT,
                12,
                1,
                48_000,
                2,
                0,
                &[0.25, invalid_sample],
            )
            .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(
                wire.is_empty(),
                "writer emitted bytes for invalid sample {invalid_sample}"
            );
        }
    }

    #[test]
    fn renderer_audio_frame_reader_rejects_wrong_document_context() {
        let mut wire = Vec::new();
        write_renderer_audio_frame(&mut wire, CONTEXT, 12, 1, 48_000, 2, 0, &[0.25, -0.25])
            .unwrap();

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();
        let error = read_renderer_audio_frame_payload(&mut reader, header, [0x58; 16]).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn renderer_audio_frame_reader_rejects_truncated_payload() {
        let header = pcm_header(CONTEXT, 1, 48_000, 2, 0, 4, 16);
        let mut wire = Vec::new();
        write_message(&mut wire, &header).unwrap();
        wire.extend_from_slice(&[0x00; 7]);

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();
        let error = read_renderer_audio_frame_payload(&mut reader, header, CONTEXT).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn renderer_audio_frame_reader_rejects_non_finite_payload_samples() {
        for invalid_sample in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let header = pcm_header(CONTEXT, 1, 48_000, 2, 0, 2, 8);
            let mut wire = Vec::new();
            write_message(&mut wire, &header).unwrap();
            wire.extend_from_slice(&invalid_sample.to_le_bytes());
            wire.extend_from_slice(&0.25_f32.to_le_bytes());

            let mut reader = Cursor::new(wire);
            let header = read_message(&mut reader).unwrap();
            let error =
                read_renderer_audio_frame_payload(&mut reader, header, CONTEXT).unwrap_err();

            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidData,
                "reader accepted invalid sample {invalid_sample}"
            );
        }
    }

    #[test]
    fn renderer_audio_frame_round_trips_across_payload_chunks() {
        // Cross the 2,048-sample IPC chunk boundary.
        let expected: Vec<f32> = (0..2_053).map(|index| index as f32 / 2_053.0).collect();
        let mut wire = Vec::new();

        write_renderer_audio_frame(&mut wire, CONTEXT, 12, 2, 48_000, 1, 10_000, &expected)
            .unwrap();

        let mut reader = Cursor::new(wire);
        let header = read_message(&mut reader).unwrap();
        let frame = read_renderer_audio_frame_payload(&mut reader, header, CONTEXT).unwrap();

        assert_eq!(frame.samples, expected);
        assert_eq!(frame.frame_id, 2);
        assert_eq!(frame.channels, 1);
    }

    #[test]
    fn renderer_audio_frame_reader_rejects_oversized_header_before_payload_read() {
        let oversized_sample_count = MAX_IPC_HTML_VIDEO_PCM_FRAME_SAMPLES + 1;
        let header = pcm_header(
            CONTEXT,
            1,
            48_000,
            1,
            0,
            oversized_sample_count as u32,
            (oversized_sample_count * 4) as u32,
        );

        // No payload is present. InvalidData proves the header was rejected
        // before the reader attempted to consume or allocate its payload.
        let error =
            read_renderer_audio_frame_payload(&mut Cursor::new(Vec::<u8>::new()), header, CONTEXT)
                .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn renderer_audio_frame_reader_rejects_non_pcm_message_header() {
        let header = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererHtmlVideoAudioStatus {
                document_context_id: CONTEXT,
                node_index: 12,
                status: HtmlVideoAudioStatus::Ended,
                media_time_micros: 0,
                playing: false,
            },
        };

        let error =
            read_renderer_audio_frame_payload(&mut Cursor::new(Vec::<u8>::new()), header, CONTEXT)
                .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
