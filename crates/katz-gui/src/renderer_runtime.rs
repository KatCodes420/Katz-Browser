// Renderer child-process runtime and rendering loop.
// Shared parent-crate imports are kept explicit through this module boundary.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    io,
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel},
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
    DocumentResponseAssembler, DocumentTransferUpdate, HtmlVideoAudioStatus,
    HtmlVideoPlaybackCommand, IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind,
    MAX_IPC_HTML_VIDEO_NODES, MAX_IPC_RENDERER_FRAME_DIMENSION, MAX_IPC_RENDERER_FRAME_PIXELS,
    MAX_IPC_RESOURCE_BODY_BYTES, ResourceCredentialsMode, ResourceFetchMode,
    ResourceResponseAssembler, ResourceTransferUpdate, read_message, write_message,
};
use katz_layout::{LayoutOptions, LayoutTree, Rect};
use katz_media::{AudioFrame, MediaError, VideoFrame, WebmOpusDecoder, WebmVp9Decoder};
use katz_render::{RenderOptions, Renderer, ScrollOffset, VideoFrameView};
use url::Url;

const MAX_RENDERER_HTML_VIDEO_SOURCE_URL_BYTES: usize = 4 * 1024;
const MAX_RENDERER_VIDEO_DECODER_WORKERS: usize = 8;
const MAX_RENDERER_VIDEO_DECODED_FRAME_PIXELS: usize = 10 * 1024 * 1024;
const MAX_RENDERER_VIDEO_FRAME_MEMORY_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Default)]
struct RendererVideoWorkerCancellation(Arc<AtomicBool>);

impl RendererVideoWorkerCancellation {
    fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Shared limit on live VP9 and Opus decoder threads, including seek workers.
#[derive(Clone, Default)]
struct RendererVideoDecoderWorkerBudget(Arc<Mutex<usize>>);

struct RendererVideoDecoderWorkerPermit {
    budget: RendererVideoDecoderWorkerBudget,
}

impl RendererVideoDecoderWorkerBudget {
    fn try_reserve(&self) -> Result<RendererVideoDecoderWorkerPermit, String> {
        let mut active = self.0.lock().unwrap_or_else(|error| error.into_inner());

        if *active >= MAX_RENDERER_VIDEO_DECODER_WORKERS {
            return Err("HTML video decoder-worker budget exhausted".to_owned());
        }

        *active += 1;
        Ok(RendererVideoDecoderWorkerPermit {
            budget: self.clone(),
        })
    }

    #[cfg(test)]
    fn active_for_test(&self) -> usize {
        *self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl Drop for RendererVideoDecoderWorkerPermit {
    fn drop(&mut self) {
        let mut active = self
            .budget
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *active = active.saturating_sub(1);
    }
}

/// Accounts for converted frames retained by every player and decoder worker.
#[derive(Clone, Default)]
struct RendererVideoFrameBudget(Arc<Mutex<usize>>);

struct RendererVideoFrameReservation {
    budget: RendererVideoFrameBudget,
    bytes: usize,
}

impl RendererVideoFrameBudget {
    fn try_reserve(&self, bytes: usize) -> Result<RendererVideoFrameReservation, String> {
        let mut used = self.0.lock().unwrap_or_else(|error| error.into_inner());

        let next = used
            .checked_add(bytes)
            .ok_or_else(|| "HTML video decoded-frame budget overflow".to_owned())?;

        if next > MAX_RENDERER_VIDEO_FRAME_MEMORY_BYTES {
            return Err("aggregate HTML video decoded-frame memory budget exhausted".to_owned());
        }

        *used = next;
        Ok(RendererVideoFrameReservation {
            budget: self.clone(),
            bytes,
        })
    }

    #[cfg(test)]
    fn used_bytes_for_test(&self) -> usize {
        *self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

impl RendererVideoFrameReservation {
    /// Adjust the charge when a raw decoded frame becomes a retained pixel frame.
    fn resize_to(&mut self, bytes: usize) -> Result<(), String> {
        let mut used = self
            .budget
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        if bytes > self.bytes {
            let additional = bytes - self.bytes;
            let next = used
                .checked_add(additional)
                .ok_or_else(|| "HTML video decoded-frame budget overflow".to_owned())?;

            if next > MAX_RENDERER_VIDEO_FRAME_MEMORY_BYTES {
                return Err("aggregate HTML video decoded-frame memory budget exhausted".to_owned());
            }
            *used = next;
        } else {
            *used = used.saturating_sub(self.bytes - bytes);
        }

        self.bytes = bytes;
        Ok(())
    }
}

impl Drop for RendererVideoFrameReservation {
    fn drop(&mut self) {
        let mut used = self
            .budget
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *used = used.saturating_sub(self.bytes);
    }
}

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

fn enqueue_renderer_video_source(
    sources: &mut VecDeque<(usize, String, bool)>,
    node_index: usize,
    src: String,
    muted: bool,
) -> bool {
    if sources.len() >= MAX_IPC_HTML_VIDEO_NODES
        || src.len() > MAX_RENDERER_HTML_VIDEO_SOURCE_URL_BYTES
    {
        return false;
    }

    sources.push_back((node_index, src, muted));
    true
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

    let mut skipped_sources = 0usize;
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
                    if !enqueue_renderer_video_source(&mut sources, node_id.index(), src, muted) {
                        skipped_sources = skipped_sources.saturating_add(1);
                    }
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    if skipped_sources > 0 {
        eprintln!(
            "Renderer skipped {skipped_sources} HTML video source(s):              per-document source count or URL-size policy reached."
        );
    }

    sources
}

enum RendererAudioWorkerMessage {
    Frame {
        generation: u64,
        frame: AudioFrame,
    },
    Status {
        generation: u64,
        status: HtmlVideoAudioStatus,
        media_time_seconds: f64,
        playing: bool,
    },
    Failed {
        generation: u64,
        detail: String,
        media_time_seconds: f64,
        playing: bool,
    },
}

#[derive(Default)]
struct RendererAudioWorkerControl {
    paused: bool,
    pending_seek: Option<(f64, u64)>,
    stopped: bool,
}

/// Decodes remote WebM Opus in the isolated renderer.
///
/// The bounded frame channel keeps decoded memory finite. Pause and seek
/// controls are checked between packets; a seek advances the generation so
/// queued packets from the previous position can be discarded by the runtime.
struct RendererOpusAudioPlayback {
    receiver: Receiver<RendererAudioWorkerMessage>,
    control: Arc<(Mutex<RendererAudioWorkerControl>, Condvar)>,
    generation: u64,
    _worker: thread::JoinHandle<()>,
}

impl RendererOpusAudioPlayback {
    fn spawn(
        bytes: Arc<Vec<u8>>,
        start_seconds: f64,
        worker_budget: &RendererVideoDecoderWorkerBudget,
    ) -> Result<Self, String> {
        if !start_seconds.is_finite() || !(0.0..=86_400.0).contains(&start_seconds) {
            return Err("Initial Opus audio timestamp is outside policy.".to_owned());
        }

        let worker_permit = worker_budget.try_reserve()?;
        let (sender, receiver) = sync_channel(4);
        let control = Arc::new((
            Mutex::new(RendererAudioWorkerControl::default()),
            Condvar::new(),
        ));
        let worker_control = Arc::clone(&control);

        let worker = thread::Builder::new()
            .name("katz-renderer-opus-decoder".to_owned())
            .spawn(move || {
                let _worker_permit = worker_permit;
                decode_renderer_opus_audio(bytes, sender, worker_control, start_seconds, 1);
            })
            .map_err(|error| format!("Could not start isolated Opus decoder: {error}"))?;

        Ok(Self {
            receiver,
            control,
            generation: 1,
            _worker: worker,
        })
    }

    fn set_paused(&mut self, paused: bool) {
        let (lock, wake) = &*self.control;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        state.paused = paused;
        wake.notify_all();
    }

    fn seek(&mut self, target_seconds: f64) -> Result<(), String> {
        if !target_seconds.is_finite() || !(0.0..=86_400.0).contains(&target_seconds) {
            return Err("Opus seek timestamp is outside policy.".to_owned());
        }

        let generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| "Opus audio generation space exhausted.".to_owned())?;

        let (lock, wake) = &*self.control;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        if state.stopped {
            return Err("Opus audio worker has stopped.".to_owned());
        }

        state.pending_seek = Some((target_seconds, generation));
        self.generation = generation;
        wake.notify_all();
        Ok(())
    }

    fn is_current_generation(&self, generation: u64) -> bool {
        generation == self.generation
    }

    fn try_recv(&self) -> Result<RendererAudioWorkerMessage, TryRecvError> {
        self.receiver.try_recv()
    }
}

impl Drop for RendererOpusAudioPlayback {
    fn drop(&mut self) {
        let (lock, wake) = &*self.control;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        state.stopped = true;
        wake.notify_all();
        // The worker is detached on drop. Dropping its bounded receiver makes
        // a pending send fail and lets it exit without blocking the GUI thread.
    }
}

fn trim_renderer_audio_frame_to_start(frame: &mut AudioFrame, target: f64) -> bool {
    if !target.is_finite()
        || !(0.0..=86_400.0).contains(&target)
        || frame.sample_rate == 0
        || frame.channels == 0
        || frame.channels > 8
        || frame.samples.is_empty()
        || frame.samples.len() % frame.channels != 0
    {
        return false;
    }

    let frame_count = frame.samples.len() / frame.channels;
    let frame_start = frame
        .timestamp_seconds
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(target);

    if target <= frame_start {
        frame.timestamp_seconds = Some(frame_start);
        return true;
    }

    let frames_to_skip = ((target - frame_start) * f64::from(frame.sample_rate))
        .ceil()
        .clamp(0.0, frame_count as f64) as usize;

    if frames_to_skip >= frame_count {
        return false;
    }

    let samples_to_skip = frames_to_skip * frame.channels;
    frame.samples.drain(..samples_to_skip);
    frame.timestamp_seconds =
        Some(frame_start + frames_to_skip as f64 / f64::from(frame.sample_rate));
    !frame.samples.is_empty()
}

#[derive(Debug, PartialEq, Eq)]
enum RendererAudioWorkerSendResult {
    Sent,
    Interrupted,
    Stopped,
}

/// Send one decoded frame without trapping the decoder behind a full queue.
/// Pause waits for playback to resume; seek and stop interrupt the pending
/// frame so the worker can return to its control-state loop.
fn send_renderer_audio_worker_frame(
    sender: &SyncSender<RendererAudioWorkerMessage>,
    frame: AudioFrame,
    generation: u64,
    control: &Arc<(Mutex<RendererAudioWorkerControl>, Condvar)>,
) -> RendererAudioWorkerSendResult {
    let mut message = Some(RendererAudioWorkerMessage::Frame { generation, frame });

    loop {
        let (lock, wake) = &**control;
        let state = lock.lock().unwrap_or_else(|error| error.into_inner());

        if state.stopped {
            return RendererAudioWorkerSendResult::Stopped;
        }

        if state
            .pending_seek
            .is_some_and(|(_, pending_generation)| pending_generation > generation)
        {
            return RendererAudioWorkerSendResult::Interrupted;
        }

        if state.paused {
            let _state = wake
                .wait_while(state, |state| {
                    state.paused && state.pending_seek.is_none() && !state.stopped
                })
                .unwrap_or_else(|error| error.into_inner());
            continue;
        }

        // try_send is nonblocking. Holding the control lock across this call
        // prevents pause/seek from racing the decision to enqueue a frame.
        match sender.try_send(message.take().expect("pending PCM frame must exist")) {
            Ok(()) => return RendererAudioWorkerSendResult::Sent,
            Err(TrySendError::Full(returned)) => message = Some(returned),
            Err(TrySendError::Disconnected(_)) => {
                return RendererAudioWorkerSendResult::Stopped;
            }
        }

        drop(state);
        thread::sleep(Duration::from_millis(1));
    }
}

fn decode_renderer_opus_audio(
    bytes: Arc<Vec<u8>>,
    sender: SyncSender<RendererAudioWorkerMessage>,
    control: Arc<(Mutex<RendererAudioWorkerControl>, Condvar)>,
    initial_target: f64,
    initial_generation: u64,
) {
    let open_decoder = |bytes: &Arc<Vec<u8>>| WebmOpusDecoder::from_shared_bytes(Arc::clone(bytes));

    let mut target = initial_target;
    let mut generation = initial_generation;
    let mut last_media_time = initial_target;
    let mut ended = false;

    let mut decoder = match open_decoder(&bytes) {
        Ok(decoder) => decoder,
        Err(MediaError::Unsupported(_)) => {
            let _ = sender.send(RendererAudioWorkerMessage::Status {
                generation,
                status: HtmlVideoAudioStatus::Unavailable,
                media_time_seconds: initial_target,
                playing: true,
            });
            return;
        }
        Err(error) => {
            let _ = sender.send(RendererAudioWorkerMessage::Failed {
                generation,
                detail: error.to_string(),
                media_time_seconds: initial_target,
                playing: true,
            });
            return;
        }
    };

    loop {
        let (paused, seek, stopped) = {
            let (lock, wake) = &*control;
            let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());

            while (state.paused || ended) && state.pending_seek.is_none() && !state.stopped {
                state = wake.wait(state).unwrap_or_else(|error| error.into_inner());
            }

            (state.paused, state.pending_seek.take(), state.stopped)
        };

        if stopped {
            return;
        }

        if let Some((seek_seconds, seek_generation)) = seek {
            target = seek_seconds;
            generation = seek_generation;
            last_media_time = target;
            ended = false;

            decoder = match open_decoder(&bytes) {
                Ok(decoder) => decoder,
                Err(error) => {
                    let _ = sender.send(RendererAudioWorkerMessage::Failed {
                        generation,
                        detail: error.to_string(),
                        media_time_seconds: target,
                        playing: !paused,
                    });
                    return;
                }
            };
        }

        if paused {
            continue;
        }

        match decoder.next_frame() {
            Ok(Some(mut frame)) => {
                if !trim_renderer_audio_frame_to_start(&mut frame, target) {
                    continue;
                }

                let timestamp = frame.timestamp_seconds.unwrap_or(target);
                let frame_count = frame.samples.len() / frame.channels;
                let frame_end = timestamp + frame_count as f64 / f64::from(frame.sample_rate);

                if !timestamp.is_finite()
                    || !(0.0..=86_400.0).contains(&timestamp)
                    || !frame_end.is_finite()
                    || frame_end > 86_400.0
                {
                    let _ = sender.send(RendererAudioWorkerMessage::Failed {
                        generation,
                        detail: "Decoded Opus timestamp is outside policy.".to_owned(),
                        media_time_seconds: last_media_time,
                        playing: true,
                    });
                    return;
                }

                last_media_time = frame_end;

                match send_renderer_audio_worker_frame(&sender, frame, generation, &control) {
                    RendererAudioWorkerSendResult::Sent => {}
                    // The outer loop consumes the pending seek and advances
                    // the decoder generation before producing another frame.
                    RendererAudioWorkerSendResult::Interrupted => continue,
                    RendererAudioWorkerSendResult::Stopped => return,
                }
            }
            Ok(None) => {
                let playing = {
                    let (lock, _) = &*control;
                    let state = lock.lock().unwrap_or_else(|error| error.into_inner());
                    !state.paused
                };

                // Keep the worker alive at EOF. A later seek reopens the
                // decoder and resumes at the new generation.
                ended = true;
                let _ = sender.send(RendererAudioWorkerMessage::Status {
                    generation,
                    status: HtmlVideoAudioStatus::Ended,
                    media_time_seconds: last_media_time,
                    playing,
                });
            }
            Err(error) => {
                let (lock, _) = &*control;
                let state = lock.lock().unwrap_or_else(|error| error.into_inner());
                let _ = sender.send(RendererAudioWorkerMessage::Failed {
                    generation,
                    detail: error.to_string(),
                    media_time_seconds: last_media_time,
                    playing: !state.paused,
                });
                return;
            }
        }
    }
}

struct RendererDecodedVideoFrame {
    width: u32,
    height: u32,
    timestamp_seconds: Option<f64>,
    pixels: Vec<u32>,
    _reservation: RendererVideoFrameReservation,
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
    video_worker_cancellation: RendererVideoWorkerCancellation,
    current_frame: Option<RendererDecodedVideoFrame>,
    next_frame: Option<RendererDecodedVideoFrame>,
    source_bytes: Arc<Vec<u8>>,
    worker_budget: RendererVideoDecoderWorkerBudget,
    video_frame_budget: RendererVideoFrameBudget,
    audio: Option<RendererOpusAudioPlayback>,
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

impl Drop for RendererVideoPlayback {
    fn drop(&mut self) {
        self.video_worker_cancellation.cancel();
    }
}

impl RendererVideoPlayback {
    fn spawn_shared_bytes(
        bytes: Arc<Vec<u8>>,
        muted: bool,
        worker_budget: RendererVideoDecoderWorkerBudget,
        video_frame_budget: RendererVideoFrameBudget,
    ) -> Result<Self, Box<dyn Error>> {
        let worker_permit = worker_budget.try_reserve().map_err(io::Error::other)?;
        let (sender, receiver) = sync_channel(2);

        let worker_bytes = Arc::clone(&bytes);
        let worker_frame_budget = video_frame_budget.clone();
        let video_worker_cancellation = RendererVideoWorkerCancellation::default();
        let worker_cancellation = video_worker_cancellation.clone();
        thread::Builder::new()
            .name("katz-renderer-vp9-decoder".to_owned())
            .spawn(move || {
                let _worker_permit = worker_permit;
                decode_renderer_video(
                    worker_bytes,
                    sender,
                    None,
                    worker_frame_budget,
                    worker_cancellation,
                );
            })?;

        Ok(Self {
            receiver,
            video_worker_cancellation,
            current_frame: None,
            next_frame: None,
            source_bytes: bytes,
            worker_budget,
            video_frame_budget,
            audio: None,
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

    fn start_audio_worker(&mut self) -> Result<(), String> {
        if self.muted {
            return Ok(());
        }

        self.audio = Some(RendererOpusAudioPlayback::spawn(
            Arc::clone(&self.source_bytes),
            0.0,
            &self.worker_budget,
        )?);
        Ok(())
    }

    fn take_audio_worker_message(&self) -> Result<RendererAudioWorkerMessage, TryRecvError> {
        self.audio
            .as_ref()
            .ok_or(TryRecvError::Disconnected)?
            .try_recv()
    }

    fn is_current_audio_generation(&self, generation: u64) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|audio| audio.is_current_generation(generation))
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
        if let Some(audio) = self.audio.as_mut() {
            audio.set_paused(!playing);
        }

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
            if let Some(audio) = self.audio.as_mut() {
                audio.set_paused(!self.audio_clock_playing);
            }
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

        if let Some(audio) = self.audio.as_mut() {
            audio.set_paused(self.paused_at.is_some());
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

        let worker_permit = self.worker_budget.try_reserve()?;
        let bytes = Arc::clone(&self.source_bytes);
        let video_frame_budget = self.video_frame_budget.clone();
        let (sender, receiver) = sync_channel(2);
        let video_worker_cancellation = RendererVideoWorkerCancellation::default();
        let worker_cancellation = video_worker_cancellation.clone();
        thread::Builder::new()
            .name("katz-renderer-vp9-seek".to_owned())
            .spawn(move || {
                let _worker_permit = worker_permit;
                decode_renderer_video(
                    bytes,
                    sender,
                    Some(absolute_target),
                    video_frame_budget,
                    worker_cancellation,
                );
            })
            .map_err(|error| format!("Could not start video seek worker: {error}"))?;

        // Signal the old decoder before dropping its receiver. Dropping that
        // receiver also releases a worker blocked on its bounded frame queue.
        self.video_worker_cancellation.cancel();
        self.video_worker_cancellation = video_worker_cancellation;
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

        if let Some(audio) = self.audio.as_mut() {
            audio.seek(absolute_target)?;
            audio.set_paused(!resume_after_seek);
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

fn flush_renderer_opus_audio_events(
    loader: &IpcResourceLoader,
    players: &mut HashMap<usize, RendererVideoPlayback>,
) -> Result<bool, Box<dyn Error>> {
    let mut audio_changed = false;

    for (&node_index, playback) in players.iter_mut() {
        while let Ok(message) = playback.take_audio_worker_message() {
            match message {
                RendererAudioWorkerMessage::Frame { generation, frame } => {
                    if !playback.is_current_audio_generation(generation) {
                        continue;
                    }

                    let Some(timestamp) = frame
                        .timestamp_seconds
                        .filter(|value| value.is_finite() && (0.0..=86_400.0).contains(value))
                    else {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "child Opus decoder produced an invalid PCM timestamp",
                        )
                        .into());
                    };

                    let channels = u8::try_from(frame.channels).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "child Opus decoder produced an invalid channel count",
                        )
                    })?;
                    let timestamp_micros = (timestamp * 1_000_000.0).round() as u64;

                    loader
                        .send_html_video_pcm_frame(
                            node_index,
                            frame.sample_rate,
                            channels,
                            timestamp_micros,
                            &frame.samples,
                        )
                        .map_err(|error| {
                            io::Error::other(format!(
                                "could not send decoded HTML video PCM to the audio host: {error:?}"
                            ))
                        })?;
                    audio_changed = true;
                }
                RendererAudioWorkerMessage::Status {
                    generation,
                    status,
                    media_time_seconds,
                    playing,
                } => {
                    if !playback.is_current_audio_generation(generation) {
                        continue;
                    }

                    loader
                        .send_html_video_audio_status(
                            node_index,
                            status,
                            media_time_seconds,
                            playing,
                        )
                        .map_err(|error| {
                            io::Error::other(format!(
                                "could not send HTML video audio status: {error:?}"
                            ))
                        })?;
                }
                RendererAudioWorkerMessage::Failed {
                    generation,
                    detail,
                    media_time_seconds,
                    playing,
                } => {
                    if !playback.is_current_audio_generation(generation) {
                        continue;
                    }

                    eprintln!(
                        "Renderer HTML video Opus decode failed for DOM node {node_index}: {detail}"
                    );
                    loader
                        .send_html_video_audio_status(
                            node_index,
                            HtmlVideoAudioStatus::Unavailable,
                            media_time_seconds,
                            playing,
                        )
                        .map_err(|error| {
                            io::Error::other(format!(
                                "could not report unavailable HTML video audio: {error:?}"
                            ))
                        })?;
                }
            }
        }
    }

    Ok(audio_changed)
}

fn renderer_video_frame_bytes(frame: &VideoFrame) -> Result<usize, String> {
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
        || pixel_count > MAX_RENDERER_VIDEO_DECODED_FRAME_PIXELS
        || frame.rgba.len() != expected_bytes
    {
        return Err(
            "Decoded renderer video frame exceeds dimension, pixel, or buffer policy.".to_owned(),
        );
    }

    Ok(expected_bytes)
}

fn decode_renderer_video(
    bytes: Arc<Vec<u8>>,
    sender: SyncSender<RendererVideoWorkerMessage>,
    target_timestamp_seconds: Option<f64>,
    frame_budget: RendererVideoFrameBudget,
    cancellation: RendererVideoWorkerCancellation,
) {
    if cancellation.is_cancelled() {
        return;
    }

    let result = (|| -> Result<(), String> {
        let mut decoder = WebmVp9Decoder::from_shared_bytes_with_pixel_limit(
            bytes,
            MAX_RENDERER_VIDEO_DECODED_FRAME_PIXELS as u64,
        )
        .map_err(|error| error.to_string())?;

        if cancellation.is_cancelled() {
            return Ok(());
        }

        sender
            .send(RendererVideoWorkerMessage::Duration(
                decoder.duration_seconds(),
            ))
            .map_err(|_| "Renderer video playback receiver was closed.".to_owned())?;

        // Seeking past the final frame keeps only one raw frame, with its
        // memory charged until it is either converted or discarded.
        let mut last_before_target: Option<(VideoFrame, RendererVideoFrameReservation)> = None;
        let mut reached_target = false;

        loop {
            if cancellation.is_cancelled() {
                return Ok(());
            }

            let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? else {
                break;
            };

            // A packet already in progress may finish after cancellation.
            // Discard it before reserving memory or publishing a stale frame.
            if cancellation.is_cancelled() {
                return Ok(());
            }

            let before_target = target_timestamp_seconds.is_some_and(|target| {
                frame
                    .timestamp_seconds()
                    .is_some_and(|timestamp| timestamp < target)
            });

            if before_target {
                drop(last_before_target.take());
                let raw_bytes = renderer_video_frame_bytes(&frame)?;
                let reservation = frame_budget.try_reserve(raw_bytes)?;
                last_before_target = Some((frame, reservation));
                continue;
            }

            // The retained pre-seek frame is no longer needed once a frame at
            // or after the target is found.
            drop(last_before_target.take());
            send_renderer_decoded_frame(&sender, frame, &frame_budget, None)?;
            reached_target = true;
        }

        if cancellation.is_cancelled() {
            return Ok(());
        }

        if !reached_target {
            if let Some((frame, reservation)) = last_before_target {
                send_renderer_decoded_frame(&sender, frame, &frame_budget, Some(reservation))?;
            }
        }

        Ok(())
    })();

    if cancellation.is_cancelled() {
        return;
    }

    let terminal = match result {
        Ok(()) => RendererVideoWorkerMessage::Finished,
        Err(error) => RendererVideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(terminal);
}

fn send_renderer_decoded_frame(
    sender: &SyncSender<RendererVideoWorkerMessage>,
    frame: VideoFrame,
    frame_budget: &RendererVideoFrameBudget,
    existing_reservation: Option<RendererVideoFrameReservation>,
) -> Result<(), String> {
    let width = frame.width;
    let height = frame.height;
    let expected_bytes = renderer_video_frame_bytes(&frame)?;

    // During conversion both the decoder's RGBA buffer and the retained u32
    // pixel buffer coexist. Account for both, then release the RGBA portion.
    let conversion_peak_bytes = expected_bytes
        .checked_mul(2)
        .ok_or_else(|| "Decoded renderer video conversion size overflow.".to_owned())?;

    let mut reservation = match existing_reservation {
        Some(mut reservation) => {
            reservation.resize_to(conversion_peak_bytes)?;
            reservation
        }
        None => frame_budget.try_reserve(conversion_peak_bytes)?,
    };

    let pixel_count = expected_bytes / std::mem::size_of::<u32>();
    let mut pixels = Vec::with_capacity(pixel_count);
    for rgba in frame.rgba.chunks_exact(4) {
        pixels.push((u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]));
    }

    let timestamp_seconds = frame
        .timestamp_seconds()
        .filter(|seconds| seconds.is_finite());

    drop(frame);
    reservation.resize_to(expected_bytes)?;

    sender
        .send(RendererVideoWorkerMessage::Frame(
            RendererDecodedVideoFrame {
                width,
                height,
                timestamp_seconds,
                pixels,
                _reservation: reservation,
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
    let video_decoder_worker_budget = RendererVideoDecoderWorkerBudget::default();
    let video_frame_budget = RendererVideoFrameBudget::default();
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

            match RendererVideoPlayback::spawn_shared_bytes(
                Arc::new(resource.body),
                muted,
                video_decoder_worker_budget.clone(),
                video_frame_budget.clone(),
            ) {
                Ok(mut playback) => {
                    if let Err(error) = playback.start_audio_worker() {
                        eprintln!(
                            "Renderer could not start HTML video Opus worker for DOM node {node_index}: {error}"
                        );
                        if !muted {
                            loader
                                .send_html_video_audio_status(
                                    node_index,
                                    HtmlVideoAudioStatus::Unavailable,
                                    0.0,
                                    true,
                                )
                                .map_err(|status_error| {
                                    io::Error::other(format!(
                                        "could not report unavailable HTML video audio: {status_error:?}"
                                    ))
                                })?;
                        }
                    }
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

        flush_renderer_opus_audio_events(loader, &mut html_video_players)?;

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

#[cfg(test)]
mod renderer_video_resource_budget_tests {
    use super::*;

    #[test]
    fn source_admission_stops_at_document_limit_and_url_size_limit() {
        let mut sources = VecDeque::new();

        for node_index in 0..MAX_IPC_HTML_VIDEO_NODES {
            assert!(enqueue_renderer_video_source(
                &mut sources,
                node_index,
                format!("https://example.test/{node_index}.webm"),
                false,
            ));
        }

        assert_eq!(sources.len(), MAX_IPC_HTML_VIDEO_NODES);
        assert!(!enqueue_renderer_video_source(
            &mut sources,
            99,
            "https://example.test/extra.webm".to_owned(),
            false,
        ));
        assert_eq!(sources.len(), MAX_IPC_HTML_VIDEO_NODES);

        let mut empty = VecDeque::new();
        assert!(!enqueue_renderer_video_source(
            &mut empty,
            100,
            "x".repeat(MAX_RENDERER_HTML_VIDEO_SOURCE_URL_BYTES + 1),
            false,
        ));
        assert!(empty.is_empty());
    }

    #[test]
    fn decoder_worker_budget_caps_live_workers_and_releases_permits() {
        let budget = RendererVideoDecoderWorkerBudget::default();
        let mut permits = Vec::new();

        for _ in 0..MAX_RENDERER_VIDEO_DECODER_WORKERS {
            permits.push(budget.try_reserve().unwrap());
        }

        assert_eq!(budget.active_for_test(), MAX_RENDERER_VIDEO_DECODER_WORKERS);
        assert!(budget.try_reserve().is_err());

        drop(permits.pop());
        assert_eq!(
            budget.active_for_test(),
            MAX_RENDERER_VIDEO_DECODER_WORKERS - 1
        );

        permits.push(budget.try_reserve().unwrap());
        assert_eq!(budget.active_for_test(), MAX_RENDERER_VIDEO_DECODER_WORKERS);

        drop(permits);
        assert_eq!(budget.active_for_test(), 0);
    }

    #[test]
    fn decoded_frame_budget_accounts_for_growth_and_releases_on_drop() {
        let budget = RendererVideoFrameBudget::default();
        let mut first = budget.try_reserve(16).unwrap();

        assert_eq!(budget.used_bytes_for_test(), 16);
        first.resize_to(32).unwrap();
        assert_eq!(budget.used_bytes_for_test(), 32);

        let remaining = MAX_RENDERER_VIDEO_FRAME_MEMORY_BYTES - 32;
        let second = budget.try_reserve(remaining).unwrap();

        assert_eq!(
            budget.used_bytes_for_test(),
            MAX_RENDERER_VIDEO_FRAME_MEMORY_BYTES
        );
        assert!(budget.try_reserve(1).is_err());

        drop(first);
        assert_eq!(budget.used_bytes_for_test(), remaining);

        drop(second);
        assert_eq!(budget.used_bytes_for_test(), 0);
    }
}

#[cfg(test)]
mod renderer_audio_worker_backpressure_tests {
    use super::*;

    fn test_frame() -> AudioFrame {
        AudioFrame {
            sample_rate: 48_000,
            channels: 2,
            timestamp_seconds: Some(0.0),
            samples: vec![0.25, -0.25],
        }
    }

    #[test]
    fn full_pcm_queue_is_interrupted_by_a_new_seek() {
        let (sender, receiver) = sync_channel(1);
        assert!(
            sender
                .try_send(RendererAudioWorkerMessage::Frame {
                    generation: 1,
                    frame: test_frame(),
                })
                .is_ok()
        );

        let control = Arc::new((
            Mutex::new(RendererAudioWorkerControl::default()),
            Condvar::new(),
        ));
        let worker_control = Arc::clone(&control);
        let worker_sender = sender.clone();
        let (started_sender, started_receiver) = std::sync::mpsc::channel();

        let worker = thread::spawn(move || {
            let _ = started_sender.send(());
            send_renderer_audio_worker_frame(&worker_sender, test_frame(), 1, &worker_control)
        });

        started_receiver.recv().unwrap();
        thread::sleep(Duration::from_millis(10));

        {
            let (lock, wake) = &*control;
            let mut state = lock.lock().unwrap();
            state.pending_seek = Some((12.0, 2));
            wake.notify_all();
        }

        assert_eq!(
            worker.join().unwrap(),
            RendererAudioWorkerSendResult::Interrupted
        );

        assert!(matches!(
            receiver.try_recv(),
            Ok(RendererAudioWorkerMessage::Frame { generation: 1, .. })
        ));
    }

    #[test]
    fn paused_pcm_worker_waits_until_resumed() {
        let (sender, receiver) = sync_channel(1);
        let control = Arc::new((
            Mutex::new(RendererAudioWorkerControl {
                paused: true,
                ..RendererAudioWorkerControl::default()
            }),
            Condvar::new(),
        ));

        let worker_control = Arc::clone(&control);
        let (started_sender, started_receiver) = std::sync::mpsc::channel();

        let worker = thread::spawn(move || {
            let _ = started_sender.send(());
            send_renderer_audio_worker_frame(&sender, test_frame(), 1, &worker_control)
        });

        started_receiver.recv().unwrap();
        thread::sleep(Duration::from_millis(10));

        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        {
            let (lock, wake) = &*control;
            let mut state = lock.lock().unwrap();
            state.paused = false;
            wake.notify_all();
        }

        assert_eq!(worker.join().unwrap(), RendererAudioWorkerSendResult::Sent);
        assert!(matches!(
            receiver.try_recv(),
            Ok(RendererAudioWorkerMessage::Frame { generation: 1, .. })
        ));
    }

    #[test]
    fn stopped_pcm_worker_does_not_wait_for_queue_capacity() {
        let (sender, _receiver) = sync_channel(1);
        assert!(
            sender
                .try_send(RendererAudioWorkerMessage::Frame {
                    generation: 1,
                    frame: test_frame(),
                })
                .is_ok()
        );

        let control = Arc::new((
            Mutex::new(RendererAudioWorkerControl {
                stopped: true,
                ..RendererAudioWorkerControl::default()
            }),
            Condvar::new(),
        ));

        assert_eq!(
            send_renderer_audio_worker_frame(&sender, test_frame(), 1, &control),
            RendererAudioWorkerSendResult::Stopped
        );
    }
}

#[cfg(test)]
mod renderer_audio_worker_lifecycle_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn seek_invalidates_old_generation_and_drop_wakes_worker() {
        let (_sender, receiver) = sync_channel::<RendererAudioWorkerMessage>(4);

        let control = Arc::new((
            Mutex::new(RendererAudioWorkerControl::default()),
            Condvar::new(),
        ));
        let worker_control = Arc::clone(&control);
        let worker_exited = Arc::new(AtomicBool::new(false));
        let worker_exit_signal = Arc::clone(&worker_exited);

        // Model the decoder's wait loop so that worker shutdown is verified
        // deterministically without decoding media or requiring an audio device.
        let worker = thread::Builder::new()
            .name("katz-renderer-audio-lifecycle-test".to_owned())
            .spawn(move || {
                let (lock, wake) = &*worker_control;
                let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());

                while !state.stopped {
                    state = wake.wait(state).unwrap_or_else(|error| error.into_inner());
                }

                worker_exit_signal.store(true, Ordering::Release);
            })
            .unwrap();

        let mut playback = RendererOpusAudioPlayback {
            receiver,
            control: Arc::clone(&control),
            generation: 1,
            _worker: worker,
        };

        assert!(playback.is_current_generation(1));

        playback.set_paused(true);
        playback.seek(0.25).unwrap();

        assert!(!playback.is_current_generation(1));
        assert!(playback.is_current_generation(2));

        {
            let (lock, _) = &*control;
            let state = lock.lock().unwrap_or_else(|error| error.into_inner());
            assert_eq!(state.pending_seek, Some((0.25, 2)));
            assert!(!state.stopped);
        }

        drop(playback);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker_exited.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::yield_now();
        }

        assert!(
            worker_exited.load(Ordering::Acquire),
            "dropping playback must signal and wake its waiting worker"
        );

        let (lock, _) = &*control;
        assert!(
            lock.lock()
                .unwrap_or_else(|error| error.into_inner())
                .stopped
        );
    }

    #[test]
    fn opus_worker_can_seek_after_end_of_stream() {
        const FIXTURE: &[u8] = include_bytes!("../../katz-media/tests/fixtures/tiny-vp9-opus.webm");

        let budget = RendererVideoDecoderWorkerBudget::default();
        let mut playback =
            RendererOpusAudioPlayback::spawn(Arc::new(FIXTURE.to_vec()), 0.0, &budget)
                .expect("combined VP9/Opus fixture should start");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut reached_end = false;

        while Instant::now() < deadline {
            loop {
                match playback.try_recv() {
                    Ok(RendererAudioWorkerMessage::Status {
                        generation: 1,
                        status: HtmlVideoAudioStatus::Ended,
                        ..
                    }) => reached_end = true,
                    Ok(_) => {}
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }

            if reached_end {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        assert!(reached_end, "Opus worker should report end of stream");

        playback
            .seek(0.0)
            .expect("seek after end of stream should be accepted");

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received_new_generation_frame = false;

        while Instant::now() < deadline {
            loop {
                match playback.try_recv() {
                    Ok(RendererAudioWorkerMessage::Frame { generation: 2, .. }) => {
                        received_new_generation_frame = true;
                    }
                    Ok(_) => {}
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }

            if received_new_generation_frame {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }

        assert!(
            received_new_generation_frame,
            "seeking after EOF must produce PCM from the new generation"
        );

        drop(playback);

        let deadline = Instant::now() + Duration::from_secs(2);
        while budget.active_for_test() != 0 && Instant::now() < deadline {
            thread::yield_now();
        }

        assert_eq!(
            budget.active_for_test(),
            0,
            "dropping playback must release the decoder worker permit"
        );
    }
}

#[cfg(test)]
mod renderer_video_worker_lifecycle_tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../katz-media/tests/fixtures/tiny-vp9.webm");

    fn wait_for_worker_budget(budget: &RendererVideoDecoderWorkerBudget, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while budget.active_for_test() != expected && Instant::now() < deadline {
            thread::yield_now();
        }
        assert_eq!(budget.active_for_test(), expected);
    }

    #[test]
    fn dropping_video_playback_cancels_worker_and_releases_permit() {
        let worker_budget = RendererVideoDecoderWorkerBudget::default();
        let frame_budget = RendererVideoFrameBudget::default();

        let playback = RendererVideoPlayback::spawn_shared_bytes(
            Arc::new(FIXTURE.to_vec()),
            true,
            worker_budget.clone(),
            frame_budget,
        )
        .expect("VP9 fixture should start");

        assert_eq!(worker_budget.active_for_test(), 1);
        drop(playback);
        wait_for_worker_budget(&worker_budget, 0);
    }

    #[test]
    fn repeated_video_seeks_cancel_superseded_workers() {
        let worker_budget = RendererVideoDecoderWorkerBudget::default();
        let frame_budget = RendererVideoFrameBudget::default();

        let mut playback = RendererVideoPlayback::spawn_shared_bytes(
            Arc::new(FIXTURE.to_vec()),
            true,
            worker_budget.clone(),
            frame_budget,
        )
        .expect("VP9 fixture should start");

        // A known duration lets the test exercise the same seek path used by
        // the renderer without depending on wall-clock playback.
        playback.duration_seconds = Some(2.0);

        for _ in 0..16 {
            playback
                .seek_to_seconds(0.0, Instant::now(), false)
                .expect("replacement seek worker should start");

            // The previous worker must observe cancellation and release its
            // permit before the next iteration starts another worker.
            let deadline = Instant::now() + Duration::from_secs(2);
            while worker_budget.active_for_test() > 1 && Instant::now() < deadline {
                thread::yield_now();
            }
            assert!(
                worker_budget.active_for_test() <= 1,
                "superseded video decoder workers must not accumulate"
            );
        }

        drop(playback);
        wait_for_worker_budget(&worker_budget, 0);
    }
}
