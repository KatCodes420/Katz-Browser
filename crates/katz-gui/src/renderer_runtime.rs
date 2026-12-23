// Renderer child-process runtime and rendering loop.
// Shared parent-crate imports are kept explicit through this module boundary.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    io,
    rc::Rc,
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use fontdue::{Font as UiFont, FontSettings};
use katz_browser::{IpcResourceLoader, KatzBrowserSession, KeyboardEventData, MouseEventData};
use katz_core::ScriptResourceResponse;
use katz_css::{MediaContext, MediaType};
use katz_dom::{ElementNamespace, NodeId};
use katz_gui::RendererInputDispatcher;
use katz_ipc::{
    DocumentResponseAssembler, DocumentTransferUpdate, HtmlVideoPlaybackCommand,
    IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind, MAX_IPC_RENDERER_FRAME_DIMENSION,
    MAX_IPC_RENDERER_FRAME_PIXELS, MAX_IPC_RESOURCE_BODY_BYTES, ResourceCredentialsMode,
    ResourceFetchMode, ResourceResponseAssembler, ResourceTransferUpdate, read_message,
    write_message,
};
use katz_layout::{LayoutOptions, LayoutTree, Rect};
use katz_media::{VideoFrame, WebmVp9Decoder};
use katz_render::{RenderOptions, Renderer, ScrollOffset, VideoFrameView};
use url::Url;

pub(super) fn renderer_process_main() -> Result<(), Box<dyn Error>> {
    // Restrict the legacy renderer before its IPC handshake. On macOS this
    // currently fails closed because that platform backend is unavailable.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    katz_sandbox::apply_renderer_sandbox()?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();

    write_message(
        &mut output,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 1,
            kind: IpcMessageKind::RendererHello {
                process_id: std::process::id(),
            },
        },
    )?;

    let ready = read_message(&mut input)?;
    if ready.request_id != 1 || ready.kind != IpcMessageKind::BrowserReady {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid browser-ready handshake",
        )
        .into());
    }

    let next = read_message(&mut input)?;

    match next.kind {
        IpcMessageKind::Shutdown => {
            if next.request_id != 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid renderer shutdown request",
                )
                .into());
            }
        }
        IpcMessageKind::DocumentContextAssigned {
            document_context_id,
            document_url,
        } => {
            if next.request_id != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "document assignment must use request ID zero",
                )
                .into());
            }

            let document_url = url::Url::parse(&document_url)?;

            if !matches!(document_url.scheme(), "http" | "https") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "assigned document URL must use HTTP or HTTPS",
                )
                .into());
            }

            write_message(
                &mut output,
                &IpcMessage {
                    protocol_version: IPC_PROTOCOL_VERSION,
                    request_id: 77,
                    kind: IpcMessageKind::ResourceRequest {
                        document_context_id,
                        src: "resource.txt".to_owned(),
                        base_url: None,
                        mode: ResourceFetchMode::NoCors,
                        credentials_mode: ResourceCredentialsMode::SameOrigin,
                        max_bytes: 1024,
                    },
                },
            )?;

            let mut assembler = ResourceResponseAssembler::new(77, 1024)?;

            let response = loop {
                let message = read_message(&mut input)?;

                match assembler.push(message)? {
                    ResourceTransferUpdate::Pending => {}
                    ResourceTransferUpdate::Complete(response) => break response,
                    ResourceTransferUpdate::Failed(failure) => {
                        return Err(io::Error::other(format!(
                            "renderer resource smoke test failed: {failure:?}"
                        ))
                        .into());
                    }
                }
            };

            if response.body != b"Katz Browser IPC resource smoke test" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer received unexpected resource bytes",
                )
                .into());
            }

            write_message(
                &mut output,
                &IpcMessage {
                    protocol_version: IPC_PROTOCOL_VERSION,
                    request_id: 0,
                    kind: IpcMessageKind::DocumentContextReadyToCommit {
                        document_context_id,
                    },
                },
            )?;

            let committed = read_message(&mut input)?;

            match committed.kind {
                IpcMessageKind::DocumentContextCommitted {
                    document_context_id: committed_id,
                } if committed.request_id == 0 && committed_id == document_context_id => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer received an invalid document commit",
                    )
                    .into());
                }
            }

            let shutdown = read_message(&mut input)?;

            if shutdown.request_id != 2 || shutdown.kind != IpcMessageKind::Shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid renderer shutdown request",
                )
                .into());
            }
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected message after browser-ready handshake",
            )
            .into());
        }
    }

    write_message(
        &mut output,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 2,
            kind: IpcMessageKind::ShutdownAck,
        },
    )?;

    Ok(())
}

/// Find connected HTML video elements after the document's initial scripts
/// have executed. Relative URLs are resolved by the owning browser session.
fn renderer_document_video_sources(
    session: &KatzBrowserSession,
) -> VecDeque<(usize, String, bool)> {
    let mut sources = VecDeque::new();

    let Some(runtime) = session.runtime() else {
        return sources;
    };

    let document = runtime.document();
    let mut pending = vec![document.root()];

    while let Some(node_id) = pending.pop() {
        let Some(node) = document.get(node_id) else {
            continue;
        };

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html
                && element.tag_name.eq_ignore_ascii_case("video")
            {
                if let Some(src) = document
                    .get_attribute(node_id, "src")
                    .ok()
                    .flatten()
                    .map(str::to_owned)
                    .filter(|src| !src.trim().is_empty())
                {
                    let muted = document
                        .get_attribute(node_id, "muted")
                        .ok()
                        .flatten()
                        .is_some();
                    sources.push_back((node_id.index(), src, muted));
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    sources
}

struct RendererDecodedVideoFrame {
    width: u32,
    height: u32,
    timestamp_seconds: Option<f64>,
    pixels: Vec<u32>,
}

enum RendererVideoWorkerMessage {
    Duration(Option<f64>),
    Frame(RendererDecodedVideoFrame),
    Finished,
    Failed(String),
}

/// Decodes WebM away from the child renderer event loop. The synchronous
/// channel bounds queued decoded-frame memory.
struct RendererVideoPlayback {
    receiver: Receiver<RendererVideoWorkerMessage>,
    current_frame: Option<RendererDecodedVideoFrame>,
    next_frame: Option<RendererDecodedVideoFrame>,
    source_bytes: Arc<Vec<u8>>,
    muted: bool,
    waiting_for_audio: bool,
    audio_clock_seconds: Option<f64>,
    audio_clock_playing: bool,
    started_at: Option<Instant>,
    paused_at: Option<Instant>,
    media_start_seconds: Option<f64>,
    duration_seconds: Option<f64>,
    pending_seek_seconds: Option<f64>,
    resume_after_seek: bool,
    scrub_preview_seconds: Option<f64>,
    finished: bool,
}

impl RendererVideoPlayback {
    fn spawn_shared_bytes(bytes: Arc<Vec<u8>>, muted: bool) -> Result<Self, Box<dyn Error>> {
        let (sender, receiver) = sync_channel(2);

        let worker_bytes = Arc::clone(&bytes);
        thread::Builder::new()
            .name("katz-renderer-vp9-decoder".to_owned())
            .spawn(move || decode_renderer_video(worker_bytes, sender, None))?;

        Ok(Self {
            receiver,
            current_frame: None,
            next_frame: None,
            source_bytes: bytes,
            muted,
            waiting_for_audio: !muted,
            audio_clock_seconds: None,
            audio_clock_playing: false,
            started_at: None,
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            finished: false,
        })
    }

    fn frame(&self) -> Option<&RendererDecodedVideoFrame> {
        self.current_frame.as_ref()
    }

    fn is_paused(&self) -> bool {
        if self.waiting_for_audio || self.audio_clock_seconds.is_some() {
            return !self.audio_clock_playing;
        }
        self.paused_at.is_some()
    }

    fn set_audio_clock(
        &mut self,
        now: Instant,
        media_time_seconds: f64,
        audio_available: bool,
        playing: bool,
    ) {
        let media_time_seconds = if media_time_seconds.is_finite() {
            media_time_seconds.clamp(0.0, 86_400.0)
        } else {
            0.0
        };

        self.audio_clock_playing = playing;
        self.waiting_for_audio = false;

        if audio_available {
            self.audio_clock_seconds = Some(media_time_seconds);
            self.paused_at = if playing { None } else { Some(now) };
            self.started_at = None;
        } else {
            // A video-only WebM or unavailable audio device falls back to
            // the renderer's wall clock without remaining stuck.
            self.audio_clock_seconds = None;
            self.started_at = now.checked_sub(Duration::from_secs_f64(media_time_seconds));
            self.paused_at = if playing { None } else { Some(now) };
        }
    }

    fn position_seconds(&self, now: Instant) -> f64 {
        if let Some(position) = self.scrub_preview_seconds.or(self.pending_seek_seconds) {
            return position;
        }

        if let Some(position) = self.audio_clock_seconds {
            return self
                .duration_seconds
                .map(|duration| position.clamp(0.0, duration))
                .unwrap_or_else(|| position.clamp(0.0, 86_400.0));
        }

        let Some(started_at) = self.started_at else {
            return self.pending_seek_seconds.unwrap_or(0.0);
        };

        let clock_end = self.paused_at.unwrap_or(now);
        let position = clock_end
            .saturating_duration_since(started_at)
            .as_secs_f64();
        self.duration_seconds
            .map(|duration| position.clamp(0.0, duration))
            .unwrap_or_else(|| position.clamp(0.0, 86_400.0))
    }

    fn toggle_play_pause(&mut self, now: Instant) {
        if self.waiting_for_audio || self.audio_clock_seconds.is_some() {
            self.audio_clock_playing = !self.audio_clock_playing;
            if self.audio_clock_seconds.is_some() {
                self.paused_at = if self.audio_clock_playing {
                    None
                } else {
                    Some(now)
                };
            }
            return;
        }

        if let Some(paused_at) = self.paused_at.take() {
            if let Some(started_at) = self.started_at {
                self.started_at = started_at.checked_add(now.saturating_duration_since(paused_at));
            }
        } else {
            self.paused_at = Some(now);
        }
    }

    fn seek_to_seconds(
        &mut self,
        seconds: f64,
        now: Instant,
        resume_after_seek: bool,
    ) -> Result<(), String> {
        if !seconds.is_finite() {
            return Err("Video seek position must be finite.".to_owned());
        }

        let duration = self
            .duration_seconds
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(|| "Video duration is not available yet.".to_owned())?;

        let target = seconds.clamp(0.0, duration);
        let media_start = self.media_start_seconds.unwrap_or(0.0);
        let absolute_target = media_start + target;

        if !absolute_target.is_finite() {
            return Err("Video seek timestamp is invalid.".to_owned());
        }

        let bytes = Arc::clone(&self.source_bytes);
        let (sender, receiver) = sync_channel(2);
        thread::Builder::new()
            .name("katz-renderer-vp9-seek".to_owned())
            .spawn(move || {
                decode_renderer_video(bytes, sender, Some(absolute_target));
            })
            .map_err(|error| format!("Could not start video seek worker: {error}"))?;

        self.receiver = receiver;
        self.next_frame = None;
        self.finished = false;
        self.pending_seek_seconds = Some(target);
        self.scrub_preview_seconds = Some(target);
        self.resume_after_seek = resume_after_seek;
        self.started_at = now.checked_sub(Duration::from_secs_f64(target.min(86_400.0)));
        self.paused_at = Some(now);

        if !self.muted && (self.waiting_for_audio || self.audio_clock_seconds.is_some()) {
            self.waiting_for_audio = true;
            self.audio_clock_seconds = None;
            self.audio_clock_playing = resume_after_seek;
        }

        Ok(())
    }

    fn receive_next_frame(&mut self) -> Result<(), String> {
        if self.next_frame.is_some() || self.finished {
            return Ok(());
        }

        loop {
            match self.receiver.try_recv() {
                Ok(RendererVideoWorkerMessage::Duration(duration)) => {
                    self.duration_seconds =
                        duration.filter(|value| value.is_finite() && *value > 0.0);
                }
                Ok(RendererVideoWorkerMessage::Frame(frame)) => {
                    self.next_frame = Some(frame);
                    return Ok(());
                }
                Ok(RendererVideoWorkerMessage::Finished) => {
                    self.finished = true;
                    return Ok(());
                }
                Ok(RendererVideoWorkerMessage::Failed(error)) => {
                    self.finished = true;
                    return Err(error);
                }
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    self.finished = true;
                    return Ok(());
                }
            }
        }
    }

    /// Present frames against their media timestamps without blocking the
    /// renderer event loop. Late frames are skipped rather than burst-painted.
    fn advance(&mut self, now: Instant) -> Result<bool, String> {
        if self.pending_seek_seconds.is_some() {
            self.receive_next_frame()?;

            if let Some(frame) = self.next_frame.take() {
                self.current_frame = Some(frame);
                self.pending_seek_seconds = None;
                self.scrub_preview_seconds = None;

                if self.resume_after_seek {
                    self.resume_after_seek = false;
                    if !self.waiting_for_audio
                        && self.audio_clock_seconds.is_none()
                        && self.paused_at.is_some()
                    {
                        self.toggle_play_pause(now);
                    }
                }

                return Ok(true);
            }

            if self.finished {
                self.pending_seek_seconds = None;
                self.scrub_preview_seconds = None;
                self.resume_after_seek = false;
            }

            return Ok(false);
        }

        if self.waiting_for_audio || self.is_paused() {
            return Ok(false);
        }

        let mut changed = false;

        loop {
            self.receive_next_frame()?;

            let Some(next) = self.next_frame.as_ref() else {
                break;
            };

            let due = if let Some(audio_time) = self.audio_clock_seconds {
                let timestamp = next.timestamp_seconds.unwrap_or(audio_time);
                timestamp <= audio_time + 0.002
            } else {
                match (self.started_at, self.media_start_seconds) {
                    (Some(started_at), Some(media_start)) => {
                        let timestamp = next.timestamp_seconds.unwrap_or(media_start);
                        let offset = (timestamp - media_start).max(0.0);
                        let offset = if offset.is_finite() {
                            offset.min(86_400.0)
                        } else {
                            0.0
                        };
                        started_at
                            .checked_add(Duration::from_secs_f64(offset))
                            .is_none_or(|deadline| deadline <= now)
                    }
                    _ => true,
                }
            };

            if !due {
                break;
            }

            let frame = self.next_frame.take().expect("next frame was present");

            if self.started_at.is_none() {
                self.started_at = Some(now);
                self.media_start_seconds = Some(
                    frame
                        .timestamp_seconds
                        .filter(|value| value.is_finite())
                        .unwrap_or(0.0),
                );
            }

            self.current_frame = Some(frame);
            changed = true;
        }

        Ok(changed)
    }
}

fn decode_renderer_video(
    bytes: Arc<Vec<u8>>,
    sender: SyncSender<RendererVideoWorkerMessage>,
    target_timestamp_seconds: Option<f64>,
) {
    let result = (|| -> Result<(), String> {
        let mut decoder =
            WebmVp9Decoder::from_shared_bytes(bytes).map_err(|error| error.to_string())?;

        sender
            .send(RendererVideoWorkerMessage::Duration(
                decoder.duration_seconds(),
            ))
            .map_err(|_| "Renderer video playback receiver was closed.".to_owned())?;

        let mut last_before_target = None;
        let mut reached_target = false;

        while let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            let before_target = target_timestamp_seconds.is_some_and(|target| {
                frame
                    .timestamp_seconds()
                    .is_some_and(|timestamp| timestamp < target)
            });

            if before_target {
                last_before_target = Some(frame);
                continue;
            }

            send_renderer_decoded_frame(&sender, frame)?;
            reached_target = true;
        }

        if !reached_target {
            if let Some(frame) = last_before_target {
                send_renderer_decoded_frame(&sender, frame)?;
            }
        }

        Ok(())
    })();

    let terminal = match result {
        Ok(()) => RendererVideoWorkerMessage::Finished,
        Err(error) => RendererVideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(terminal);
}

fn send_renderer_decoded_frame(
    sender: &SyncSender<RendererVideoWorkerMessage>,
    frame: VideoFrame,
) -> Result<(), String> {
    let pixel_count = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "Decoded renderer video dimensions overflow.".to_owned())?;

    let expected_bytes = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "Decoded renderer video buffer size overflow.".to_owned())?;

    if frame.width == 0
        || frame.height == 0
        || frame.width > MAX_IPC_RENDERER_FRAME_DIMENSION
        || frame.height > MAX_IPC_RENDERER_FRAME_DIMENSION
        || pixel_count > MAX_IPC_RENDERER_FRAME_PIXELS
        || frame.rgba.len() != expected_bytes
    {
        return Err("Decoded renderer video frame exceeds dimension or buffer policy.".into());
    }

    let timestamp_seconds = frame
        .timestamp_seconds()
        .filter(|seconds| seconds.is_finite());

    let mut pixels = Vec::with_capacity(pixel_count);
    for rgba in frame.rgba.chunks_exact(4) {
        pixels.push((u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]));
    }

    sender
        .send(RendererVideoWorkerMessage::Frame(
            RendererDecodedVideoFrame {
                width: frame.width,
                height: frame.height,
                timestamp_seconds,
                pixels,
            },
        ))
        .map_err(|_| "Renderer video playback receiver was closed.".to_owned())
}

/// Keep one media transfer active at a time, using the existing broker and
/// the IPC resource-size policy.
fn start_next_renderer_html_video_request(
    session: &KatzBrowserSession,
    queued: &mut VecDeque<(usize, String, bool)>,
    pending: &mut HashMap<u64, (usize, bool)>,
) {
    if !pending.is_empty() {
        return;
    }

    while let Some((node_index, src, muted)) = queued.pop_front() {
        match session.request_media_resource_with_limit(&src, MAX_IPC_RESOURCE_BODY_BYTES) {
            Ok(request_id) => {
                pending.insert(request_id, (node_index, muted));
                eprintln!(
                    "Renderer scheduled HTML video request {request_id} for DOM node {node_index}: {src}"
                );
                break;
            }
            Err(error) if error.contains("already in progress") => {
                queued.push_front((node_index, src, muted));
                break;
            }
            Err(error) => {
                eprintln!(
                    "Renderer could not schedule HTML video for DOM node {node_index}: {error}"
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RendererVideoPointerCapture {
    PlayButton {
        node_index: usize,
        was_paused: bool,
    },
    Timeline {
        node_index: usize,
        resume_after_seek: bool,
    },
}

#[derive(Clone, Copy)]
struct RendererVideoUiRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl RendererVideoUiRect {
    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x as f64
            && y >= self.y as f64
            && x < self.x.saturating_add(self.width) as f64
            && y < self.y.saturating_add(self.height) as f64
    }
}

fn renderer_video_control_rects(
    layout: &LayoutTree,
    node_index: usize,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    width: u32,
    height: u32,
) -> Option<(
    NodeId,
    RendererVideoUiRect,
    RendererVideoUiRect,
    RendererVideoUiRect,
)> {
    let video_box = layout
        .boxes()
        .into_iter()
        .find(|item| item.node_id.index() == node_index)?;

    if !video_box.visible {
        return None;
    }

    let content = video_box.content_box;
    if !content.x.is_finite()
        || !content.y.is_finite()
        || !content.width.is_finite()
        || !content.height.is_finite()
        || content.width < 150.0
        || content.height < 52.0
    {
        return None;
    }

    let mut scroll_x = 0.0_f32;
    let mut scroll_y = page_scroll_y.max(0.0);

    for ancestor in layout.ancestor_boxes(video_box.node_id) {
        if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
            if offset.x.is_finite() {
                scroll_x += offset.x.max(0.0);
            }
            if offset.y.is_finite() {
                scroll_y += offset.y.max(0.0);
            }
        }
    }

    let panel_x = content.x - scroll_x;
    let panel_y = content.bottom() - scroll_y - 52.0;

    let clip = |x: f32, y: f32, w: f32, h: f32| -> Option<RendererVideoUiRect> {
        if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
            return None;
        }

        let left = x.max(0.0);
        let right = (x + w).min(width as f32);
        let top = y.max(0.0);
        let bottom = (y + h).min(height as f32);

        if right <= left || bottom <= top {
            return None;
        }

        let x1 = left.floor() as u32;
        let y1 = top.floor() as u32;
        let x2 = right.ceil().min(width as f32) as u32;
        let y2 = bottom.ceil().min(height as f32) as u32;

        Some(RendererVideoUiRect {
            x: x1,
            y: y1,
            width: x2.saturating_sub(x1),
            height: y2.saturating_sub(y1),
        })
    };

    let panel = clip(panel_x, panel_y, content.width, 52.0)?;
    let button = clip(panel_x + 8.0, panel_y + 6.0, 54.0, 28.0)?;
    let timeline = clip(panel_x + 70.0, panel_y + 36.0, content.width - 82.0, 8.0)?;

    Some((video_box.node_id, panel, button, timeline))
}

fn renderer_video_timeline_position_seconds(
    track: RendererVideoUiRect,
    x: f64,
    duration: f64,
) -> Option<f64> {
    if track.width == 0 || !x.is_finite() || !duration.is_finite() || duration <= 0.0 {
        return None;
    }

    let fraction = ((x - track.x as f64) / track.width as f64).clamp(0.0, 1.0);
    Some(fraction * duration)
}

fn renderer_blend_pixel(destination: &mut u32, color: u32, alpha: u8) {
    let alpha = u32::from(alpha);
    let inverse = 255 - alpha;

    let red =
        ((((color >> 16) & 0xff) * alpha + ((*destination >> 16) & 0xff) * inverse) / 255) & 0xff;
    let green =
        ((((color >> 8) & 0xff) * alpha + ((*destination >> 8) & 0xff) * inverse) / 255) & 0xff;
    let blue = (((color & 0xff) * alpha + (*destination & 0xff) * inverse) / 255) & 0xff;

    *destination = (red << 16) | (green << 8) | blue;
}

fn renderer_fill_rect(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    rect: RendererVideoUiRect,
    color: u32,
    alpha: u8,
) {
    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);

    for y in top..bottom {
        for x in left..right {
            let index = y as usize * width as usize + x as usize;
            if let Some(pixel) = pixels.get_mut(index) {
                renderer_blend_pixel(pixel, color, alpha);
            }
        }
    }
}

fn renderer_stroke_rect(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    rect: RendererVideoUiRect,
    color: u32,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }

    renderer_fill_rect(
        pixels,
        width,
        height,
        RendererVideoUiRect { height: 1, ..rect },
        color,
        255,
    );

    renderer_fill_rect(
        pixels,
        width,
        height,
        RendererVideoUiRect {
            y: rect.y.saturating_add(rect.height).saturating_sub(1),
            height: 1,
            ..rect
        },
        color,
        255,
    );

    renderer_fill_rect(
        pixels,
        width,
        height,
        RendererVideoUiRect { width: 1, ..rect },
        color,
        255,
    );

    renderer_fill_rect(
        pixels,
        width,
        height,
        RendererVideoUiRect {
            x: rect.x.saturating_add(rect.width).saturating_sub(1),
            width: 1,
            ..rect
        },
        color,
        255,
    );
}

// This low-level rasterizer receives independent drawing parameters.
#[allow(clippy::too_many_arguments)]
fn renderer_draw_text(
    font: &UiFont,
    pixels: &mut [u32],
    width: u32,
    height: u32,
    text: &str,
    x: f32,
    baseline: f32,
    max_width: f32,
    color: u32,
) {
    let mut cursor_x = x;

    for character in text.chars() {
        let (metrics, bitmap) = font.rasterize(character, 12.0);
        if cursor_x >= x + max_width {
            break;
        }

        let origin_x = cursor_x.round() as i32 + metrics.xmin;
        let origin_y = baseline.round() as i32 - metrics.ymin - metrics.height as i32;

        for gy in 0..metrics.height {
            let target_y = origin_y + gy as i32;
            if target_y < 0 || target_y >= height as i32 {
                continue;
            }

            for gx in 0..metrics.width {
                let target_x = origin_x + gx as i32;

                if target_x < x.floor() as i32
                    || target_x >= (x + max_width).ceil() as i32
                    || target_x < 0
                    || target_x >= width as i32
                {
                    continue;
                }

                let alpha = bitmap[gy * metrics.width + gx];
                if alpha == 0 {
                    continue;
                }

                let index = target_y as usize * width as usize + target_x as usize;
                if let Some(pixel) = pixels.get_mut(index) {
                    renderer_blend_pixel(pixel, color, alpha);
                }
            }
        }

        cursor_x += metrics.advance_width;
    }
}

fn renderer_format_video_time(seconds: f64) -> String {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0).floor() as u64
    } else {
        0
    };
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

// The control overlay consumes independent renderer and page state.
#[allow(clippy::too_many_arguments)]
fn draw_renderer_html_video_controls(
    font: &UiFont,
    session: &KatzBrowserSession,
    layout: &LayoutTree,
    dispatcher: &RendererInputDispatcher,
    players: &HashMap<usize, RendererVideoPlayback>,
    pixels: &mut [u32],
    width: u32,
    height: u32,
) {
    let Some(runtime) = session.runtime() else {
        return;
    };
    let document = runtime.document();
    let now = Instant::now();

    for (node_index, playback) in players {
        let Some((node_id, panel, button, timeline)) = renderer_video_control_rects(
            layout,
            *node_index,
            dispatcher.scroll_offsets(),
            dispatcher.page_scroll_y(),
            width,
            height,
        ) else {
            continue;
        };

        if document
            .get_attribute(node_id, "controls")
            .ok()
            .flatten()
            .is_none()
        {
            continue;
        }

        renderer_fill_rect(pixels, width, height, panel, 0x0018202b, 225);
        renderer_fill_rect(pixels, width, height, button, 0x00303d4d, 255);
        renderer_stroke_rect(pixels, width, height, button, 0x00465365);

        renderer_draw_text(
            font,
            pixels,
            width,
            height,
            if playback.is_paused() {
                "Play"
            } else {
                "Pause"
            },
            button.x as f32 + 7.0,
            button.y as f32 + 19.0,
            button.width.saturating_sub(12) as f32,
            0x00e7edf5,
        );

        renderer_draw_text(
            font,
            pixels,
            width,
            height,
            &renderer_format_video_time(playback.position_seconds(now)),
            panel.x as f32 + 70.0,
            panel.y as f32 + 25.0,
            44.0,
            0x00e7edf5,
        );

        let total = playback
            .duration_seconds
            .map(renderer_format_video_time)
            .unwrap_or_else(|| "--:--".to_owned());

        renderer_draw_text(
            font,
            pixels,
            width,
            height,
            &total,
            panel.x.saturating_add(panel.width.saturating_sub(46)) as f32,
            panel.y as f32 + 25.0,
            44.0,
            0x009eacbd,
        );

        renderer_fill_rect(pixels, width, height, timeline, 0x000e151e, 255);
        renderer_stroke_rect(pixels, width, height, timeline, 0x00465365);

        if let Some(duration) = playback
            .duration_seconds
            .filter(|value| value.is_finite() && *value > 0.0)
        {
            let fraction = (playback.position_seconds(now) / duration).clamp(0.0, 1.0);
            let progress_width = (timeline.width as f64 * fraction).round() as u32;

            if progress_width > 0 {
                renderer_fill_rect(
                    pixels,
                    width,
                    height,
                    RendererVideoUiRect {
                        x: timeline.x,
                        y: timeline.y.saturating_add(2),
                        width: progress_width.min(timeline.width),
                        height: 4,
                    },
                    0x004b9cff,
                    255,
                );
            }

            renderer_fill_rect(
                pixels,
                width,
                height,
                RendererVideoUiRect {
                    x: timeline
                        .x
                        .saturating_add(progress_width.min(timeline.width))
                        .saturating_sub(2),
                    y: timeline.y.saturating_sub(2),
                    width: 4,
                    height: 12,
                },
                0x00e7edf5,
                255,
            );
        }
    }
}

// Frame composition combines independent renderer-owned resources.
#[allow(clippy::too_many_arguments)]
fn render_renderer_process_frame(
    session: &KatzBrowserSession,
    renderer: &Renderer,
    dispatcher: &RendererInputDispatcher,
    loader: &IpcResourceLoader,
    video_players: &HashMap<usize, RendererVideoPlayback>,
    control_font: &UiFont,
    width: u32,
    height: u32,
) -> Result<u64, Box<dyn Error>> {
    let styled = session.layout_for_media_with_styles(
        LayoutOptions::new(width as f32).with_viewport_height(height as f32),
        MediaContext {
            media_type: MediaType::Screen,
            viewport_width_px: Some(width),
        },
    )?;

    let focused_node_index = session
        .runtime()
        .and_then(|runtime| runtime.document().active_element())
        .map(|node| node.index());

    let images = session.images_for_render();
    let video_frames: HashMap<usize, VideoFrameView<'_>> = video_players
        .iter()
        .filter_map(|(node_index, playback)| {
            let frame = playback.frame()?;
            Some((
                *node_index,
                VideoFrameView {
                    width: frame.width,
                    height: frame.height,
                    pixels: &frame.pixels,
                },
            ))
        })
        .collect();

    let frame = renderer
        .render_with_images_and_video_frames_and_styles_and_two_axis_scroll_offsets_and_focus(
            &styled.layout,
            &styled.styles,
            RenderOptions::new(width, height).with_scroll(dispatcher.page_scroll_y()),
            dispatcher.scroll_offsets(),
            focused_node_index,
            &images,
            &video_frames,
        )?;

    let mut pixels = frame.pixels().to_vec();
    draw_renderer_html_video_controls(
        control_font,
        session,
        &styled.layout,
        dispatcher,
        video_players,
        &mut pixels,
        frame.width(),
        frame.height(),
    );

    loader
        .send_renderer_frame(frame.width(), frame.height(), &pixels)
        .map_err(|error| io::Error::other(format!("renderer frame IPC failed: {error:?}")))?;

    Ok(frame.width() as u64)
}

// The document loop owns the renderer's independent runtime resources.
#[allow(clippy::too_many_arguments)]
fn run_renderer_document_input_loop(
    session: &mut KatzBrowserSession,
    renderer: &Renderer,
    dispatcher: &mut RendererInputDispatcher,
    loader: &IpcResourceLoader,
    control_font: &UiFont,
    document_context_id: [u8; 16],
    mut width: u32,
    mut height: u32,
) -> Result<(), Box<dyn Error>> {
    let mut viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: width as f32,
        height: height as f32,
    };
    let mut pointer_position = (0.0_f64, -1.0_f64);
    let mut html_video_players: HashMap<usize, RendererVideoPlayback> = HashMap::new();
    let mut video_pointer_capture: Option<RendererVideoPointerCapture> = None;
    let mut touch_drag_active = false;
    let mut touch_timeline_dragging = false;
    let mut pending_html_video_requests: HashMap<u64, (usize, bool)> = HashMap::new();
    let mut queued_html_video_sources = renderer_document_video_sources(session);

    start_next_renderer_html_video_request(
        session,
        &mut queued_html_video_sources,
        &mut pending_html_video_requests,
    );

    loop {
        // Worker threads only enqueue completions. The session-owning renderer
        // thread performs script execution, font/image processing and reflow.
        let scripts = session.process_async_script_completions();
        let dynamic_scripts = session.take_dynamic_script_report();
        let fonts = session.process_async_font_completions();
        let images = session.process_async_image_completions();
        let media = session.process_async_media_completions();

        for error in &scripts.errors {
            eprintln!("Renderer async script failed: {error:?}");
        }
        for error in &dynamic_scripts.errors {
            eprintln!("Renderer dynamic script failed: {error:?}");
        }
        for error in &fonts.errors {
            eprintln!("Renderer font load failed: {error}");
        }
        for error in &images.errors {
            eprintln!("Renderer image load failed: {error}");
        }
        for error in &media.errors {
            eprintln!("Renderer media load failed: {error}");

            // The child deliberately permits one HTML video request at a
            // time, so a failed completion belongs to its sole pending entry.
            if let Some(request_id) = pending_html_video_requests.keys().next().copied() {
                if let Some((node_index, _muted)) = pending_html_video_requests.remove(&request_id)
                {
                    eprintln!("HTML video request {request_id} failed for DOM node {node_index}.");
                }
            }
        }

        for resource in media.resources {
            let Some((node_index, muted)) =
                pending_html_video_requests.remove(&resource.request_id)
            else {
                eprintln!(
                    "Renderer received an unassociated media response {}.",
                    resource.request_id
                );
                continue;
            };

            loader
                .send_html_video_media(node_index, &resource.body, muted)
                .map_err(|error| {
                    io::Error::other(format!(
                        "could not transfer HTML video bytes to the trusted audio host: {error:?}"
                    ))
                })?;

            match RendererVideoPlayback::spawn_shared_bytes(Arc::new(resource.body), muted) {
                Ok(playback) => {
                    html_video_players.insert(node_index, playback);
                    eprintln!(
                        "Renderer started HTML WebM video for DOM node {node_index}: {}",
                        resource.final_url
                    );
                }
                Err(error) => {
                    eprintln!(
                        "Renderer could not start HTML video for DOM node {node_index}: {error}"
                    );
                }
            }
        }

        start_next_renderer_html_video_request(
            session,
            &mut queued_html_video_sources,
            &mut pending_html_video_requests,
        );

        let video_changed = {
            let now = Instant::now();
            let mut changed = false;

            for (node_index, playback) in &mut html_video_players {
                match playback.advance(now) {
                    Ok(frame_changed) => changed |= frame_changed,
                    Err(error) => eprintln!(
                        "Renderer HTML video decode failed for DOM node {node_index}: {error}"
                    ),
                }
            }

            changed
        };

        let async_update = scripts.discovered > 0
            || dynamic_scripts.discovered > 0
            || fonts.completed > 0
            || fonts.reflowed
            || images.completed > 0
            || images.reflowed
            || media.completed > 0
            || video_changed;

        let message = loader
            .try_recv_control()
            .map_err(|error| io::Error::other(format!("renderer control IPC failed: {error:?}")))?;

        let Some(message) = message else {
            if async_update {
                render_renderer_process_frame(
                    session,
                    renderer,
                    dispatcher,
                    loader,
                    &html_video_players,
                    control_font,
                    width,
                    height,
                )?;
            } else {
                thread::sleep(Duration::from_millis(4));
            }
            continue;
        };

        match message.kind {
            IpcMessageKind::Shutdown => {
                if message.request_id == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer shutdown request ID must not be zero",
                    )
                    .into());
                }

                loader
                    .send_shutdown_ack(message.request_id)
                    .map_err(|error| {
                        io::Error::other(format!(
                            "renderer shutdown acknowledgement failed: {error:?}"
                        ))
                    })?;
                return Ok(());
            }
            IpcMessageKind::DocumentContextRevoked {
                document_context_id: revoked,
            } if revoked == document_context_id => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "active renderer document context was revoked",
                )
                .into());
            }
            kind => {
                let input_context_id = match &kind {
                    IpcMessageKind::BrowserViewportResize {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserPointerMove {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserMouseButton {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserMouseCancel {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserTouchDragStart {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserTouchDragEnd {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserWheel {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserKeyboardEvent {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserTextInput {
                        document_context_id,
                        ..
                    }
                    | IpcMessageKind::BrowserHtmlVideoAudioClock {
                        document_context_id,
                        ..
                    } => document_context_id,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "renderer received an unsupported control message",
                        )
                        .into());
                    }
                };

                // The reader can queue provisional input around a commit race.
                // Only the committed active document is allowed to dispatch it.
                if *input_context_id != document_context_id
                    || !loader
                        .is_active_document_context(*input_context_id)
                        .map_err(|error| {
                            io::Error::other(format!("renderer context check failed: {error:?}"))
                        })?
                {
                    continue;
                }

                // Resize messages are replaceable viewport state. The browser
                // debounces window events before sending them, so reflow and
                // frame allocation happen only after the size has settled.
                if let IpcMessageKind::BrowserViewportResize {
                    width: new_width,
                    height: new_height,
                    ..
                } = &kind
                {
                    width = *new_width;
                    height = *new_height;
                    viewport.width = width as f32;
                    viewport.height = height as f32;

                    render_renderer_process_frame(
                        session,
                        renderer,
                        dispatcher,
                        loader,
                        &html_video_players,
                        control_font,
                        width,
                        height,
                    )?;
                    continue;
                }

                let styled = session.layout_for_media_with_styles(
                    LayoutOptions::new(width as f32).with_viewport_height(height as f32),
                    MediaContext {
                        media_type: MediaType::Screen,
                        viewport_width_px: Some(width),
                    },
                )?;

                match kind {
                    IpcMessageKind::BrowserHtmlVideoAudioClock {
                        node_index,
                        media_time_micros,
                        audio_available,
                        playing,
                        ..
                    } => {
                        if let Some(playback) = html_video_players.get_mut(&(node_index as usize)) {
                            playback.set_audio_clock(
                                Instant::now(),
                                media_time_micros as f64 / 1_000_000.0,
                                audio_available,
                                playing,
                            );
                        }
                    }
                    IpcMessageKind::BrowserPointerMove {
                        client_x,
                        client_y,
                        buttons,
                        modifiers,
                        ..
                    } => {
                        pointer_position = (client_x, client_y);

                        if let Some(RendererVideoPointerCapture::Timeline { node_index, .. }) =
                            video_pointer_capture
                        {
                            let track = renderer_video_control_rects(
                                &styled.layout,
                                node_index,
                                dispatcher.scroll_offsets(),
                                dispatcher.page_scroll_y(),
                                width,
                                height,
                            )
                            .map(|(_, _, _, timeline)| timeline);

                            if let (Some(track), Some(playback)) =
                                (track, html_video_players.get_mut(&node_index))
                            {
                                if let Some(duration) = playback.duration_seconds {
                                    playback.scrub_preview_seconds =
                                        renderer_video_timeline_position_seconds(
                                            track, client_x, duration,
                                        );
                                }
                            }
                        }

                        if !touch_drag_active {
                            dispatcher
                                .pointer_move(
                                    session,
                                    &styled.styles,
                                    &styled.layout,
                                    MouseEventData {
                                        client_x,
                                        client_y,
                                        button: -1,
                                        buttons,
                                        shift_key: modifiers.shift_key,
                                        ctrl_key: modifiers.ctrl_key,
                                        alt_key: modifiers.alt_key,
                                        meta_key: modifiers.meta_key,
                                    },
                                )
                                .map_err(io::Error::other)?;
                        }
                    }
                    IpcMessageKind::BrowserTouchDragStart {
                        client_x,
                        client_y,
                        modifiers,
                        ..
                    } => {
                        pointer_position = (client_x, client_y);
                        touch_drag_active = true;
                        touch_timeline_dragging = false;

                        match video_pointer_capture {
                            Some(RendererVideoPointerCapture::Timeline { .. }) => {
                                // Keep the renderer-owned timeline capture.
                                // Pointer moves update its preview and wheel
                                // deltas are suppressed until the drag ends.
                                touch_timeline_dragging = true;
                            }
                            Some(RendererVideoPointerCapture::PlayButton {
                                node_index,
                                was_paused,
                            }) => {
                                video_pointer_capture = None;

                                if let Some(playback) = html_video_players.get_mut(&node_index) {
                                    if playback.is_paused() != was_paused {
                                        let now = Instant::now();
                                        playback.toggle_play_pause(now);

                                        if !playback.muted {
                                            let command = if was_paused {
                                                HtmlVideoPlaybackCommand::Pause
                                            } else {
                                                HtmlVideoPlaybackCommand::Play
                                            };
                                            loader
                                                .send_html_video_playback_command(
                                                    node_index,
                                                    command,
                                                    playback.position_seconds(now),
                                                )
                                                .map_err(|error| {
                                                    io::Error::other(format!(
                                                        "HTML video touch-drag restore failed: {error:?}"
                                                    ))
                                                })?;
                                        }
                                    }
                                }
                            }
                            None => {
                                // A normal DOM press becomes a drag: send its
                                // cancelled release once, with no click.
                                dispatcher
                                    .dispatch_cancelled_mouse_press(
                                        session,
                                        MouseEventData {
                                            client_x,
                                            client_y,
                                            button: 0,
                                            buttons: 0,
                                            shift_key: modifiers.shift_key,
                                            ctrl_key: modifiers.ctrl_key,
                                            alt_key: modifiers.alt_key,
                                            meta_key: modifiers.meta_key,
                                        },
                                    )
                                    .map_err(io::Error::other)?;
                            }
                        }
                    }
                    IpcMessageKind::BrowserTouchDragEnd {
                        client_x, client_y, ..
                    } => {
                        pointer_position = (client_x, client_y);
                        touch_drag_active = false;

                        if touch_timeline_dragging {
                            touch_timeline_dragging = false;

                            if let Some(RendererVideoPointerCapture::Timeline {
                                node_index,
                                resume_after_seek,
                            }) = video_pointer_capture.take()
                            {
                                let target_seconds = renderer_video_control_rects(
                                    &styled.layout,
                                    node_index,
                                    dispatcher.scroll_offsets(),
                                    dispatcher.page_scroll_y(),
                                    width,
                                    height,
                                )
                                .and_then(|(_, _, _, timeline)| {
                                    html_video_players.get(&node_index).and_then(|playback| {
                                        playback.duration_seconds.and_then(|duration| {
                                            renderer_video_timeline_position_seconds(
                                                timeline, client_x, duration,
                                            )
                                        })
                                    })
                                });

                                if let Some(playback) = html_video_players.get_mut(&node_index) {
                                    if let Some(seconds) = target_seconds {
                                        let now = Instant::now();
                                        if let Err(error) = playback.seek_to_seconds(
                                            seconds,
                                            now,
                                            resume_after_seek,
                                        ) {
                                            eprintln!("HTML video touch seek failed: {error}");
                                            playback.scrub_preview_seconds = None;
                                            if resume_after_seek && playback.is_paused() {
                                                playback.toggle_play_pause(Instant::now());
                                            }
                                        } else if !playback.muted {
                                            loader
                                                .send_html_video_playback_command(
                                                    node_index,
                                                    HtmlVideoPlaybackCommand::Seek {
                                                        resume_after_seek,
                                                    },
                                                    seconds,
                                                )
                                                .map_err(|error| {
                                                    io::Error::other(format!(
                                                        "HTML video touch seek command failed: {error:?}"
                                                    ))
                                                })?;
                                        }
                                    } else {
                                        playback.scrub_preview_seconds = None;
                                        if resume_after_seek && playback.is_paused() {
                                            playback.toggle_play_pause(Instant::now());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    IpcMessageKind::BrowserMouseCancel {
                        client_x,
                        client_y,
                        buttons,
                        modifiers,
                        ..
                    } => {
                        pointer_position = (client_x, client_y);
                        touch_drag_active = false;
                        touch_timeline_dragging = false;

                        match video_pointer_capture.take() {
                            Some(RendererVideoPointerCapture::Timeline {
                                node_index,
                                resume_after_seek,
                            }) => {
                                if let Some(playback) = html_video_players.get_mut(&node_index) {
                                    playback.scrub_preview_seconds = None;

                                    if resume_after_seek && playback.is_paused() {
                                        let now = Instant::now();
                                        playback.toggle_play_pause(now);

                                        if !playback.muted {
                                            loader
                                                .send_html_video_playback_command(
                                                    node_index,
                                                    HtmlVideoPlaybackCommand::Play,
                                                    playback.position_seconds(now),
                                                )
                                                .map_err(|error| {
                                                    io::Error::other(format!(
                                                        "HTML video cancellation resume failed: {error:?}"
                                                    ))
                                                })?;
                                        }
                                    }
                                }
                            }
                            Some(RendererVideoPointerCapture::PlayButton {
                                node_index,
                                was_paused,
                            }) => {
                                if let Some(playback) = html_video_players.get_mut(&node_index) {
                                    if playback.is_paused() != was_paused {
                                        let now = Instant::now();
                                        playback.toggle_play_pause(now);

                                        if !playback.muted {
                                            let command = if was_paused {
                                                HtmlVideoPlaybackCommand::Pause
                                            } else {
                                                HtmlVideoPlaybackCommand::Play
                                            };
                                            loader
                                                .send_html_video_playback_command(
                                                    node_index,
                                                    command,
                                                    playback.position_seconds(now),
                                                )
                                                .map_err(|error| {
                                                    io::Error::other(format!(
                                                        "HTML video cancellation restore failed: {error:?}"
                                                    ))
                                                })?;
                                        }
                                    }
                                }
                            }
                            None => {}
                        }

                        dispatcher
                            .dispatch_cancelled_mouse_press(
                                session,
                                MouseEventData {
                                    client_x,
                                    client_y,
                                    button: 0,
                                    buttons,
                                    shift_key: modifiers.shift_key,
                                    ctrl_key: modifiers.ctrl_key,
                                    alt_key: modifiers.alt_key,
                                    meta_key: modifiers.meta_key,
                                },
                            )
                            .map_err(io::Error::other)?;
                    }
                    IpcMessageKind::BrowserMouseButton {
                        client_x,
                        client_y,
                        button,
                        buttons,
                        pressed,
                        modifiers,
                        ..
                    } => {
                        pointer_position = (client_x, client_y);

                        let mut consumed_by_video = false;

                        if button == 0 && pressed && video_pointer_capture.is_none() {
                            let control_target = session.runtime().and_then(|runtime| {
                                let document = runtime.document();

                                html_video_players
                                    .iter()
                                    .find_map(|(node_index, playback)| {
                                        let (node_id, _panel, play_button, timeline) =
                                            renderer_video_control_rects(
                                                &styled.layout,
                                                *node_index,
                                                dispatcher.scroll_offsets(),
                                                dispatcher.page_scroll_y(),
                                                width,
                                                height,
                                            )?;

                                        document
                                            .get_attribute(node_id, "controls")
                                            .ok()
                                            .flatten()?;

                                        if play_button.contains(client_x, client_y) {
                                            return Some(RendererVideoPointerCapture::PlayButton {
                                                node_index: *node_index,
                                                was_paused: playback.is_paused(),
                                            });
                                        }

                                        let duration = playback.duration_seconds?;
                                        if timeline.contains(client_x, client_y)
                                            && renderer_video_timeline_position_seconds(
                                                timeline, client_x, duration,
                                            )
                                            .is_some()
                                        {
                                            return Some(RendererVideoPointerCapture::Timeline {
                                                node_index: *node_index,
                                                resume_after_seek: false,
                                            });
                                        }

                                        None
                                    })
                            });

                            if let Some(target) = control_target {
                                match target {
                                    RendererVideoPointerCapture::PlayButton {
                                        node_index, ..
                                    } => {
                                        if let Some(playback) =
                                            html_video_players.get_mut(&node_index)
                                        {
                                            let now = Instant::now();
                                            playback.toggle_play_pause(now);

                                            if !playback.muted {
                                                let command = if playback.is_paused() {
                                                    HtmlVideoPlaybackCommand::Pause
                                                } else {
                                                    HtmlVideoPlaybackCommand::Play
                                                };
                                                loader
                                                    .send_html_video_playback_command(
                                                        node_index,
                                                        command,
                                                        playback.position_seconds(now),
                                                    )
                                                    .map_err(|error| {
                                                        io::Error::other(format!(
                                                            "HTML video playback command failed: {error:?}"
                                                        ))
                                                    })?;
                                            }

                                            video_pointer_capture = Some(target);
                                            consumed_by_video = true;
                                        }
                                    }
                                    RendererVideoPointerCapture::Timeline {
                                        node_index, ..
                                    } => {
                                        let now = Instant::now();

                                        if let Some(playback) =
                                            html_video_players.get_mut(&node_index)
                                        {
                                            let Some((_, _, _, timeline)) =
                                                renderer_video_control_rects(
                                                    &styled.layout,
                                                    node_index,
                                                    dispatcher.scroll_offsets(),
                                                    dispatcher.page_scroll_y(),
                                                    width,
                                                    height,
                                                )
                                            else {
                                                continue;
                                            };

                                            let Some(duration) = playback.duration_seconds else {
                                                continue;
                                            };
                                            let Some(target_seconds) =
                                                renderer_video_timeline_position_seconds(
                                                    timeline, client_x, duration,
                                                )
                                            else {
                                                continue;
                                            };

                                            let resume_after_seek = !playback.is_paused();
                                            if resume_after_seek {
                                                playback.toggle_play_pause(now);
                                            }
                                            playback.scrub_preview_seconds = Some(target_seconds);

                                            video_pointer_capture =
                                                Some(RendererVideoPointerCapture::Timeline {
                                                    node_index,
                                                    resume_after_seek,
                                                });
                                            consumed_by_video = true;
                                        }
                                    }
                                }
                            }
                        } else if button == 0 && !pressed {
                            if let Some(capture) = video_pointer_capture.take() {
                                consumed_by_video = true;

                                if let RendererVideoPointerCapture::Timeline {
                                    node_index,
                                    resume_after_seek,
                                } = capture
                                {
                                    let target_seconds = renderer_video_control_rects(
                                        &styled.layout,
                                        node_index,
                                        dispatcher.scroll_offsets(),
                                        dispatcher.page_scroll_y(),
                                        width,
                                        height,
                                    )
                                    .and_then(|(_, _, _, timeline)| {
                                        html_video_players.get(&node_index).and_then(|playback| {
                                            playback.duration_seconds.and_then(|duration| {
                                                renderer_video_timeline_position_seconds(
                                                    timeline, client_x, duration,
                                                )
                                            })
                                        })
                                    });

                                    if let Some(playback) = html_video_players.get_mut(&node_index)
                                    {
                                        if let Some(seconds) = target_seconds {
                                            let now = Instant::now();
                                            if let Err(error) = playback.seek_to_seconds(
                                                seconds,
                                                now,
                                                resume_after_seek,
                                            ) {
                                                eprintln!("HTML video seek failed: {error}");
                                                playback.scrub_preview_seconds = None;
                                                if resume_after_seek && playback.is_paused() {
                                                    playback.toggle_play_pause(Instant::now());
                                                }
                                            } else if !playback.muted {
                                                loader
                                                    .send_html_video_playback_command(
                                                        node_index,
                                                        HtmlVideoPlaybackCommand::Seek {
                                                            resume_after_seek,
                                                        },
                                                        seconds,
                                                    )
                                                    .map_err(|error| {
                                                        io::Error::other(format!(
                                                            "HTML video seek command failed: {error:?}"
                                                        ))
                                                    })?;
                                            }
                                        } else {
                                            playback.scrub_preview_seconds = None;
                                            if resume_after_seek && playback.is_paused() {
                                                playback.toggle_play_pause(Instant::now());
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        if !consumed_by_video {
                            let destination = dispatcher
                                .mouse_button(
                                    session,
                                    &styled.styles,
                                    &styled.layout,
                                    pressed,
                                    MouseEventData {
                                        client_x,
                                        client_y,
                                        button,
                                        buttons,
                                        shift_key: modifiers.shift_key,
                                        ctrl_key: modifiers.ctrl_key,
                                        alt_key: modifiers.alt_key,
                                        meta_key: modifiers.meta_key,
                                    },
                                )
                                .map_err(io::Error::other)?;

                            if pressed {
                                let focused = session
                                    .runtime()
                                    .and_then(|runtime| runtime.document().active_element());
                                dispatcher.sync_text_control_focus(session, focused);
                            }

                            if let Some(destination) = destination {
                                loader
                                    .send_navigation_request(&destination)
                                    .map_err(|error| io::Error::other(format!("{error:?}")))?;
                            }
                        }
                    }
                    IpcMessageKind::BrowserWheel {
                        client_x,
                        client_y,
                        delta_x,
                        delta_y,
                        ..
                    } => {
                        pointer_position = (client_x, client_y);

                        if !touch_timeline_dragging {
                            dispatcher.scroll_wheel(
                                &styled.layout,
                                &styled.styles,
                                viewport.height,
                                client_x,
                                client_y,
                                delta_x as f32,
                                delta_y as f32,
                            );
                        }
                    }
                    IpcMessageKind::BrowserKeyboardEvent {
                        key,
                        code,
                        pressed,
                        repeat,
                        modifiers,
                        text,
                        ..
                    } => {
                        let keyboard = KeyboardEventData {
                            key: key.clone(),
                            code,
                            repeat,
                            shift_key: modifiers.shift_key,
                            ctrl_key: modifiers.ctrl_key,
                            alt_key: modifiers.alt_key,
                            meta_key: modifiers.meta_key,
                        };

                        let destination = dispatcher
                            .keyboard_event_with_layout(
                                session,
                                &styled.layout,
                                &styled.styles,
                                viewport,
                                pointer_position.0,
                                pointer_position.1,
                                pressed,
                                keyboard,
                            )
                            .map_err(io::Error::other)?;

                        if let Some(destination) = destination {
                            loader
                                .send_navigation_request(&destination)
                                .map_err(|error| io::Error::other(format!("{error:?}")))?;
                        }

                        // Winit may attach committed character text to a key
                        // transition; IME commits use BrowserTextInput instead.
                        if pressed
                            && !matches!(
                                key.as_str(),
                                "Enter"
                                    | "Backspace"
                                    | "Delete"
                                    | "ArrowLeft"
                                    | "ArrowRight"
                                    | "Home"
                                    | "End"
                                    | "Tab"
                            )
                        {
                            if let Some(text) = text {
                                dispatcher
                                    .text_input(session, &text)
                                    .map_err(io::Error::other)?;
                            }
                        }
                    }
                    IpcMessageKind::BrowserTextInput { text, .. } => {
                        dispatcher
                            .text_input(session, &text)
                            .map_err(io::Error::other)?;
                    }
                    _ => unreachable!("input message was validated above"),
                }

                render_renderer_process_frame(
                    session,
                    renderer,
                    dispatcher,
                    loader,
                    &html_video_players,
                    control_font,
                    width,
                    height,
                )?;
            }
        }
    }
}

pub(super) const RENDERER_NAVIGATION_SMOKE_HTML: &str = "<!doctype html><title>Katz Browser renderer test</title><h1>Renderer process frame</h1><button id=\"smoke-focus\">Focus target</button><div style=\"height: 1600px\">Scrollable page content</div><script src=\"/smoke.js\"></script>";
pub(super) const RENDERER_NAVIGATION_SMOKE_SCRIPT: &str =
    "document.documentElement.setAttribute('data-renderer-smoke', 'passed');";

pub(super) const RENDERER_COMPATIBILITY_HTML: &str = r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="/theme.css">
</head>
<body>
  <p id="status">pending</p>
  <div id="font-marker">MWMW Katz WOFF2 sample</div>
  <div id="css-marker"></div>
  <div id="script-marker"></div>
  <img id="image-marker" src="/marker.svg" width="64" height="64">
  <script src="/app.js"></script>
</body>
</html>"#;

pub(super) const RENDERER_COMPATIBILITY_CSS: &str = r#"
body {
    margin: 0;
}
#status {
    display: none;
}
@font-face {
    font-family: "Katz Compatibility";
    src: url("/font.woff2") format("woff2");
    font-display: swap;
}
#font-marker {
    display: block;
    width: 512px;
    height: 64px;
    margin: 0;
    padding: 0;
    background-color: #ffff00;
    color: #000000;
    font-family: "Katz Compatibility", sans-serif;
    font-size: 24px;
    line-height: 32px;
}
#css-marker {
    display: block;
    width: 120px;
    height: 80px;
    background-color: blue;
}
#script-marker {
    display: block;
    width: 120px;
    height: 80px;
    background-color: gray;
}
"#;

pub(super) const RENDERER_COMPATIBILITY_SCRIPT: &str = r#"
document.getElementById("status").textContent = "script-ran";
document.getElementById("script-marker").style.backgroundColor = "red";
"#;

pub(super) const RENDERER_COMPATIBILITY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 32 32"><rect width="32" height="32" fill="#00ff00"/></svg>"##;

pub(super) const RENDERER_COMPATIBILITY_FONT: &[u8] =
    include_bytes!("../../katz-layout/testdata/fonts/loremfile-sans.woff2");

pub(super) fn renderer_document_process_main() -> Result<(), Box<dyn Error>> {
    // Install Linux restrictions before the renderer announces readiness or
    // receives any document data from the browser process.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    katz_sandbox::apply_renderer_sandbox()?;

    let mut input = io::stdin();
    let mut output = io::stdout();

    write_message(
        &mut output,
        &IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 1,
            kind: IpcMessageKind::RendererHello {
                process_id: std::process::id(),
            },
        },
    )?;

    let ready = read_message(&mut input)?;
    if ready.request_id != 1 || ready.kind != IpcMessageKind::BrowserReady {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid browser-ready handshake",
        )
        .into());
    }

    let assigned = read_message(&mut input)?;
    let (document_context_id, document_url) = match assigned.kind {
        IpcMessageKind::DocumentContextAssigned {
            document_context_id,
            document_url,
        } if assigned.request_id == 0 => (document_context_id, document_url),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "renderer expected a document-context assignment",
            )
            .into());
        }
    };

    let parsed_url = Url::parse(&document_url)?;
    if !matches!(parsed_url.scheme(), "http" | "https")
        || parsed_url.host_str().is_none()
        || !parsed_url.username().is_empty()
        || parsed_url.password().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "assigned document URL must be a valid HTTP(S) URL",
        )
        .into());
    }

    let mut assembler = DocumentResponseAssembler::new(document_context_id)?;

    let document = loop {
        let message = read_message(&mut input)?;

        match assembler.push(message)? {
            DocumentTransferUpdate::Pending => {}
            DocumentTransferUpdate::Complete(document) => break document,
            DocumentTransferUpdate::Failed(failure) => {
                return Err(io::Error::other(format!(
                    "renderer document navigation failed: {failure:?}"
                ))
                .into());
            }
        }
    };

    if !document.content_type.starts_with("text/html") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer received a non-HTML document",
        )
        .into());
    }

    let body = String::from_utf8(document.body)?;
    let response = ScriptResourceResponse {
        body,
        content_type: document.content_type,
        final_url: Some(parsed_url.as_str().to_owned()),
    };

    // The loader takes ownership of the process pipes. Its reader thread
    // receives browser responses while the runtime executes external scripts.
    let ipc_loader = Rc::new(IpcResourceLoader::new(input, output, document_context_id)?);
    let lifecycle_loader = Rc::clone(&ipc_loader);

    let mut session = KatzBrowserSession::with_resource_loader(ipc_loader);
    let navigation = session.navigate_with_response(&parsed_url, response)?;

    // Ordinary websites may contain zero, one, or many external scripts.
    // Script failures are reported, but must not terminate the renderer
    // before it can present the document frame.
    for error in &navigation.scripts.errors {
        eprintln!("Renderer document script failed: {error:?}");
    }

    eprintln!(
        "Renderer document scripts: discovered={}, executed={}, errors={}",
        navigation.scripts.discovered,
        navigation.scripts.executed,
        navigation.scripts.errors.len(),
    );

    let viewport_width = 1024u32;
    let viewport_height = 768u32;

    let page_renderer = Renderer::from_font_bytes(
        include_bytes!("../../katz-image/assets/DejaVuSans.ttf").to_vec(),
    )?;
    let control_font = UiFont::from_bytes(
        &include_bytes!("../../katz-image/assets/DejaVuSans.ttf")[..],
        FontSettings::default(),
    )
    .map_err(|error| io::Error::other(format!("Could not load video controls font: {error:?}")))?;
    let mut input_dispatcher = RendererInputDispatcher::default();

    render_renderer_process_frame(
        &session,
        &page_renderer,
        &input_dispatcher,
        &lifecycle_loader,
        &HashMap::new(),
        &control_font,
        viewport_width,
        viewport_height,
    )?;

    lifecycle_loader
        .send_document_ready_to_commit()
        .map_err(|error| io::Error::other(format!("{error:?}")))?;

    let committed = lifecycle_loader
        .recv_control_timeout(Duration::from_secs(5))
        .map_err(|error| io::Error::other(format!("{error:?}")))?;

    match committed.kind {
        IpcMessageKind::DocumentContextCommitted {
            document_context_id: committed_id,
        } if committed.request_id == 0 && committed_id == document_context_id => {}
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "renderer received an invalid document commit",
            )
            .into());
        }
    }

    lifecycle_loader
        .commit_document_context(document_context_id)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;

    run_renderer_document_input_loop(
        &mut session,
        &page_renderer,
        &mut input_dispatcher,
        &lifecycle_loader,
        &control_font,
        document_context_id,
        viewport_width,
        viewport_height,
    )?;

    drop(session);
    drop(lifecycle_loader);

    Ok(())
}
