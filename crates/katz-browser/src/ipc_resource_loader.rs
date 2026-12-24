//! Renderer-side resource transport over the browser-owned IPC connection.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    io::{self, Read, Write},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use katz_core::{
    ScriptResourceCredentialsMode, ScriptResourceError, ScriptResourceFetchCompletion,
    ScriptResourceFetchOptions, ScriptResourceFetchResponse, ScriptResourceLoader,
    ScriptResourceRequest, ScriptResourceRequestMode, ScriptResourceResponse,
};
use katz_ipc::{
    AssembledResourceResponse, HtmlVideoAudioStatus, HtmlVideoPlaybackCommand,
    IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind, MAX_IPC_HTML_VIDEO_TIME_MICROS,
    MAX_IPC_INPUT_WHEEL_DELTA, MAX_IPC_RESOURCE_BODY_BYTES, MAX_IPC_RESOURCE_URL_BYTES,
    ResourceCredentialsMode, ResourceErrorKind, ResourceFetchMode, ResourceResponseAssembler,
    ResourceTransferUpdate, read_message, write_message, write_renderer_audio_frame,
    write_renderer_frame,
};
use katz_net::{BinaryResourceFetchResponse, BinaryResourceResponse, BrowserResourceLoader};
use url::Url;

const CONTROL_QUEUE_CAPACITY: usize = 256;
const MAX_PENDING_RESOURCE_REQUESTS_PER_DOCUMENT: usize = 8;

fn allocate_monotonic_id(counter: &AtomicU64) -> Option<u64> {
    let mut current = counter.load(Ordering::Acquire);
    loop {
        let next = current.checked_add(1)?;
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(current),
            Err(observed) => current = observed,
        }
    }
}

struct ControlInboxState {
    messages: VecDeque<IpcMessage>,
    closed: bool,
}

/// Bounded, nonblocking delivery of browser control messages.
///
/// Consecutive pointer movements, compatible wheel events, and repeated
/// keyboard notifications are coalesced. Under pressure, expendable pointer
/// and key-repeat events may be discarded to preserve real input transitions.
struct ControlInbox {
    state: Mutex<ControlInboxState>,
    available: Condvar,
}

impl ControlInbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(ControlInboxState {
                messages: VecDeque::with_capacity(CONTROL_QUEUE_CAPACITY),
                closed: false,
            }),
            available: Condvar::new(),
        }
    }

    /// Enqueue a control message without blocking the IPC reader.
    ///
    /// Returns false only when the queue is full of non-coalescible messages
    /// or its state cannot be accessed safely.
    fn push(&self, message: IpcMessage) -> bool {
        let is_pointer_move = matches!(&message.kind, IpcMessageKind::BrowserPointerMove { .. });
        let is_wheel = matches!(&message.kind, IpcMessageKind::BrowserWheel { .. });
        let is_key_repeat = matches!(
            &message.kind,
            IpcMessageKind::BrowserKeyboardEvent {
                pressed: true,
                repeat: true,
                ..
            }
        );

        let Ok(mut state) = self.state.lock() else {
            return false;
        };

        if state.closed {
            return false;
        }

        if is_pointer_move {
            if let Some(last) = state.messages.back_mut() {
                if let (
                    IpcMessageKind::BrowserPointerMove {
                        document_context_id: queued_context,
                        ..
                    },
                    IpcMessageKind::BrowserPointerMove {
                        document_context_id: incoming_context,
                        ..
                    },
                ) = (&last.kind, &message.kind)
                {
                    if queued_context == incoming_context {
                        *last = message;
                        self.available.notify_one();
                        return true;
                    }
                }
            }
        }

        // Consecutive wheel events at the same position can be combined
        // without changing their target or ordering. Keep the aggregate
        // within the IPC delta limit so it remains a valid input message.
        if let Some(last) = state.messages.back_mut() {
            if let (
                IpcMessageKind::BrowserWheel {
                    document_context_id: queued_context,
                    client_x: queued_x,
                    client_y: queued_y,
                    delta_x: queued_delta_x,
                    delta_y: queued_delta_y,
                },
                IpcMessageKind::BrowserWheel {
                    document_context_id: incoming_context,
                    client_x: incoming_x,
                    client_y: incoming_y,
                    delta_x: incoming_delta_x,
                    delta_y: incoming_delta_y,
                },
            ) = (&mut last.kind, &message.kind)
            {
                let combined_delta_x = *queued_delta_x + *incoming_delta_x;
                let combined_delta_y = *queued_delta_y + *incoming_delta_y;

                if *queued_context == *incoming_context
                    && *queued_x == *incoming_x
                    && *queued_y == *incoming_y
                    && combined_delta_x.is_finite()
                    && combined_delta_y.is_finite()
                    && combined_delta_x.abs() <= MAX_IPC_INPUT_WHEEL_DELTA
                    && combined_delta_y.abs() <= MAX_IPC_INPUT_WHEEL_DELTA
                {
                    *queued_delta_x = combined_delta_x;
                    *queued_delta_y = combined_delta_y;
                    self.available.notify_one();
                    return true;
                }
            }
        }

        // Consecutive notifications for the same held key are redundant
        // while queued. Keep one copy, preserving the original queue position.
        if let Some(last) = state.messages.back_mut() {
            if let (
                IpcMessageKind::BrowserKeyboardEvent {
                    document_context_id: queued_context,
                    key: queued_key,
                    code: queued_code,
                    pressed: true,
                    repeat: true,
                    modifiers: queued_modifiers,
                    text: queued_text,
                },
                IpcMessageKind::BrowserKeyboardEvent {
                    document_context_id: incoming_context,
                    key: incoming_key,
                    code: incoming_code,
                    pressed: true,
                    repeat: true,
                    modifiers: incoming_modifiers,
                    text: incoming_text,
                },
            ) = (&last.kind, &message.kind)
            {
                if queued_context == incoming_context
                    && queued_key == incoming_key
                    && queued_code == incoming_code
                    && queued_modifiers == incoming_modifiers
                    && queued_text == incoming_text
                {
                    *last = message;
                    self.available.notify_one();
                    return true;
                }
            }
        }

        if state.messages.len() >= CONTROL_QUEUE_CAPACITY {
            // Key-repeat notifications and pointer positions are expendable;
            // dropping either must never disconnect a healthy IPC stream.
            if is_pointer_move || is_key_repeat {
                // Wheel deltas and pointer positions are transient input.
                // Never close the IPC connection just because a burst of
                // important keyboard or button transitions filled the queue.
                return true;
            }

            // Preserve real key transitions and other important controls by
            // evicting an older repeat before evicting pointer-position state.
            let oldest_repeat = state.messages.iter().position(|queued| {
                matches!(
                    &queued.kind,
                    IpcMessageKind::BrowserKeyboardEvent {
                        pressed: true,
                        repeat: true,
                        ..
                    }
                )
            });
            let oldest_pointer = state.messages.iter().position(|queued| {
                matches!(&queued.kind, IpcMessageKind::BrowserPointerMove { .. })
            });
            let oldest_wheel = state
                .messages
                .iter()
                .position(|queued| matches!(&queued.kind, IpcMessageKind::BrowserWheel { .. }));
            let oldest_same_key = match &message.kind {
                IpcMessageKind::BrowserKeyboardEvent {
                    document_context_id: incoming_context,
                    key: incoming_key,
                    code: incoming_code,
                    modifiers: incoming_modifiers,
                    ..
                } => state.messages.iter().position(|queued| {
                    matches!(
                        &queued.kind,
                        IpcMessageKind::BrowserKeyboardEvent {
                            document_context_id: queued_context,
                            key: queued_key,
                            code: queued_code,
                            modifiers: queued_modifiers,
                            ..
                        } if queued_context == incoming_context
                            && queued_key == incoming_key
                            && queued_code == incoming_code
                            && queued_modifiers == incoming_modifiers
                    )
                }),
                _ => None,
            };

            // Preserve the newest transition when a single held key floods
            // the bounded queue. Only supersede an older transition for the
            // same document, physical key and modifier state.
            if let Some(index) = oldest_repeat
                .or(oldest_pointer)
                .or(oldest_wheel)
                .or(oldest_same_key)
            {
                state.messages.remove(index);
            } else if is_wheel {
                // Preserve queued keyboard and button transitions when no
                // expendable event can be evicted.
                return true;
            } else {
                let queued_count = state.messages.len();
                let keyboard_count = state
                    .messages
                    .iter()
                    .filter(|queued| {
                        matches!(&queued.kind, IpcMessageKind::BrowserKeyboardEvent { .. })
                    })
                    .count();
                let wheel_count = state
                    .messages
                    .iter()
                    .filter(|queued| matches!(&queued.kind, IpcMessageKind::BrowserWheel { .. }))
                    .count();
                let pointer_count = state
                    .messages
                    .iter()
                    .filter(|queued| {
                        matches!(&queued.kind, IpcMessageKind::BrowserPointerMove { .. })
                    })
                    .count();

                eprintln!(
                    "Renderer IPC queue saturated: incoming={:?}, queued={queued_count}, keyboard={keyboard_count}, wheel={wheel_count}, pointer={pointer_count}",
                    message.kind
                );
                return false;
            }
        }

        state.messages.push_back(message);
        self.available.notify_one();
        true
    }

    fn try_recv(&self) -> Result<Option<IpcMessage>, ScriptResourceError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ipc_failed("control inbox lock was poisoned"))?;

        if let Some(message) = state.messages.pop_front() {
            return Ok(Some(message));
        }

        if state.closed {
            return Err(ipc_failed("browser IPC connection closed"));
        }

        Ok(None)
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<IpcMessage, ScriptResourceError> {
        let state = self
            .state
            .lock()
            .map_err(|_| ipc_failed("control inbox lock was poisoned"))?;

        let (mut state, _) = self
            .available
            .wait_timeout_while(state, timeout, |state| {
                state.messages.is_empty() && !state.closed
            })
            .map_err(|_| ipc_failed("control inbox lock was poisoned"))?;

        if let Some(message) = state.messages.pop_front() {
            return Ok(message);
        }

        if state.closed {
            return Err(ipc_failed("browser IPC connection closed"));
        }

        Err(ipc_failed(
            "timed out waiting for a browser control message",
        ))
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            self.available.notify_all();
        }
    }
}
const RESOURCE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

type FetchResult = Result<AssembledResourceResponse, ScriptResourceError>;
type FetchCallback = Box<dyn FnOnce(FetchResult) + Send + 'static>;

struct PendingResponse {
    document_context_id: [u8; 16],
    assembler: ResourceResponseAssembler,
    completion: Option<FetchCallback>,
    /// A navigation transition revoked this request. Keep its assembler until
    /// cancellation or an in-flight response is drained, but never deliver it.
    cancelled: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RendererDocumentContexts {
    active: Option<[u8; 16]>,
    provisional: Option<[u8; 16]>,
    resource: Option<[u8; 16]>,
}

impl RendererDocumentContexts {
    fn new(initial: [u8; 16]) -> Option<Self> {
        (initial != [0; 16]).then_some(Self {
            active: None,
            provisional: Some(initial),
            resource: Some(initial),
        })
    }

    fn prepare(&mut self, candidate: [u8; 16]) -> bool {
        if candidate == [0; 16] || self.active == Some(candidate) || self.provisional.is_some() {
            return false;
        }

        self.provisional = Some(candidate);
        self.resource = Some(candidate);
        true
    }

    fn commit(&mut self, candidate: [u8; 16]) -> bool {
        if self.provisional != Some(candidate) {
            return false;
        }

        self.active = Some(candidate);
        self.provisional = None;
        self.resource = Some(candidate);
        true
    }

    fn abort(&mut self, candidate: [u8; 16]) -> bool {
        if self.provisional != Some(candidate) {
            return false;
        }

        self.provisional = None;
        self.resource = self.active;
        true
    }

    fn accepts_input(&self, context_id: [u8; 16]) -> bool {
        self.active == Some(context_id)
    }

    fn accepts_incoming_input(&self, context_id: [u8; 16]) -> bool {
        self.active == Some(context_id) || self.provisional == Some(context_id)
    }

    fn resource_context_id(&self) -> Option<[u8; 16]> {
        self.resource
    }
}

struct Shared {
    writer: Mutex<Box<dyn Write + Send>>,
    pending: Mutex<HashMap<u64, PendingResponse>>,
    next_request_id: AtomicU64,
    next_frame_id: AtomicU64,
    next_audio_frame_id: AtomicU64,
    document_contexts: Mutex<RendererDocumentContexts>,
    closed: AtomicBool,
    shutdown_acknowledged: Mutex<bool>,
    control_inbox: Arc<ControlInbox>,
}

/// Renderer-side client for browser-owned resource loading.
///
/// The reader thread demultiplexes resource responses and forwards unrelated
/// control messages to the renderer's runtime thread.
#[derive(Clone)]
pub struct IpcResourceLoader {
    shared: Arc<Shared>,
    control_inbox: Arc<ControlInbox>,
}

impl fmt::Debug for IpcResourceLoader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IpcResourceLoader")
            .field("document_contexts", &"<browser-issued>")
            .field("closed", &self.shared.closed.load(Ordering::Acquire))
            .finish()
    }
}

impl IpcResourceLoader {
    /// Start a resource client on an established renderer IPC connection.
    ///
    /// The caller must complete the renderer handshake and receive the
    /// browser-issued document context before constructing this client.
    pub fn new<R, W>(reader: R, writer: W, document_context_id: [u8; 16]) -> io::Result<Self>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let document_contexts =
            RendererDocumentContexts::new(document_context_id).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "document context ID must not be zero",
                )
            })?;

        let control_inbox = Arc::new(ControlInbox::new());

        let shared = Arc::new(Shared {
            writer: Mutex::new(Box::new(writer)),
            pending: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            next_frame_id: AtomicU64::new(1),
            next_audio_frame_id: AtomicU64::new(1),
            document_contexts: Mutex::new(document_contexts),
            closed: AtomicBool::new(false),
            shutdown_acknowledged: Mutex::new(false),
            control_inbox: Arc::clone(&control_inbox),
        });

        let reader_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("katz-renderer-ipc-reader".to_owned())
            .spawn(move || reader_loop(reader, reader_shared))?;

        Ok(Self {
            shared,
            control_inbox,
        })
    }

    /// Register a browser-assigned provisional document context.
    pub fn prepare_document_context(&self, candidate: [u8; 16]) -> Result<(), ScriptResourceError> {
        let mut contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;

        if contexts.prepare(candidate) {
            Ok(())
        } else {
            Err(ipc_failed(
                "invalid provisional document-context transition",
            ))
        }
    }

    /// Make a prepared document context active after browser confirmation.
    ///
    /// Requests owned by the previous active document are retired atomically
    /// with the context transition. Their callbacks fail immediately, while
    /// tombstones remain until cancellation or an in-flight response is drained.
    pub fn commit_document_context(&self, candidate: [u8; 16]) -> Result<(), ScriptResourceError> {
        let (callbacks, cancellations) = {
            // Keep the lock order consistent with start_fetch:
            // document contexts, then pending requests.
            let mut contexts = self
                .shared
                .document_contexts
                .lock()
                .map_err(|_| ipc_failed("document context lock was poisoned"))?;
            let mut pending = self
                .shared
                .pending
                .lock()
                .map_err(|_| ipc_failed("pending request lock was poisoned"))?;

            let previous = contexts.active;
            if !contexts.commit(candidate) {
                return Err(ipc_failed(
                    "document context commit did not match the candidate",
                ));
            }

            previous
                .filter(|previous| *previous != candidate)
                .map(|previous| retire_context_requests(&mut pending, previous))
                .unwrap_or_default()
        };

        // Never invoke client callbacks while holding either state lock.
        complete_retired_requests(callbacks);
        send_resource_cancellations(&self.shared, cancellations)
    }

    /// Revoke a failed candidate, cancel its outstanding work, and restore the
    /// previous active resource context.
    pub fn abort_document_context(&self, candidate: [u8; 16]) -> Result<(), ScriptResourceError> {
        let (callbacks, cancellations) = {
            // Keep the lock order consistent with start_fetch.
            let mut contexts = self
                .shared
                .document_contexts
                .lock()
                .map_err(|_| ipc_failed("document context lock was poisoned"))?;
            let mut pending = self
                .shared
                .pending
                .lock()
                .map_err(|_| ipc_failed("pending request lock was poisoned"))?;

            if !contexts.abort(candidate) {
                return Err(ipc_failed(
                    "document context abort did not match the candidate",
                ));
            }

            retire_context_requests(&mut pending, candidate)
        };

        complete_retired_requests(callbacks);
        send_resource_cancellations(&self.shared, cancellations)
    }

    /// Check whether an incoming input message belongs to the active document.
    pub fn is_active_document_context(
        &self,
        context_id: [u8; 16],
    ) -> Result<bool, ScriptResourceError> {
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;

        Ok(contexts.accepts_input(context_id))
    }

    /// Get the document context currently used for resource requests and frames.
    pub fn resource_document_context_id(&self) -> Result<[u8; 16], ScriptResourceError> {
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;

        contexts
            .resource_context_id()
            .ok_or_else(|| ipc_failed("renderer has no resource document context"))
    }

    /// Receive a browser control message without blocking.
    pub fn try_recv_control(&self) -> Result<Option<IpcMessage>, ScriptResourceError> {
        self.control_inbox.try_recv()
    }

    /// Wait for a browser control message.
    pub fn recv_control_timeout(
        &self,
        timeout: Duration,
    ) -> Result<IpcMessage, ScriptResourceError> {
        self.control_inbox.recv_timeout(timeout)
    }

    /// Send one renderer-produced frame over the shared browser IPC pipe.
    ///
    /// The writer lock covers the JSON header and complete raw payload,
    /// preventing resource messages from interleaving with frame bytes.
    pub fn send_renderer_frame(
        &self,
        width: u32,
        height: u32,
        pixels: &[u32],
    ) -> Result<u64, ScriptResourceError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        // Serialize frame context selection with navigation transitions.
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;
        let frame_context_id = contexts
            .resource_context_id()
            .ok_or_else(|| ipc_failed("renderer has no frame document context"))?;

        let frame_id = allocate_monotonic_id(&self.shared.next_frame_id)
            .ok_or_else(|| ipc_failed("renderer frame ID space exhausted"))?;

        let write_result = self
            .shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))
            .and_then(|mut writer| {
                write_renderer_frame(
                    &mut *writer,
                    frame_context_id,
                    frame_id,
                    width,
                    height,
                    pixels,
                )
                .map_err(|error| ipc_failed(&error.to_string()))
            });

        if let Err(error) = write_result {
            self.shared.closed.store(true, Ordering::Release);
            fail_pending_requests(&self.shared);
            return Err(error);
        }

        Ok(frame_id)
    }

    /// Send one decoded HTML video PCM packet to the trusted audio host.
    ///
    /// The writer lock covers the header and complete raw sample payload, so
    /// frames cannot interleave with renderer frames or control messages.
    pub fn send_html_video_pcm_frame(
        &self,
        node_index: usize,
        sample_rate: u32,
        channels: u8,
        timestamp_micros: u64,
        samples: &[f32],
    ) -> Result<u64, ScriptResourceError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        let node_index = u32::try_from(node_index)
            .map_err(|_| ipc_failed("HTML video DOM node index exceeds IPC policy"))?;

        // Keep document identity stable until the full packet is written.
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;
        let context_id = contexts
            .resource_context_id()
            .ok_or_else(|| ipc_failed("renderer has no PCM document context"))?;

        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        let frame_id = allocate_monotonic_id(&self.shared.next_audio_frame_id)
            .ok_or_else(|| ipc_failed("HTML video PCM frame ID space exhausted"))?;

        let write_result = self
            .shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))
            .and_then(|mut writer| {
                write_renderer_audio_frame(
                    &mut *writer,
                    context_id,
                    node_index,
                    frame_id,
                    sample_rate,
                    channels,
                    timestamp_micros,
                    samples,
                )
                .map_err(|error| ipc_failed(&error.to_string()))
            });

        if let Err(error) = write_result {
            self.shared.closed.store(true, Ordering::Release);
            fail_pending_requests(&self.shared);
            return Err(ipc_failed(&format!(
                "HTML video PCM IPC transfer failed: {error:?}"
            )));
        }

        Ok(frame_id)
    }

    /// Send a child-generated play, pause, or seek command to the browser audio host.
    pub fn send_html_video_playback_command(
        &self,
        node_index: usize,
        command: HtmlVideoPlaybackCommand,
        media_time_seconds: f64,
    ) -> Result<(), ScriptResourceError> {
        if !media_time_seconds.is_finite() || media_time_seconds < 0.0 {
            return Err(ipc_failed("HTML video playback position is invalid"));
        }

        let media_time_micros = (media_time_seconds * 1_000_000.0).round();
        if !media_time_micros.is_finite()
            || media_time_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS as f64
        {
            return Err(ipc_failed(
                "HTML video playback position exceeds IPC policy",
            ));
        }

        let node_index = u32::try_from(node_index)
            .map_err(|_| ipc_failed("HTML video DOM node index exceeds IPC policy"))?;
        let document_context_id = self.resource_document_context_id()?;

        self.send_control_message(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererHtmlVideoPlayback {
                document_context_id,
                node_index,
                command,
                media_time_micros: media_time_micros as u64,
            },
        })
    }

    /// Report an unavailable or ended audio track for isolated HTML video.
    pub fn send_html_video_audio_status(
        &self,
        node_index: usize,
        status: HtmlVideoAudioStatus,
        media_time_seconds: f64,
        playing: bool,
    ) -> Result<(), ScriptResourceError> {
        if !media_time_seconds.is_finite() || !(0.0..=86_400.0).contains(&media_time_seconds) {
            return Err(ipc_failed(
                "HTML video audio status position is outside policy",
            ));
        }

        let media_time_micros = (media_time_seconds * 1_000_000.0).round() as u64;
        let node_index = u32::try_from(node_index)
            .map_err(|_| ipc_failed("HTML video DOM node index exceeds IPC policy"))?;
        let document_context_id = self.resource_document_context_id()?;

        self.send_control_message(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererHtmlVideoAudioStatus {
                document_context_id,
                node_index,
                status,
                media_time_micros,
                playing,
            },
        })
    }

    /// Tell the browser that the provisional document has initialized.
    pub fn send_document_ready_to_commit(&self) -> Result<(), ScriptResourceError> {
        // Keep the selected context stable until the ready message is written.
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;
        let context_id = contexts
            .resource_context_id()
            .ok_or_else(|| ipc_failed("renderer has no provisional document context"))?;

        self.send_control_message(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::DocumentContextReadyToCommit {
                document_context_id: context_id,
            },
        })
    }

    /// Acknowledge a browser shutdown request using its request ID.
    pub fn send_shutdown_ack(&self, request_id: u64) -> Result<(), ScriptResourceError> {
        if request_id == 0 {
            return Err(ipc_failed("shutdown request ID must not be zero"));
        }

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ShutdownAck,
        };
        message
            .validate()
            .map_err(|error| ipc_failed(&error.to_string()))?;

        // Hold this lock across the write. If the browser closes its input
        // immediately after receiving the acknowledgement, the reader waits
        // until the successful write has been recorded before classifying EOF.
        let mut acknowledged = self
            .shared
            .shutdown_acknowledged
            .lock()
            .map_err(|_| ipc_failed("shutdown acknowledgement lock was poisoned"))?;

        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        let mut writer = self
            .shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))?;

        write_message(&mut *writer, &message).map_err(|error| ipc_failed(&error.to_string()))?;

        *acknowledged = true;
        Ok(())
    }

    /// Ask the browser process to navigate away from this active document.
    pub fn send_navigation_request(&self, destination: &str) -> Result<(), ScriptResourceError> {
        let document_context_id = self.resource_document_context_id()?;
        self.send_control_message(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::RendererNavigationRequest {
                document_context_id,
                destination: destination.to_owned(),
            },
        })
    }

    fn send_control_message(&self, message: IpcMessage) -> Result<(), ScriptResourceError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        message
            .validate()
            .map_err(|error| ipc_failed(&error.to_string()))?;

        let mut writer = self
            .shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))?;

        write_message(&mut *writer, &message).map_err(|error| ipc_failed(&error.to_string()))
    }

    fn start_fetch(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: FetchCallback,
    ) -> Result<u64, ScriptResourceError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(ipc_failed("browser IPC connection is closed"));
        }

        if request.src.is_empty() || request.src.len() > MAX_IPC_RESOURCE_URL_BYTES {
            return Err(ScriptResourceError::InvalidUrl(
                "resource URL length is outside IPC policy".to_owned(),
            ));
        }

        if request
            .base_url
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > MAX_IPC_RESOURCE_URL_BYTES)
        {
            return Err(ScriptResourceError::InvalidUrl(
                "resource base URL length is outside IPC policy".to_owned(),
            ));
        }

        if request.max_bytes == 0 {
            return Err(ScriptResourceError::TooLarge { limit: 0 });
        }

        if request.max_bytes > MAX_IPC_RESOURCE_BODY_BYTES {
            return Err(ScriptResourceError::TooLarge {
                limit: MAX_IPC_RESOURCE_BODY_BYTES,
            });
        }

        // Hold the context lock until the request has been written.
        // This prevents a navigation transition from changing its identity
        // between selecting the context and sending the request.
        let contexts = self
            .shared
            .document_contexts
            .lock()
            .map_err(|_| ipc_failed("document context lock was poisoned"))?;

        let resource_context_id = contexts
            .resource_context_id()
            .ok_or_else(|| ipc_failed("renderer has no resource document context"))?;

        let request_id = allocate_monotonic_id(&self.shared.next_request_id)
            .ok_or_else(|| ipc_failed("resource request ID space exhausted"))?;

        let assembler = ResourceResponseAssembler::new(request_id, request.max_bytes)
            .map_err(|error| ipc_failed(&error.to_string()))?;

        {
            let mut pending = self
                .shared
                .pending
                .lock()
                .map_err(|_| ipc_failed("pending request lock was poisoned"))?;

            if pending.len() >= MAX_PENDING_RESOURCE_REQUESTS_PER_DOCUMENT {
                return Err(ipc_failed("document resource request limit reached"));
            }

            if pending
                .insert(
                    request_id,
                    PendingResponse {
                        document_context_id: resource_context_id,
                        assembler,
                        completion: Some(completion),
                        cancelled: false,
                    },
                )
                .is_some()
            {
                return Err(ipc_failed("resource request ID collision"));
            }
        }

        let mode = match options.mode {
            ScriptResourceRequestMode::NoCors => ResourceFetchMode::NoCors,
            ScriptResourceRequestMode::Cors => ResourceFetchMode::Cors,
        };
        let credentials_mode = match options.credentials_mode {
            ScriptResourceCredentialsMode::SameOrigin => ResourceCredentialsMode::SameOrigin,
            ScriptResourceCredentialsMode::Include => ResourceCredentialsMode::Include,
        };

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: resource_context_id,
                src: request.src.clone(),
                base_url: request.base_url.clone(),
                mode,
                credentials_mode,
                max_bytes: request.max_bytes as u32,
            },
        };

        let write_result = self
            .shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))
            .and_then(|mut writer| {
                write_message(&mut *writer, &message)
                    .map_err(|error| ipc_failed(&error.to_string()))
            });

        if let Err(error) = write_result {
            if let Ok(mut pending) = self.shared.pending.lock() {
                pending.remove(&request_id);
            }
            return Err(error);
        }

        Ok(request_id)
    }

    fn fetch_sync(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> FetchResult {
        let (sender, receiver) = mpsc::channel();

        let request_id = self.start_fetch(
            request,
            options,
            Box::new(move |result| {
                let _ = sender.send(result);
            }),
        )?;

        match receiver.recv_timeout(RESOURCE_RESPONSE_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.cancel_request(request_id);
                Err(ipc_failed("resource response timed out"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(ipc_failed("resource completion channel closed"))
            }
        }
    }

    fn cancel_request(&self, request_id: u64) {
        let document_context_id = self.shared.pending.lock().ok().and_then(|pending| {
            pending
                .get(&request_id)
                .map(|request| request.document_context_id)
        });

        let Some(document_context_id) = document_context_id else {
            return;
        };

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id,
            },
        };

        if let Ok(mut writer) = self.shared.writer.lock() {
            let _ = write_message(&mut *writer, &message);
        }
    }

    fn fetch_binary(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        let fetched = self.fetch_sync(request, options)?;

        Ok(BinaryResourceFetchResponse {
            response: BinaryResourceResponse {
                body: fetched.body,
                content_type: fetched.content_type,
                final_url: fetched.final_url,
            },
            cors_validated: fetched.cors_validated,
        })
    }
}

impl ScriptResourceLoader for IpcResourceLoader {
    fn load(
        &self,
        request: &ScriptResourceRequest,
    ) -> Result<ScriptResourceResponse, ScriptResourceError> {
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        self.load_with_options(request, &options)
            .map(|fetched| fetched.response)
    }

    fn load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
        let fetched = self.fetch_sync(request, options)?;
        let body = String::from_utf8(fetched.body).map_err(|error| {
            ScriptResourceError::Failed(format!("resource response was not valid UTF-8: {error}"))
        })?;

        Ok(ScriptResourceFetchResponse {
            response: ScriptResourceResponse {
                body,
                content_type: fetched.content_type,
                final_url: fetched.final_url,
            },
            cors_validated: fetched.cors_validated,
        })
    }

    fn start_load(
        &self,
        request: &ScriptResourceRequest,
        completion: katz_core::ScriptResourceCompletion,
    ) -> Result<(), ScriptResourceError> {
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        self.start_load_with_options(
            request,
            &options,
            Box::new(move |result| completion(result.map(|fetched| fetched.response))),
        )
    }

    fn start_load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: ScriptResourceFetchCompletion,
    ) -> Result<(), ScriptResourceError> {
        self.start_fetch(
            request,
            options,
            Box::new(move |result| {
                let result = result.and_then(|fetched| {
                    let body = String::from_utf8(fetched.body).map_err(|error| {
                        ScriptResourceError::Failed(format!(
                            "resource response was not valid UTF-8: {error}"
                        ))
                    })?;

                    Ok(ScriptResourceFetchResponse {
                        response: ScriptResourceResponse {
                            body,
                            content_type: fetched.content_type,
                            final_url: fetched.final_url,
                        },
                        cors_validated: fetched.cors_validated,
                    })
                });

                completion(result);
            }),
        )?;

        Ok(())
    }
}

impl BrowserResourceLoader for IpcResourceLoader {
    fn load_document(&self, _url: &Url) -> Result<ScriptResourceResponse, ScriptResourceError> {
        Err(ScriptResourceError::Blocked(
            "top-level navigation must be fetched by the browser process".to_owned(),
        ))
    }

    fn load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        self.fetch_binary(request, options)
    }

    fn start_load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: Box<
            dyn FnOnce(Result<BinaryResourceFetchResponse, ScriptResourceError>) + Send + 'static,
        >,
    ) -> Result<(), ScriptResourceError> {
        self.start_fetch(
            request,
            options,
            Box::new(move |result| {
                completion(result.map(|fetched| BinaryResourceFetchResponse {
                    response: BinaryResourceResponse {
                        body: fetched.body,
                        content_type: fetched.content_type,
                        final_url: fetched.final_url,
                    },
                    cors_validated: fetched.cors_validated,
                }));
            }),
        )?;

        Ok(())
    }
}

fn is_expected_shutdown_eof(error: &io::Error, acknowledged: &Mutex<bool>) -> bool {
    error.kind() == io::ErrorKind::UnexpectedEof
        && acknowledged.lock().is_ok_and(|acknowledged| *acknowledged)
}

fn reader_loop<R: Read>(mut reader: R, shared: Arc<Shared>) {
    loop {
        let message = match read_message(&mut reader) {
            Ok(message) => message,
            Err(error) => {
                if !is_expected_shutdown_eof(&error, &shared.shutdown_acknowledged) {
                    eprintln!("Renderer IPC reader stopped: {error}");
                }
                break;
            }
        };

        if let IpcMessageKind::ResourceCancelled {
            document_context_id,
        } = &message.kind
        {
            if let Err(error) = message.validate() {
                eprintln!("Renderer IPC rejected invalid cancellation message: {error:?}");
                break;
            }
            if !finish_cancelled_request(&shared, message.request_id, *document_context_id) {
                eprintln!(
                    "Renderer IPC rejected cancellation acknowledgement: request_id={}",
                    message.request_id
                );
                break;
            }
            continue;
        }

        let is_resource_response = matches!(
            &message.kind,
            IpcMessageKind::ResourceResponseStart { .. }
                | IpcMessageKind::ResourceResponseChunk { .. }
                | IpcMessageKind::ResourceResponseComplete { .. }
                | IpcMessageKind::ResourceFailure { .. }
        );

        if is_resource_response {
            let request_id = message.request_id;
            let kind = format!("{:?}", message.kind);
            if !process_resource_response(&shared, message) {
                eprintln!(
                    "Renderer IPC rejected resource response: kind={kind}, request_id={request_id}"
                );
                break;
            }
        } else {
            let input_context_id = match &message.kind {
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
                } => Some(document_context_id),
                _ => None,
            };

            let input_context_allowed = match input_context_id {
                Some(context_id) => shared
                    .document_contexts
                    .lock()
                    .is_ok_and(|contexts| contexts.accepts_incoming_input(*context_id)),
                None => true,
            };

            if !input_context_allowed {
                eprintln!(
                    "Renderer IPC rejected control message for inactive context: {:?}",
                    message.kind
                );
                break;
            }
            let kind = format!("{:?}", message.kind);
            if !shared.control_inbox.push(message) {
                eprintln!("Renderer IPC control queue rejected message: {kind}");
                break;
            }
        }
    }

    shared.closed.store(true, Ordering::Release);
    shared.control_inbox.close();
    fail_pending_requests(&shared);
}

#[cfg(test)]
mod reader_shutdown_tests {
    use super::*;

    const TEST_CONTEXT_ID: [u8; 16] = [0x5A; 16];

    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufferWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut output = self
                .0
                .lock()
                .map_err(|_| io::Error::other("test output lock poisoned"))?;
            output.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated acknowledgement write failure",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn make_loader<W: Write + Send + 'static>(writer: W) -> IpcResourceLoader {
        let control_inbox = Arc::new(ControlInbox::new());
        let shared = Arc::new(Shared {
            writer: Mutex::new(Box::new(writer)),
            pending: Mutex::new(std::collections::HashMap::new()),
            next_request_id: AtomicU64::new(1),
            next_frame_id: AtomicU64::new(1),
            next_audio_frame_id: AtomicU64::new(1),
            document_contexts: Mutex::new(RendererDocumentContexts::new(TEST_CONTEXT_ID).unwrap()),
            closed: AtomicBool::new(false),
            shutdown_acknowledged: Mutex::new(false),
            control_inbox: Arc::clone(&control_inbox),
        });

        IpcResourceLoader {
            shared,
            control_inbox,
        }
    }

    #[test]
    fn successful_shutdown_acknowledgement_marks_expected_eof() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let loader = make_loader(BufferWriter(Arc::clone(&output)));

        loader.send_shutdown_ack(2).unwrap();

        assert!(
            *loader.shared.shutdown_acknowledged.lock().unwrap(),
            "successful acknowledgement write must be recorded"
        );

        let bytes = output.lock().unwrap().clone();
        let acknowledgement = read_message(&mut std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(acknowledgement.request_id, 2);
        assert_eq!(acknowledgement.kind, IpcMessageKind::ShutdownAck);

        let eof = io::Error::from(io::ErrorKind::UnexpectedEof);
        assert!(is_expected_shutdown_eof(
            &eof,
            &loader.shared.shutdown_acknowledged
        ));

        let broken_pipe = io::Error::from(io::ErrorKind::BrokenPipe);
        assert!(!is_expected_shutdown_eof(
            &broken_pipe,
            &loader.shared.shutdown_acknowledged
        ));
    }

    #[test]
    fn failed_shutdown_acknowledgement_does_not_suppress_eof() {
        let loader = make_loader(FailingWriter);

        assert!(loader.send_shutdown_ack(2).is_err());
        assert!(
            !*loader.shared.shutdown_acknowledged.lock().unwrap(),
            "failed acknowledgement write must not be recorded"
        );

        let eof = io::Error::from(io::ErrorKind::UnexpectedEof);
        assert!(!is_expected_shutdown_eof(
            &eof,
            &loader.shared.shutdown_acknowledged
        ));
    }

    #[test]
    fn zero_shutdown_request_id_does_not_suppress_eof() {
        let loader = make_loader(BufferWriter(Arc::new(Mutex::new(Vec::new()))));

        assert!(loader.send_shutdown_ack(0).is_err());

        let eof = io::Error::from(io::ErrorKind::UnexpectedEof);
        assert!(!is_expected_shutdown_eof(
            &eof,
            &loader.shared.shutdown_acknowledged
        ));
    }
}

fn process_resource_response(shared: &Shared, message: IpcMessage) -> bool {
    let request_id = message.request_id;
    let mut finished: Option<(FetchCallback, FetchResult)> = None;
    let mut protocol_error = false;

    {
        let Ok(mut pending) = shared.pending.lock() else {
            return false;
        };

        let Some(request) = pending.get_mut(&request_id) else {
            return false;
        };

        match request.assembler.push(message) {
            Ok(ResourceTransferUpdate::Pending) => return true,
            Ok(ResourceTransferUpdate::Complete(response)) => {
                let Some(request) = pending.remove(&request_id) else {
                    return false;
                };

                // A response may already have been in the pipe when navigation
                // revoked its document. Consume it to preserve framing, but do
                // not complete a callback for the retired document.
                if !request.cancelled {
                    if let Some(completion) = request.completion {
                        finished = Some((completion, Ok(response)));
                    }
                }
            }
            Ok(ResourceTransferUpdate::Failed(failure)) => {
                let Some(request) = pending.remove(&request_id) else {
                    return false;
                };
                if !request.cancelled {
                    if let Some(completion) = request.completion {
                        finished = Some((completion, Err(map_resource_failure(failure))));
                    }
                }
            }
            Err(error) => {
                let Some(request) = pending.remove(&request_id) else {
                    return false;
                };
                if let Some(completion) = request.completion {
                    finished = Some((
                        completion,
                        Err(ipc_failed(&format!(
                            "invalid resource response sequence: {error}"
                        ))),
                    ));
                }
                protocol_error = true;
            }
        }
    }

    if let Some((completion, result)) = finished {
        completion(result);
    }

    !protocol_error
}

/// Mark requests belonging to a revoked document as cancellation tombstones.
/// The caller holds the document-context lock before taking the pending lock.
fn retire_context_requests(
    pending: &mut HashMap<u64, PendingResponse>,
    document_context_id: [u8; 16],
) -> (Vec<FetchCallback>, Vec<IpcMessage>) {
    let mut callbacks = Vec::new();
    let mut cancellations = Vec::new();

    for (request_id, request) in pending.iter_mut() {
        if request.document_context_id != document_context_id || request.cancelled {
            continue;
        }

        request.cancelled = true;
        if let Some(completion) = request.completion.take() {
            callbacks.push(completion);
        }

        cancellations.push(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: *request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id,
            },
        });
    }

    (callbacks, cancellations)
}

fn complete_retired_requests(callbacks: Vec<FetchCallback>) {
    for completion in callbacks {
        completion(Err(ScriptResourceError::Failed(
            "resource request was cancelled because its document context was revoked".to_owned(),
        )));
    }
}

fn send_resource_cancellations(
    shared: &Shared,
    cancellations: Vec<IpcMessage>,
) -> Result<(), ScriptResourceError> {
    if cancellations.is_empty() {
        return Ok(());
    }

    let write_result = (|| {
        let mut writer = shared
            .writer
            .lock()
            .map_err(|_| ipc_failed("IPC writer lock was poisoned"))?;
        for message in &cancellations {
            write_message(&mut *writer, message).map_err(|error| ipc_failed(&error.to_string()))?;
        }
        Ok::<(), ScriptResourceError>(())
    })();

    if let Err(error) = write_result {
        shared.closed.store(true, Ordering::Release);
        fail_pending_requests(shared);
        return Err(error);
    }

    Ok(())
}

fn finish_cancelled_request(
    shared: &Shared,
    request_id: u64,
    document_context_id: [u8; 16],
) -> bool {
    let (completion, was_retired) = {
        let Ok(mut pending) = shared.pending.lock() else {
            return false;
        };

        let Some(request) = pending.get(&request_id) else {
            // A response may have completed and removed its entry immediately
            // before the corresponding cancellation acknowledgement arrived.
            return true;
        };

        if request.document_context_id != document_context_id {
            return false;
        }

        let Some(mut request) = pending.remove(&request_id) else {
            return false;
        };
        (request.completion.take(), request.cancelled)
    };

    if let Some(completion) = completion {
        completion(Err(ScriptResourceError::Failed(
            "resource request was cancelled by the browser".to_owned(),
        )));
        true
    } else {
        // A navigation transition already failed the callback. Its tombstone
        // exists only to consume a racing response or cancellation ack.
        was_retired
    }
}

fn fail_pending_requests(shared: &Shared) {
    let pending = {
        let Ok(mut pending) = shared.pending.lock() else {
            return;
        };
        std::mem::take(&mut *pending)
    };

    for (_, mut request) in pending {
        if let Some(completion) = request.completion.take() {
            completion(Err(ipc_failed("browser IPC connection closed")));
        }
    }
}

fn map_resource_failure(failure: katz_ipc::ResourceFailure) -> ScriptResourceError {
    match failure.error {
        ResourceErrorKind::InvalidUrl => ScriptResourceError::InvalidUrl(failure.message),
        ResourceErrorKind::Blocked => ScriptResourceError::Blocked(failure.message),
        ResourceErrorKind::NotFound => ScriptResourceError::NotFound(failure.message),
        ResourceErrorKind::Failed => ScriptResourceError::Failed(failure.message),
        ResourceErrorKind::TooLarge => ScriptResourceError::TooLarge {
            limit: failure
                .limit
                .map(|limit| limit as usize)
                .unwrap_or(MAX_IPC_RESOURCE_BODY_BYTES),
        },
    }
}

fn ipc_failed(detail: &str) -> ScriptResourceError {
    ScriptResourceError::Failed(format!("Browser resource IPC failed: {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    const TEST_CONTEXT_ID: [u8; 16] = [7; 16];

    #[test]
    fn monotonic_id_allocator_returns_sequential_ids() {
        let counter = std::sync::atomic::AtomicU64::new(1);

        assert_eq!(allocate_monotonic_id(&counter), Some(1));
        assert_eq!(allocate_monotonic_id(&counter), Some(2));
        assert_eq!(allocate_monotonic_id(&counter), Some(3));
        assert_eq!(counter.load(std::sync::atomic::Ordering::Acquire), 4);
    }

    #[test]
    fn monotonic_id_allocator_does_not_wrap_at_u64_max() {
        let counter = std::sync::atomic::AtomicU64::new(u64::MAX);

        assert_eq!(allocate_monotonic_id(&counter), None);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Acquire), u64::MAX);
    }

    #[test]
    fn monotonic_id_allocator_returns_unique_ids_concurrently() {
        const WORKERS: usize = 8;
        const IDS_PER_WORKER: usize = 256;
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));

        let mut workers = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let counter = std::sync::Arc::clone(&counter);
            workers.push(std::thread::spawn(move || {
                (0..IDS_PER_WORKER)
                    .map(|_| {
                        allocate_monotonic_id(&counter).expect("ID allocation should not exhaust")
                    })
                    .collect::<Vec<_>>()
            }));
        }

        let mut ids = Vec::with_capacity(WORKERS * IDS_PER_WORKER);
        for worker in workers {
            ids.extend(worker.join().expect("allocator worker panicked"));
        }

        ids.sort_unstable();
        assert_eq!(
            ids,
            (1..=(WORKERS * IDS_PER_WORKER) as u64).collect::<Vec<_>>()
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::Acquire),
            (WORKERS * IDS_PER_WORKER + 1) as u64
        );
    }

    fn connected_tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let renderer = TcpStream::connect(address).unwrap();
        let (browser, _) = listener.accept().unwrap();
        (renderer, browser)
    }

    fn message(request_id: u64, kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind,
        }
    }

    fn write_chunked_response(browser: &mut TcpStream, request_id: u64, body: &[u8]) {
        let split = body.len() / 2;
        assert!(split > 0);

        write_message(
            browser,
            &message(
                request_id,
                IpcMessageKind::ResourceResponseStart {
                    content_type: "application/javascript; charset=utf-8".to_owned(),
                    final_url: Some("https://cdn.example.test/final.js".to_owned()),
                    cors_validated: true,
                    total_bytes: body.len() as u32,
                },
            ),
        )
        .unwrap();

        write_message(
            browser,
            &message(
                request_id,
                IpcMessageKind::ResourceResponseChunk {
                    offset: 0,
                    bytes: body[..split].to_vec(),
                },
            ),
        )
        .unwrap();

        write_message(
            browser,
            &message(
                request_id,
                IpcMessageKind::ResourceResponseChunk {
                    offset: split as u32,
                    bytes: body[split..].to_vec(),
                },
            ),
        )
        .unwrap();

        write_message(
            browser,
            &message(
                request_id,
                IpcMessageKind::ResourceResponseComplete {
                    total_bytes: body.len() as u32,
                },
            ),
        )
        .unwrap();
    }

    #[test]
    fn sync_fetch_assembles_chunked_response_and_preserves_metadata() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let browser_thread = thread::spawn(move || {
            let request = read_message(&mut browser).unwrap();
            let request_id = request.request_id;

            match request.kind {
                IpcMessageKind::ResourceRequest {
                    document_context_id,
                    src,
                    base_url,
                    mode,
                    credentials_mode,
                    max_bytes,
                } => {
                    assert_eq!(document_context_id, TEST_CONTEXT_ID);
                    assert_eq!(src, "https://cdn.example.test/app.js");
                    assert_eq!(base_url.as_deref(), Some("https://example.test/index.html"));
                    assert_eq!(mode, ResourceFetchMode::Cors);
                    assert_eq!(credentials_mode, ResourceCredentialsMode::Include);
                    assert_eq!(max_bytes, 4096);
                }
                other => panic!("expected ResourceRequest, received {other:?}"),
            }

            write_chunked_response(&mut browser, request_id, b"export const answer = 42;");
        });

        let request = ScriptResourceRequest {
            src: "https://cdn.example.test/app.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::Cors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let fetched = loader.load_with_options(&request, &options).unwrap();

        assert_eq!(fetched.response.body, "export const answer = 42;");
        assert_eq!(
            fetched.response.content_type,
            "application/javascript; charset=utf-8"
        );
        assert_eq!(
            fetched.response.final_url.as_deref(),
            Some("https://cdn.example.test/final.js")
        );
        assert!(fetched.cors_validated);

        browser_thread.join().unwrap();
    }

    #[test]
    fn concurrent_async_fetches_match_out_of_order_responses() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let browser_thread = thread::spawn(move || {
            let first = read_message(&mut browser).unwrap();
            let second = read_message(&mut browser).unwrap();

            assert_ne!(first.request_id, second.request_id);

            match (&first.kind, &second.kind) {
                (
                    IpcMessageKind::ResourceRequest { src: first_src, .. },
                    IpcMessageKind::ResourceRequest {
                        src: second_src, ..
                    },
                ) => {
                    assert_eq!(first_src, "https://cdn.example.test/first.js");
                    assert_eq!(second_src, "https://cdn.example.test/second.js");
                }
                other => panic!("expected two resource requests, received {other:?}"),
            }

            // Deliberately reply to the second request first.
            write_chunked_response(&mut browser, second.request_id, b"second response");
            write_chunked_response(&mut browser, first.request_id, b"first response");
        });

        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        let first_request = ScriptResourceRequest {
            src: "https://cdn.example.test/first.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let second_request = ScriptResourceRequest {
            src: "https://cdn.example.test/second.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };

        let (first_sender, first_receiver) = mpsc::channel();
        let (second_sender, second_receiver) = mpsc::channel();

        loader
            .start_load_with_options(
                &first_request,
                &options,
                Box::new(move |result| {
                    let _ = first_sender.send(result);
                }),
            )
            .unwrap();

        loader
            .start_load_with_options(
                &second_request,
                &options,
                Box::new(move |result| {
                    let _ = second_sender.send(result);
                }),
            )
            .unwrap();

        let first_result = first_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let second_result = second_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();

        assert_eq!(first_result.response.body, "first response");
        assert_eq!(second_result.response.body, "second response");

        browser_thread.join().unwrap();
    }

    #[test]
    fn cancellation_uses_request_context_and_rejects_wrong_ack_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let request = ScriptResourceRequest {
            src: "https://cdn.example.test/cancel.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        let (sender, receiver) = mpsc::channel();
        let request_id = loader
            .start_fetch(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = sender.send(result);
                }),
            )
            .unwrap();

        let browser_thread = thread::spawn(move || {
            let resource_request = read_message(&mut browser).unwrap();
            assert_eq!(resource_request.request_id, request_id);
            assert!(matches!(
                resource_request.kind,
                IpcMessageKind::ResourceRequest {
                    document_context_id: TEST_CONTEXT_ID,
                    ..
                }
            ));

            let cancellation = read_message(&mut browser).unwrap();
            assert_eq!(cancellation.request_id, request_id);
            assert_eq!(
                cancellation.kind,
                IpcMessageKind::ResourceCancel {
                    document_context_id: TEST_CONTEXT_ID,
                }
            );

            write_message(
                &mut browser,
                &message(
                    request_id,
                    IpcMessageKind::ResourceCancelled {
                        document_context_id: [8; 16],
                    },
                ),
            )
            .unwrap();
        });

        loader.cancel_request(request_id);

        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("pending callback should fail after invalid cancellation acknowledgement")
            .expect_err("wrong-context acknowledgement must not cancel the request");

        assert!(matches!(error, ScriptResourceError::Failed(detail)
            if detail.contains("connection")));

        browser_thread.join().unwrap();
    }

    #[test]
    fn committing_candidate_cancels_old_requests_and_drains_late_responses() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();

        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };
        let request = ScriptResourceRequest {
            src: "https://cdn.example.test/old.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let (old_sender, old_receiver) = mpsc::channel();
        let old_request_id = loader
            .start_fetch(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = old_sender.send(result);
                }),
            )
            .unwrap();

        let old_request = read_message(&mut browser).unwrap();
        assert_eq!(old_request.request_id, old_request_id);
        assert!(matches!(
            old_request.kind,
            IpcMessageKind::ResourceRequest {
                document_context_id: TEST_CONTEXT_ID,
                ..
            }
        ));

        let candidate = [8; 16];
        loader.prepare_document_context(candidate).unwrap();
        loader.commit_document_context(candidate).unwrap();

        let cancellation = read_message(&mut browser).unwrap();
        assert_eq!(cancellation.request_id, old_request_id);
        assert_eq!(
            cancellation.kind,
            IpcMessageKind::ResourceCancel {
                document_context_id: TEST_CONTEXT_ID,
            }
        );

        let old_error = old_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("old document callback must be completed during commit")
            .expect_err("replaced document must not receive a successful resource");
        assert!(matches!(old_error, ScriptResourceError::Failed(detail)
            if detail.contains("document context was revoked")));

        // Model a response batch already written by the browser before it
        // processed cancellation. The tombstone must drain it, not deliver it
        // and not tear down the renderer IPC connection.
        write_chunked_response(&mut browser, old_request_id, b"stale old document response");
        write_message(
            &mut browser,
            &message(
                old_request_id,
                IpcMessageKind::ResourceCancelled {
                    document_context_id: TEST_CONTEXT_ID,
                },
            ),
        )
        .unwrap();

        let new_request = ScriptResourceRequest {
            src: "https://cdn.example.test/new.js".to_owned(),
            ..request
        };
        let (new_sender, new_receiver) = mpsc::channel();
        let new_request_id = loader
            .start_fetch(
                &new_request,
                &options,
                Box::new(move |result| {
                    let _ = new_sender.send(result);
                }),
            )
            .unwrap();

        let sent_new_request = read_message(&mut browser).unwrap();
        assert_eq!(sent_new_request.request_id, new_request_id);
        assert!(matches!(
            sent_new_request.kind,
            IpcMessageKind::ResourceRequest {
                document_context_id,
                ..
            } if document_context_id == candidate
        ));
        write_chunked_response(&mut browser, new_request_id, b"current document response");

        let new_result = new_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("current document response must still be processed")
            .unwrap();
        assert_eq!(new_result.body, b"current document response");
    }

    #[test]
    fn aborting_candidate_cancels_candidate_requests_and_restores_active_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();

        let candidate = [9; 16];
        loader.prepare_document_context(candidate).unwrap();

        let request = ScriptResourceRequest {
            src: "https://cdn.example.test/candidate.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };
        let (sender, receiver) = mpsc::channel();
        let request_id = loader
            .start_fetch(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = sender.send(result);
                }),
            )
            .unwrap();

        let sent = read_message(&mut browser).unwrap();
        assert_eq!(sent.request_id, request_id);
        assert!(matches!(
            sent.kind,
            IpcMessageKind::ResourceRequest {
                document_context_id,
                ..
            } if document_context_id == candidate
        ));

        loader.abort_document_context(candidate).unwrap();
        assert_eq!(
            loader.resource_document_context_id().unwrap(),
            TEST_CONTEXT_ID
        );

        let cancellation = read_message(&mut browser).unwrap();
        assert_eq!(cancellation.request_id, request_id);
        assert_eq!(
            cancellation.kind,
            IpcMessageKind::ResourceCancel {
                document_context_id: candidate,
            }
        );

        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("aborted candidate callback must be completed")
            .expect_err("aborted candidate must not complete successfully");
        assert!(matches!(error, ScriptResourceError::Failed(detail)
            if detail.contains("document context was revoked")));

        write_message(
            &mut browser,
            &message(
                request_id,
                IpcMessageKind::ResourceCancelled {
                    document_context_id: candidate,
                },
            ),
        )
        .unwrap();

        let restored_request = ScriptResourceRequest {
            src: "https://cdn.example.test/restored.js".to_owned(),
            ..request
        };
        let (restored_sender, restored_receiver) = mpsc::channel();
        let restored_id = loader
            .start_fetch(
                &restored_request,
                &options,
                Box::new(move |result| {
                    let _ = restored_sender.send(result);
                }),
            )
            .unwrap();

        let restored = read_message(&mut browser).unwrap();
        assert_eq!(restored.request_id, restored_id);
        assert!(matches!(
            restored.kind,
            IpcMessageKind::ResourceRequest {
                document_context_id: TEST_CONTEXT_ID,
                ..
            }
        ));
        write_chunked_response(&mut browser, restored_id, b"restored page response");
        assert_eq!(
            restored_receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .body,
            b"restored page response"
        );
    }

    #[test]
    fn connection_loss_fails_pending_resource_callback() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let browser_thread = thread::spawn(move || {
            let request = read_message(&mut browser).unwrap();
            assert!(matches!(
                request.kind,
                IpcMessageKind::ResourceRequest { .. }
            ));
            // Dropping the browser stream simulates process/pipe termination.
        });

        let request = ScriptResourceRequest {
            src: "https://cdn.example.test/pending.js".to_owned(),
            origin: "https://example.test".to_owned(),
            base_url: Some("https://example.test/index.html".to_owned()),
            max_bytes: 4096,
        };
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::SameOrigin,
        };

        let (sender, receiver) = mpsc::channel();
        loader
            .start_load_with_options(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = sender.send(result);
                }),
            )
            .unwrap();

        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("pending callback should fail when browser connection closes")
            .expect_err("connection closure must not produce a successful response");

        assert!(matches!(error, ScriptResourceError::Failed(detail)
                if detail.contains("IPC") || detail.contains("connection")));

        browser_thread.join().unwrap();
    }

    fn pointer_move(x: f64) -> IpcMessage {
        message(
            0,
            IpcMessageKind::BrowserPointerMove {
                document_context_id: TEST_CONTEXT_ID,
                client_x: x,
                client_y: 20.0,
                buttons: 0,
                modifiers: Default::default(),
            },
        )
    }

    fn wheel(delta: f64) -> IpcMessage {
        wheel_at(10.0, 20.0, delta, 0.0)
    }

    fn wheel_at(client_x: f64, client_y: f64, delta_x: f64, delta_y: f64) -> IpcMessage {
        message(
            0,
            IpcMessageKind::BrowserWheel {
                document_context_id: TEST_CONTEXT_ID,
                client_x,
                client_y,
                delta_x,
                delta_y,
            },
        )
    }

    fn keyboard_press(key: &str) -> IpcMessage {
        message(
            0,
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: TEST_CONTEXT_ID,
                key: key.to_owned(),
                code: key.to_owned(),
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
                text: None,
            },
        )
    }

    fn keyboard_repeat(key: &str) -> IpcMessage {
        message(
            0,
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: TEST_CONTEXT_ID,
                key: key.to_owned(),
                code: key.to_owned(),
                pressed: true,
                repeat: true,
                modifiers: Default::default(),
                text: None,
            },
        )
    }

    fn keyboard_release(key: &str) -> IpcMessage {
        message(
            0,
            IpcMessageKind::BrowserKeyboardEvent {
                document_context_id: TEST_CONTEXT_ID,
                key: key.to_owned(),
                code: key.to_owned(),
                pressed: false,
                repeat: false,
                modifiers: Default::default(),
                text: None,
            },
        )
    }

    #[test]
    fn document_contexts_prepare_candidate_without_replacing_active_page() {
        let mut contexts = RendererDocumentContexts::new(TEST_CONTEXT_ID).unwrap();
        let candidate = [8; 16];

        assert_eq!(contexts.active, None);
        assert_eq!(contexts.provisional, Some(TEST_CONTEXT_ID));
        assert_eq!(contexts.resource_context_id(), Some(TEST_CONTEXT_ID));
        assert!(!contexts.accepts_input(TEST_CONTEXT_ID));

        assert!(contexts.commit(TEST_CONTEXT_ID));
        assert!(contexts.prepare(candidate));

        assert_eq!(contexts.active, Some(TEST_CONTEXT_ID));
        assert_eq!(contexts.resource_context_id(), Some(candidate));
        assert!(contexts.accepts_input(TEST_CONTEXT_ID));
        assert!(!contexts.accepts_input(candidate));
        assert!(contexts.accepts_incoming_input(TEST_CONTEXT_ID));
        assert!(contexts.accepts_incoming_input(candidate));
        assert!(!contexts.accepts_incoming_input([9; 16]));
        assert!(!contexts.accepts_input([9; 16]));
    }

    #[test]
    fn document_contexts_commit_candidate_and_reject_old_input() {
        let mut contexts = RendererDocumentContexts::new(TEST_CONTEXT_ID).unwrap();
        let candidate = [8; 16];

        assert!(contexts.commit(TEST_CONTEXT_ID));
        assert!(contexts.prepare(candidate));
        assert!(contexts.commit(candidate));

        assert_eq!(contexts.active, Some(candidate));
        assert_eq!(contexts.resource_context_id(), Some(candidate));
        assert!(contexts.accepts_input(candidate));
        assert!(!contexts.accepts_input(TEST_CONTEXT_ID));
        assert!(contexts.accepts_incoming_input(candidate));
        assert!(!contexts.accepts_incoming_input(TEST_CONTEXT_ID));
        assert_eq!(contexts.provisional, None);
    }

    #[test]
    fn document_contexts_abort_candidate_and_restore_old_resource_context() {
        let mut contexts = RendererDocumentContexts::new(TEST_CONTEXT_ID).unwrap();
        let candidate = [8; 16];

        assert!(contexts.commit(TEST_CONTEXT_ID));
        assert!(contexts.prepare(candidate));
        assert!(contexts.abort(candidate));

        assert_eq!(contexts.active, Some(TEST_CONTEXT_ID));
        assert_eq!(contexts.resource_context_id(), Some(TEST_CONTEXT_ID));
        assert!(contexts.accepts_input(TEST_CONTEXT_ID));
        assert!(!contexts.accepts_input(candidate));
        assert_eq!(contexts.provisional, None);
    }

    #[test]
    fn document_contexts_reject_invalid_or_overlapping_transitions() {
        let mut contexts = RendererDocumentContexts::new(TEST_CONTEXT_ID).unwrap();

        assert!(RendererDocumentContexts::new([0; 16]).is_none());
        assert!(!contexts.prepare([0; 16]));
        assert!(!contexts.prepare(TEST_CONTEXT_ID));

        assert!(contexts.commit(TEST_CONTEXT_ID));

        let candidate = [8; 16];
        assert!(contexts.prepare(candidate));
        assert!(!contexts.prepare([9; 16]));
        assert!(!contexts.commit([9; 16]));
        assert!(!contexts.abort([9; 16]));

        assert!(contexts.abort(candidate));
    }

    #[test]
    fn control_inbox_coalesces_consecutive_pointer_movements() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(pointer_move(1.0)));
        assert!(inbox.push(pointer_move(2.0)));
        assert!(inbox.push(pointer_move(3.0)));

        assert_eq!(inbox.try_recv().unwrap(), Some(pointer_move(3.0)));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_coalesces_consecutive_wheel_events_at_same_position() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(wheel_at(10.0, 20.0, 5.0, -7.0)));
        assert!(inbox.push(wheel_at(10.0, 20.0, -2.0, 3.0)));

        assert_eq!(
            inbox.try_recv().unwrap(),
            Some(wheel_at(10.0, 20.0, 3.0, -4.0))
        );
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_preserves_wheel_events_at_different_positions() {
        let inbox = ControlInbox::new();

        let first = wheel_at(10.0, 20.0, 5.0, 1.0);
        let second = wheel_at(11.0, 20.0, 7.0, 2.0);

        assert!(inbox.push(first.clone()));
        assert!(inbox.push(second.clone()));

        assert_eq!(inbox.try_recv().unwrap(), Some(first));
        assert_eq!(inbox.try_recv().unwrap(), Some(second));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_does_not_coalesce_wheel_delta_beyond_ipc_limit() {
        let inbox = ControlInbox::new();

        let first = wheel_at(10.0, 20.0, MAX_IPC_INPUT_WHEEL_DELTA - 1.0, 0.0);
        let second = wheel_at(10.0, 20.0, 2.0, 0.0);

        assert!(inbox.push(first.clone()));
        assert!(inbox.push(second.clone()));

        assert_eq!(inbox.try_recv().unwrap(), Some(first));
        assert_eq!(inbox.try_recv().unwrap(), Some(second));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_coalesces_consecutive_repeated_keyboard_events() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(keyboard_repeat("ArrowUp")));
        assert!(inbox.push(keyboard_repeat("ArrowUp")));

        assert_eq!(inbox.try_recv().unwrap(), Some(keyboard_repeat("ArrowUp")));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_preserves_distinct_keyboard_repeats() {
        let inbox = ControlInbox::new();

        let first = keyboard_repeat("ArrowUp");
        let second = keyboard_repeat("ArrowDown");

        assert!(inbox.push(first.clone()));
        assert!(inbox.push(second.clone()));

        assert_eq!(inbox.try_recv().unwrap(), Some(first));
        assert_eq!(inbox.try_recv().unwrap(), Some(second));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_preserves_key_release_after_queued_repeat() {
        let inbox = ControlInbox::new();

        let repeated = keyboard_repeat("ArrowUp");
        let released = keyboard_release("ArrowUp");

        assert!(inbox.push(repeated.clone()));
        assert!(inbox.push(released.clone()));

        assert_eq!(inbox.try_recv().unwrap(), Some(repeated));
        assert_eq!(inbox.try_recv().unwrap(), Some(released));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_drops_repeat_when_full_without_closing() {
        let inbox = ControlInbox::new();

        for index in 0..CONTROL_QUEUE_CAPACITY {
            assert!(inbox.push(wheel_at(100.0 + index as f64, 20.0, index as f64, 0.0)));
        }

        assert!(inbox.push(keyboard_repeat("ArrowUp")));

        for _ in 0..CONTROL_QUEUE_CAPACITY {
            assert!(inbox.try_recv().unwrap().is_some());
        }
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_evicts_repeat_to_preserve_key_release() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(keyboard_repeat("ArrowUp")));

        for index in 0..(CONTROL_QUEUE_CAPACITY - 1) {
            assert!(inbox.push(wheel_at(100.0 + index as f64, 20.0, index as f64, 0.0)));
        }

        let released = keyboard_release("ArrowUp");
        assert!(inbox.push(released.clone()));

        for _ in 0..(CONTROL_QUEUE_CAPACITY - 1) {
            assert!(inbox.try_recv().unwrap().is_some());
        }
        assert_eq!(inbox.try_recv().unwrap(), Some(released));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_preserves_pointer_order_around_other_events() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(pointer_move(1.0)));
        assert!(inbox.push(wheel(5.0)));
        assert!(inbox.push(pointer_move(2.0)));

        assert_eq!(inbox.try_recv().unwrap(), Some(pointer_move(1.0)));
        assert_eq!(inbox.try_recv().unwrap(), Some(wheel(5.0)));
        assert_eq!(inbox.try_recv().unwrap(), Some(pointer_move(2.0)));
    }

    #[test]
    fn control_inbox_evicts_oldest_pointer_for_important_control() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(pointer_move(1.0)));
        for index in 0..(CONTROL_QUEUE_CAPACITY - 1) {
            let position = 100.0 + index as f64;
            assert!(inbox.push(wheel_at(position, 20.0, index as f64, 0.0)));
        }

        let newest = wheel_at(500.0, 20.0, 99.0, 0.0);
        assert!(inbox.push(newest.clone()));

        assert_eq!(
            inbox.try_recv().unwrap(),
            Some(wheel_at(100.0, 20.0, 0.0, 0.0))
        );
        for index in 1..CONTROL_QUEUE_CAPACITY - 1 {
            let position = 100.0 + index as f64;
            assert_eq!(
                inbox.try_recv().unwrap(),
                Some(wheel_at(position, 20.0, index as f64, 0.0))
            );
        }
        assert_eq!(inbox.try_recv().unwrap(), Some(newest));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_drops_pointer_when_queue_has_only_important_events() {
        let inbox = ControlInbox::new();

        for index in 0..CONTROL_QUEUE_CAPACITY {
            let position = 100.0 + index as f64;
            assert!(inbox.push(wheel_at(position, 20.0, index as f64, 0.0)));
        }

        // A replaceable pointer position must not close the IPC connection.
        assert!(inbox.push(pointer_move(50.0)));

        for index in 0..CONTROL_QUEUE_CAPACITY {
            let position = 100.0 + index as f64;
            assert_eq!(
                inbox.try_recv().unwrap(),
                Some(wheel_at(position, 20.0, index as f64, 0.0))
            );
        }
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_evicts_oldest_wheel_to_preserve_key_release() {
        let inbox = ControlInbox::new();

        for index in 0..CONTROL_QUEUE_CAPACITY {
            let position = 100.0 + index as f64;
            assert!(inbox.push(wheel_at(position, 20.0, index as f64, 0.0)));
        }

        let released = keyboard_release("ArrowUp");
        assert!(inbox.push(released.clone()));

        // The oldest wheel is evicted; the key release remains queued.
        for index in 1..CONTROL_QUEUE_CAPACITY {
            let position = 100.0 + index as f64;
            assert_eq!(
                inbox.try_recv().unwrap(),
                Some(wheel_at(position, 20.0, index as f64, 0.0))
            );
        }
        assert_eq!(inbox.try_recv().unwrap(), Some(released));
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_evicts_oldest_same_key_transition_when_full() {
        let inbox = ControlInbox::new();

        for _ in 0..(CONTROL_QUEUE_CAPACITY / 2) {
            assert!(inbox.push(keyboard_press("ArrowLeft")));
            assert!(inbox.push(keyboard_release("ArrowLeft")));
        }

        let newest = keyboard_release("ArrowLeft");
        assert!(inbox.push(newest.clone()));

        let queued = inbox.state.lock().unwrap().messages.clone();
        assert_eq!(queued.len(), CONTROL_QUEUE_CAPACITY);
        assert_eq!(queued.front(), Some(&keyboard_release("ArrowLeft")));
        assert_eq!(queued.back(), Some(&newest));

        for _ in 0..CONTROL_QUEUE_CAPACITY {
            assert!(inbox.try_recv().unwrap().is_some());
        }
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_drops_wheel_when_full_of_keyboard_transitions() {
        let inbox = ControlInbox::new();

        for _ in 0..(CONTROL_QUEUE_CAPACITY / 2) {
            assert!(inbox.push(keyboard_press("ArrowDown")));
            assert!(inbox.push(keyboard_release("ArrowDown")));
        }

        assert_eq!(
            inbox.state.lock().unwrap().messages.len(),
            CONTROL_QUEUE_CAPACITY
        );

        // A wheel event is expendable here; it must not disconnect the reader.
        assert!(inbox.push(wheel(48.0)));

        assert_eq!(
            inbox.state.lock().unwrap().messages.len(),
            CONTROL_QUEUE_CAPACITY
        );

        for _ in 0..CONTROL_QUEUE_CAPACITY {
            assert!(inbox.try_recv().unwrap().is_some());
        }
        assert_eq!(inbox.try_recv().unwrap(), None);
    }

    #[test]
    fn control_inbox_fails_when_critical_events_exhaust_capacity() {
        let inbox = ControlInbox::new();

        for index in 0..CONTROL_QUEUE_CAPACITY {
            assert!(inbox.push(keyboard_release(&format!("Key{index}"))));
        }

        assert!(!inbox.push(keyboard_release("LastKey")));
    }

    #[test]
    fn control_inbox_drains_queued_messages_before_reporting_closed() {
        let inbox = ControlInbox::new();

        assert!(inbox.push(wheel(1.0)));
        inbox.close();

        assert_eq!(inbox.try_recv().unwrap(), Some(wheel(1.0)));
        assert!(inbox.try_recv().is_err());
        assert!(!inbox.push(wheel(2.0)));
    }

    #[test]
    fn live_context_api_preserves_active_page_when_candidate_is_aborted() {
        let (renderer, _browser) = connected_tcp_pair();
        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        let candidate = [8; 16];

        assert_eq!(
            loader.resource_document_context_id().unwrap(),
            TEST_CONTEXT_ID
        );
        assert!(!loader.is_active_document_context(TEST_CONTEXT_ID).unwrap());

        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();
        assert!(loader.is_active_document_context(TEST_CONTEXT_ID).unwrap());

        loader.prepare_document_context(candidate).unwrap();

        assert_eq!(loader.resource_document_context_id().unwrap(), candidate);
        assert!(loader.is_active_document_context(TEST_CONTEXT_ID).unwrap());
        assert!(!loader.is_active_document_context(candidate).unwrap());

        loader.abort_document_context(candidate).unwrap();

        assert_eq!(
            loader.resource_document_context_id().unwrap(),
            TEST_CONTEXT_ID
        );
        assert!(loader.is_active_document_context(TEST_CONTEXT_ID).unwrap());
        assert!(!loader.is_active_document_context(candidate).unwrap());
    }

    #[test]
    fn live_context_api_activates_candidate_only_after_commit() {
        let (renderer, _browser) = connected_tcp_pair();
        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        let candidate = [9; 16];

        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();
        loader.prepare_document_context(candidate).unwrap();

        assert!(!loader.is_active_document_context(candidate).unwrap());

        loader.commit_document_context(candidate).unwrap();

        assert!(loader.is_active_document_context(candidate).unwrap());
        assert!(!loader.is_active_document_context(TEST_CONTEXT_ID).unwrap());
        assert_eq!(loader.resource_document_context_id().unwrap(), candidate);
    }

    #[test]
    fn reader_delivers_input_for_the_assigned_document_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let expected = pointer_move(12.0);
        write_message(&mut browser, &expected).unwrap();

        let received = loader.recv_control_timeout(Duration::from_secs(5)).unwrap();

        assert_eq!(received, expected);
    }

    #[test]
    fn reader_rejects_input_for_another_document_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let stale_input = message(
            0,
            IpcMessageKind::BrowserPointerMove {
                document_context_id: [8; 16],
                client_x: 12.0,
                client_y: 20.0,
                buttons: 0,
                modifiers: Default::default(),
            },
        );

        write_message(&mut browser, &stale_input).unwrap();

        let error = loader
            .recv_control_timeout(Duration::from_secs(5))
            .expect_err("input for another document context must close the connection");

        assert!(matches!(error, ScriptResourceError::Failed(detail)
            if detail.contains("connection closed")));
    }

    #[test]
    fn ready_to_commit_uses_prepared_document_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        let candidate = [11; 16];

        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();
        loader.prepare_document_context(candidate).unwrap();
        loader.send_document_ready_to_commit().unwrap();

        let ready = read_message(&mut browser).unwrap();

        assert_eq!(ready.request_id, 0);
        assert!(matches!(
            ready.kind,
            IpcMessageKind::DocumentContextReadyToCommit {
                document_context_id
            } if document_context_id == candidate
        ));
    }

    #[test]
    fn renderer_frame_uses_prepared_document_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        let candidate = [10; 16];

        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();
        loader.prepare_document_context(candidate).unwrap();

        let pixels = [0x0012_3456; 4];
        loader.send_renderer_frame(2, 2, &pixels).unwrap();

        let header = read_message(&mut browser).unwrap();
        let frame = katz_ipc::read_renderer_frame_payload(&mut browser, header, candidate).unwrap();

        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 2);
        assert_eq!(frame.pixels, pixels);
    }

    #[test]
    fn renderer_frame_is_sent_over_the_live_ipc_connection() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();

        let expected_pixels = [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0x0012_3456];

        let frame_id = loader.send_renderer_frame(2, 2, &expected_pixels).unwrap();

        let header = read_message(&mut browser).unwrap();
        let frame =
            katz_ipc::read_renderer_frame_payload(&mut browser, header, TEST_CONTEXT_ID).unwrap();

        assert_eq!(frame.frame_id, frame_id);
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 2);
        assert_eq!(frame.pixels, expected_pixels);
    }

    #[test]
    fn html_video_pcm_frame_is_sent_with_prepared_document_context() {
        let (renderer, mut browser) = connected_tcp_pair();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let reader = renderer.try_clone().unwrap();
        let loader = IpcResourceLoader::new(reader, renderer, TEST_CONTEXT_ID).unwrap();
        loader.commit_document_context(TEST_CONTEXT_ID).unwrap();

        let candidate = [12; 16];
        loader.prepare_document_context(candidate).unwrap();

        let expected_samples = [0.0_f32, 0.25, -0.5, 0.75, -1.0, 1.0];
        let frame_id = loader
            .send_html_video_pcm_frame(17, 48_000, 2, 1_250_000, &expected_samples)
            .unwrap();

        let header = read_message(&mut browser).unwrap();
        let frame =
            katz_ipc::read_renderer_audio_frame_payload(&mut browser, header, candidate).unwrap();

        assert_eq!(frame.node_index, 17);
        assert_eq!(frame.frame_id, frame_id);
        assert_eq!(frame.frame_id, 1);
        assert_eq!(frame.sample_rate, 48_000);
        assert_eq!(frame.channels, 2);
        assert_eq!(frame.timestamp_micros, 1_250_000);
        assert_eq!(frame.samples, expected_samples);
    }
}
