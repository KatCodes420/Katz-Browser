//! Browser-owned host for a persistent, isolated renderer process.
//!
//! The browser process owns navigation and network access. The renderer gets
//! the document bytes and must request every subresource through this host.

use std::{
    collections::{HashSet, VecDeque},
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(not(windows))]
use std::process::Child;

#[cfg(target_os = "linux")]
use std::process::Stdio;

use katz_broker::ResourceManager;
use katz_ipc::{
    AssembledRendererAudioFrame, AssembledRendererFrame, HtmlVideoAudioStatus,
    HtmlVideoPlaybackCommand, IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind,
    MAX_IPC_HTML_VIDEO_NODES, MAX_IPC_HTML_VIDEO_TIME_MICROS, read_message,
    read_renderer_audio_frame_payload, read_renderer_frame_payload, write_document_response,
    write_message,
};
use katz_net::KatzNetworkLoader;
use url::Url;

#[cfg(windows)]
use katz_sandbox::{RendererLaunchMode, SandboxedRenderer, spawn_renderer_with_mode};

enum RendererProcessEvent {
    Message(IpcMessage),
    Frame(AssembledRendererFrame),
    AudioFrame(AssembledRendererAudioFrame),
}

enum RendererProcessOwner {
    #[cfg(windows)]
    Windows(Option<SandboxedRenderer>),
    #[cfg(target_os = "linux")]
    Linux {
        child: Option<Child>,
        cgroup: Option<katz_sandbox::RendererCgroup>,
    },
    #[cfg(all(not(windows), not(target_os = "linux")))]
    Child(Option<Child>),
}

impl RendererProcessOwner {
    #[cfg(windows)]
    fn shutdown(&mut self, timeout: Duration) -> io::Result<()> {
        let renderer = match self {
            Self::Windows(renderer) => renderer,
        };

        if let Some(renderer) = renderer.take() {
            renderer
                .shutdown(timeout)
                .map_err(|error| io::Error::other(error.to_string()))?;
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn shutdown(&mut self, timeout: Duration) -> io::Result<()> {
        let (child, cgroup) = match self {
            Self::Linux { child, cgroup } => (child, cgroup),
        };

        let wait_result = if let Some(mut child) = child.take() {
            let deadline = Instant::now() + timeout;

            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        break if status.success() {
                            Ok(())
                        } else {
                            Err(io::Error::other("renderer process exited unsuccessfully"))
                        };
                    }
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "renderer process did not exit before deadline",
                        ));
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(error);
                    }
                }
            }
        } else {
            Ok(())
        };

        // The child has exited or been killed and reaped before removing its
        // cgroup. Keep cleanup errors visible to the caller.
        let cleanup_result = cgroup
            .as_mut()
            .map(katz_sandbox::RendererCgroup::cleanup)
            .unwrap_or(Ok(()));

        match wait_result {
            Err(error) => Err(error),
            Ok(()) => cleanup_result,
        }
    }

    #[cfg(all(not(windows), not(target_os = "linux")))]
    fn shutdown(&mut self, timeout: Duration) -> io::Result<()> {
        let child = match self {
            Self::Child(child) => child,
        };

        let Some(mut child) = child.take() else {
            return Ok(());
        };

        let deadline = Instant::now() + timeout;

        loop {
            if let Some(status) = child.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other("renderer process exited unsuccessfully"))
                };
            }

            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "renderer process did not exit before deadline",
                ));
            }

            thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(windows)]
    fn terminate(&mut self) {
        let renderer = match self {
            Self::Windows(renderer) => renderer,
        };
        // Dropping the final Job Object handle kills the renderer.
        drop(renderer.take());
    }

    #[cfg(target_os = "linux")]
    fn terminate(&mut self) {
        let (child, cgroup) = match self {
            Self::Linux { child, cgroup } => (child, cgroup),
        };

        if let Some(mut child) = child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        if let Some(cgroup) = cgroup.as_mut() {
            let _ = cgroup.cleanup();
        }
    }

    #[cfg(all(not(windows), not(target_os = "linux")))]
    fn terminate(&mut self) {
        let child = match self {
            Self::Child(child) => child,
        };
        if let Some(mut child) = child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for RendererProcessOwner {
    fn drop(&mut self) {
        self.terminate();
    }
}

type SpawnedRenderer = (
    RendererProcessOwner,
    Box<dyn Write + Send>,
    Box<dyn Read + Send>,
    u32,
);

#[cfg(target_os = "linux")]
fn require_renderer_cgroup<T>(cgroup: Option<T>) -> io::Result<T> {
    cgroup.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "isolated Linux renderer requires KATZ_RENDERER_CGROUP_ROOT to name a delegated cgroup v2 root with CPU, memory, and pids controllers enabled",
        )
    })
}

fn spawn_renderer_process() -> io::Result<SpawnedRenderer> {
    let executable = std::env::current_exe()?;

    #[cfg(windows)]
    {
        let mut renderer =
            spawn_renderer_with_mode(&executable, RendererLaunchMode::DocumentTransfer)
                .map_err(|error| io::Error::other(error.to_string()))?;

        let process_id = renderer.process_id();
        let input = renderer.take_stdin().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdin unavailable")
        })?;
        let output = renderer.take_stdout().ok_or_else(|| {
            io::Error::new(io::ErrorKind::BrokenPipe, "renderer stdout unavailable")
        })?;

        Ok((
            RendererProcessOwner::Windows(Some(renderer)),
            Box::new(input),
            Box::new(output),
            process_id,
        ))
    }

    #[cfg(target_os = "linux")]
    {
        // If a delegation root is configured, prepare a resource-limited
        // cgroup before starting the renderer. No host hierarchy is modified.
        let cgroup = Some(require_renderer_cgroup(
            katz_sandbox::RendererCgroup::prepare_from_env()?,
        )?);

        let mut command = katz_sandbox::renderer_command(
            &executable,
            &["--renderer-document-process"],
            cgroup.as_ref(),
        )?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = command.spawn()?;
        let process_id = child.id();

        let input = match child.stdin.take() {
            Some(input) => input,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(mut cgroup) = cgroup {
                    let _ = cgroup.cleanup();
                }
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "renderer stdin unavailable",
                ));
            }
        };

        let output = match child.stdout.take() {
            Some(output) => output,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(mut cgroup) = cgroup {
                    let _ = cgroup.cleanup();
                }
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "renderer stdout unavailable",
                ));
            }
        };

        Ok((
            RendererProcessOwner::Linux {
                child: Some(child),
                cgroup,
            },
            Box::new(input),
            Box::new(output),
            process_id,
        ))
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = executable;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "isolated renderer sandbox is not implemented for {}",
                std::env::consts::OS
            ),
        ))
    }
}

fn read_renderer_event<R: Read>(
    reader: &mut R,
    expected_context_id: [u8; 16],
) -> io::Result<RendererProcessEvent> {
    let message = read_message(reader)?;

    if matches!(&message.kind, IpcMessageKind::RendererFrameStart { .. }) {
        let frame = read_renderer_frame_payload(reader, message, expected_context_id)?;
        return Ok(RendererProcessEvent::Frame(frame));
    }

    if matches!(
        &message.kind,
        IpcMessageKind::RendererHtmlVideoPcmFrameStart { .. }
    ) {
        let frame = read_renderer_audio_frame_payload(reader, message, expected_context_id)?;
        return Ok(RendererProcessEvent::AudioFrame(frame));
    }

    Ok(RendererProcessEvent::Message(message))
}

const RENDERER_EVENT_CHANNEL_CAPACITY: usize = 16;

fn spawn_renderer_reader<R>(
    mut output: R,
    expected_context_id: [u8; 16],
) -> io::Result<(Receiver<io::Result<RendererProcessEvent>>, JoinHandle<()>)>
where
    R: Read + Send + 'static,
{
    let (sender, events) = mpsc::sync_channel(RENDERER_EVENT_CHANNEL_CAPACITY);
    let reader = thread::Builder::new()
        .name("katz-renderer-ipc-reader".to_owned())
        .spawn(move || {
            loop {
                let result = read_renderer_event(&mut output, expected_context_id);
                let finished = result.is_err();

                if sender.send(result).is_err() || finished {
                    break;
                }
            }
        })?;

    Ok((events, reader))
}

fn receive_renderer_event(
    receiver: &Receiver<io::Result<RendererProcessEvent>>,
    timeout: Duration,
) -> io::Result<RendererProcessEvent> {
    match receiver.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "renderer process event timed out",
        )),
        Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "renderer process output closed",
        )),
    }
}

fn handle_broker_message<W: Write>(
    input: &mut W,
    manager: &mut ResourceManager,
    message: &IpcMessage,
) -> io::Result<()> {
    match &message.kind {
        IpcMessageKind::ResourceRequest { .. } => manager
            .handle_resource_request(message)
            .map_err(|error| io::Error::other(error.to_string())),

        IpcMessageKind::ResourceCancel { .. } => {
            let acknowledgement = manager
                .handle_resource_cancel(message)
                .map_err(|error| io::Error::other(error.to_string()))?;
            write_message(input, &acknowledgement)
        }

        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "renderer sent an unexpected message to the browser host",
        )),
    }
}

fn flush_resource_batches<W: Write>(
    input: &mut W,
    manager: &mut ResourceManager,
) -> io::Result<()> {
    while let Some(batch) = manager.try_next_response_batch() {
        for message in &batch.messages {
            write_message(input, message)?;
        }

        manager
            .complete_response_delivery(batch.request_id)
            .map_err(|error| io::Error::other(error.to_string()))?;
    }

    Ok(())
}

const MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM: usize = 8 * 1024 * 1024;
const MAX_HTML_VIDEO_AUDIO_RING_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct RendererHtmlVideoMediaBudgetUsage {
    audio_ring_bytes: usize,
}

#[derive(Clone, Default)]
pub struct RendererHtmlVideoMediaBudget {
    usage: Arc<Mutex<RendererHtmlVideoMediaBudgetUsage>>,
}

/// Clones share a reservation. The allocation budget is released only
/// after the final owner drops its reservation.
#[derive(Clone)]
pub struct RendererHtmlVideoMediaReservation {
    _lease: Arc<RendererHtmlVideoMediaReservationLease>,
}

struct RendererHtmlVideoMediaReservationLease {
    usage: Arc<Mutex<RendererHtmlVideoMediaBudgetUsage>>,
    bytes: usize,
}

impl RendererHtmlVideoMediaBudget {
    fn lock_usage(&self) -> std::sync::MutexGuard<'_, RendererHtmlVideoMediaBudgetUsage> {
        self.usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn make_reservation(&self, bytes: usize) -> RendererHtmlVideoMediaReservation {
        RendererHtmlVideoMediaReservation {
            _lease: Arc::new(RendererHtmlVideoMediaReservationLease {
                usage: Arc::clone(&self.usage),
                bytes,
            }),
        }
    }

    /// Reserve the actual f32 ring-buffer allocation used by host-side audio.
    pub fn try_reserve_audio_ring_buffer(
        &self,
        bytes: usize,
    ) -> io::Result<RendererHtmlVideoMediaReservation> {
        if bytes == 0 || bytes > MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM {
            return Err(io::Error::other(
                "HTML video audio ring buffer exceeds the per-stream memory limit",
            ));
        }

        let mut usage = self.lock_usage();
        let next_bytes = usage
            .audio_ring_bytes
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("HTML video audio budget overflow"))?;

        if next_bytes > MAX_HTML_VIDEO_AUDIO_RING_BYTES {
            return Err(io::Error::other(
                "shared HTML video audio ring-buffer budget exhausted",
            ));
        }

        usage.audio_ring_bytes = next_bytes;
        drop(usage);

        Ok(self.make_reservation(bytes))
    }

    #[cfg(test)]
    fn usage_for_test(&self) -> (usize, usize, usize) {
        (0, 0, self.lock_usage().audio_ring_bytes)
    }
}

impl Drop for RendererHtmlVideoMediaReservationLease {
    fn drop(&mut self) {
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        usage.audio_ring_bytes = usage.audio_ring_bytes.saturating_sub(self.bytes);
    }
}

const MAX_PENDING_HTML_VIDEO_AUDIO_EVENTS: usize = 16;

pub struct RendererHtmlVideoPlaybackEvent {
    pub node_index: usize,
    pub command: HtmlVideoPlaybackCommand,
    pub media_time_seconds: f64,
}

/// Ordered audio events produced by one isolated HTML video renderer.
///
/// PCM packets and playback commands share one queue so seek and pause
/// transitions cannot be reordered relative to decoded audio.
pub struct RendererHtmlVideoAudioStatusEvent {
    pub node_index: usize,
    pub status: HtmlVideoAudioStatus,
    pub media_time_seconds: f64,
    pub playing: bool,
}

pub enum RendererHtmlVideoAudioEvent {
    PcmFrame(AssembledRendererAudioFrame),
    Playback(RendererHtmlVideoPlaybackEvent),
    Status(RendererHtmlVideoAudioStatusEvent),
}

/// Tracks the distinct HTML video node IDs authorized for one renderer document.
#[derive(Default)]
struct RendererHtmlVideoNodeAdmission {
    node_indices: HashSet<u32>,
}

impl RendererHtmlVideoNodeAdmission {
    fn admit(&mut self, node_index: u32) -> io::Result<()> {
        if self.node_indices.contains(&node_index) {
            return Ok(());
        }

        if self.node_indices.len() >= MAX_IPC_HTML_VIDEO_NODES {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "renderer exceeded the per-document HTML video node limit",
            ));
        }

        self.node_indices.insert(node_index);
        Ok(())
    }
}

/// Owns a persistent renderer and its browser-authorized resource connection.
///
/// The initial navigation is fetched by the browser, transferred to the child,
/// parsed there, and committed only after the child returns a first frame and
/// an explicit ready-to-commit message.
pub struct RendererProcessHost {
    input: Option<Box<dyn Write + Send>>,
    events: Receiver<io::Result<RendererProcessEvent>>,
    reader: Option<JoinHandle<()>>,
    process: Option<RendererProcessOwner>,
    manager: ResourceManager,
    document_context_id: [u8; 16],
    latest_frame: Option<AssembledRendererFrame>,
    final_url: Url,
    pending_navigation: Option<String>,
    pending_html_video_audio: VecDeque<RendererHtmlVideoAudioEvent>,
    html_video_node_admission: RendererHtmlVideoNodeAdmission,
    last_html_video_audio_frame_id: u64,
}

fn take_pending_html_video_audio_events(
    pending: &mut VecDeque<RendererHtmlVideoAudioEvent>,
    max_events: usize,
) -> Vec<RendererHtmlVideoAudioEvent> {
    let count = max_events.min(pending.len());
    pending.drain(..count).collect()
}

impl RendererProcessHost {
    /// Fetch and start one document in a dedicated renderer process.
    pub fn launch(url: &Url) -> Result<Self, Box<dyn std::error::Error>> {
        Self::launch_with_html_video_media_budget(url, RendererHtmlVideoMediaBudget::default())
    }

    pub fn launch_with_html_video_media_budget(
        url: &Url,
        _budget: RendererHtmlVideoMediaBudget,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let network = KatzNetworkLoader::new().map_err(|error| {
            io::Error::other(format!("network loader initialization failed: {error:?}"))
        })?;
        let mut manager = ResourceManager::new(network);

        let document = manager
            .fetch_navigation_document(url)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let document_context_id = *document.context_id.as_bytes();

        let (process, mut input, output, expected_process_id) = spawn_renderer_process()?;

        let (events, reader) = spawn_renderer_reader(output, document_context_id)?;

        let hello = receive_renderer_event(&events, Duration::from_secs(5))?;
        match hello {
            RendererProcessEvent::Message(message) => match message.kind {
                IpcMessageKind::RendererHello { process_id }
                    if message.request_id == 1 && process_id == expected_process_id => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer identity handshake failed",
                    )
                    .into());
                }
            },
            RendererProcessEvent::Frame(_) | RendererProcessEvent::AudioFrame(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer sent media before its identity handshake",
                )
                .into());
            }
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 1,
                kind: IpcMessageKind::BrowserReady,
            },
        )?;

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextAssigned {
                    document_context_id,
                    document_url: document.final_url.as_str().to_owned(),
                },
            },
        )?;

        write_document_response(
            &mut input,
            document_context_id,
            &document.content_type,
            document.body.as_bytes(),
        )?;

        let startup_deadline = Instant::now() + Duration::from_secs(30);
        let mut ready_to_commit = false;
        let mut first_frame: Option<AssembledRendererFrame> = None;

        while !ready_to_commit || first_frame.is_none() {
            if Instant::now() >= startup_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "renderer did not finish its initial document before the deadline",
                )
                .into());
            }

            flush_resource_batches(&mut input, &mut manager)?;

            match events.recv_timeout(Duration::from_millis(10)) {
                Ok(Ok(RendererProcessEvent::Frame(frame))) => {
                    if first_frame
                        .as_ref()
                        .is_some_and(|previous| frame.frame_id <= previous.frame_id)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "renderer frame IDs did not advance during startup",
                        )
                        .into());
                    }
                    first_frame = Some(frame);
                }
                Ok(Ok(RendererProcessEvent::AudioFrame(_))) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "renderer sent HTML video PCM before startup committed",
                    )
                    .into());
                }
                Ok(Ok(RendererProcessEvent::Message(message))) => match &message.kind {
                    IpcMessageKind::ResourceRequest { .. }
                    | IpcMessageKind::ResourceCancel { .. } => {
                        handle_broker_message(&mut input, &mut manager, &message)?;
                    }
                    IpcMessageKind::DocumentContextReadyToCommit {
                        document_context_id: ready_context,
                    } if message.request_id == 0 && *ready_context == document_context_id => {
                        ready_to_commit = true;
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "renderer sent an unexpected startup message",
                        )
                        .into());
                    }
                },
                Ok(Err(error)) => return Err(error.into()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "renderer IPC closed during startup",
                    )
                    .into());
                }
            }
        }

        if manager
            .commit_navigation(document.context_id)
            .map_err(|error| io::Error::other(error.to_string()))?
            .is_some()
        {
            return Err(io::Error::other(
                "new renderer unexpectedly replaced an existing document context",
            )
            .into());
        }

        write_message(
            &mut input,
            &IpcMessage {
                protocol_version: IPC_PROTOCOL_VERSION,
                request_id: 0,
                kind: IpcMessageKind::DocumentContextCommitted {
                    document_context_id,
                },
            },
        )?;

        Ok(Self {
            input: Some(input),
            events,
            reader: Some(reader),
            process: Some(process),
            manager,
            document_context_id,
            latest_frame: first_frame,
            pending_navigation: None,
            pending_html_video_audio: VecDeque::new(),
            html_video_node_admission: RendererHtmlVideoNodeAdmission::default(),
            last_html_video_audio_frame_id: 0,
            final_url: document.final_url,
        })
    }

    /// The browser-verified final URL after redirects.
    pub fn final_url(&self) -> &Url {
        &self.final_url
    }

    /// Take a top-level navigation request received from this renderer.
    pub fn take_navigation_request(&mut self) -> Option<String> {
        self.pending_navigation.take()
    }

    /// The browser-issued context identifier bound to this renderer.
    pub fn document_context_id(&self) -> [u8; 16] {
        self.document_context_id
    }

    /// Latest complete page frame received from the renderer.
    pub fn latest_frame(&self) -> Option<&AssembledRendererFrame> {
        self.latest_frame.as_ref()
    }

    /// Take ordered PCM packets and playback commands from the isolated renderer.
    pub fn take_html_video_audio_events(&mut self) -> Vec<RendererHtmlVideoAudioEvent> {
        self.take_html_video_audio_events_up_to(usize::MAX)
    }

    /// Take at most `max_events`, leaving the rest in the bounded host queue.
    pub fn take_html_video_audio_events_up_to(
        &mut self,
        max_events: usize,
    ) -> Vec<RendererHtmlVideoAudioEvent> {
        take_pending_html_video_audio_events(&mut self.pending_html_video_audio, max_events)
    }

    /// Take playback commands and discard audio data for playback-only smoke tests.
    ///
    /// Production GUI handling must use `take_html_video_audio_events` so PCM
    /// packets, playback commands and status transitions remain ordered.
    pub fn take_html_video_playback_events(&mut self) -> Vec<RendererHtmlVideoPlaybackEvent> {
        self.pending_html_video_audio
            .drain(..)
            .filter_map(|event| match event {
                RendererHtmlVideoAudioEvent::Playback(command) => Some(command),
                RendererHtmlVideoAudioEvent::PcmFrame(_)
                | RendererHtmlVideoAudioEvent::Status(_) => None,
            })
            .collect()
    }

    /// Drain renderer messages, authorize resource work and collect new frames.
    ///
    /// Returns true when at least one newer frame was received.
    pub fn poll(&mut self) -> io::Result<bool> {
        let mut frame_changed = false;

        for _ in 0..64 {
            // Do not dequeue an event that cannot be retained. Leaving it in
            // the bounded reader channel applies backpressure to the child
            // without losing PCM packets or treating temporary congestion
            // as a renderer protocol failure.
            if self.pending_html_video_audio.len() >= MAX_PENDING_HTML_VIDEO_AUDIO_EVENTS {
                break;
            }

            match self.events.try_recv() {
                Ok(Ok(RendererProcessEvent::Frame(frame))) => {
                    if self
                        .latest_frame
                        .as_ref()
                        .is_some_and(|previous| frame.frame_id <= previous.frame_id)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "renderer frame ID did not advance",
                        ));
                    }

                    self.latest_frame = Some(frame);
                    frame_changed = true;
                }
                Ok(Ok(RendererProcessEvent::AudioFrame(frame))) => {
                    self.html_video_node_admission.admit(frame.node_index)?;
                    advance_html_video_audio_frame_id(
                        &mut self.last_html_video_audio_frame_id,
                        frame.frame_id,
                    )?;
                    if self.pending_html_video_audio.len() >= MAX_PENDING_HTML_VIDEO_AUDIO_EVENTS {
                        return Err(io::Error::other("HTML video audio event queue is full"));
                    }

                    self.pending_html_video_audio
                        .push_back(RendererHtmlVideoAudioEvent::PcmFrame(frame));
                }
                Ok(Ok(RendererProcessEvent::Message(message))) => match &message.kind {
                    IpcMessageKind::RendererHtmlVideoAudioStatus {
                        document_context_id,
                        node_index,
                        status,
                        media_time_micros,
                        playing,
                    } => {
                        if message.request_id != 0
                            || *document_context_id != self.document_context_id
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "HTML video audio status has an invalid document context",
                            ));
                        }
                        self.html_video_node_admission.admit(*node_index)?;
                        if self.pending_html_video_audio.len()
                            >= MAX_PENDING_HTML_VIDEO_AUDIO_EVENTS
                        {
                            return Err(io::Error::other("HTML video audio event queue is full"));
                        }
                        self.pending_html_video_audio.push_back(
                            RendererHtmlVideoAudioEvent::Status(
                                RendererHtmlVideoAudioStatusEvent {
                                    node_index: *node_index as usize,
                                    status: *status,
                                    media_time_seconds: *media_time_micros as f64 / 1_000_000.0,
                                    playing: *playing,
                                },
                            ),
                        );
                    }
                    IpcMessageKind::RendererHtmlVideoPlayback {
                        document_context_id,
                        node_index,
                        command,
                        media_time_micros,
                    } => {
                        if message.request_id != 0
                            || *document_context_id != self.document_context_id
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "HTML video playback command has an invalid document context",
                            ));
                        }
                        self.html_video_node_admission.admit(*node_index)?;
                        if self.pending_html_video_audio.len()
                            >= MAX_PENDING_HTML_VIDEO_AUDIO_EVENTS
                        {
                            return Err(io::Error::other("HTML video audio event queue is full"));
                        }
                        self.pending_html_video_audio.push_back(
                            RendererHtmlVideoAudioEvent::Playback(RendererHtmlVideoPlaybackEvent {
                                node_index: *node_index as usize,
                                command: *command,
                                media_time_seconds: *media_time_micros as f64 / 1_000_000.0,
                            }),
                        );
                    }
                    IpcMessageKind::RendererNavigationRequest {
                        document_context_id,
                        destination,
                    } => {
                        if *document_context_id != self.document_context_id {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "navigation request does not belong to the active renderer",
                            ));
                        }
                        if self.pending_navigation.is_none() {
                            self.pending_navigation = Some(destination.clone());
                        }
                    }
                    _ => {
                        let input = self.input.as_mut().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed")
                        })?;
                        handle_broker_message(input, &mut self.manager, &message)?;
                    }
                },
                Ok(Err(error)) => return Err(error),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "renderer IPC reader disconnected",
                    ));
                }
            }
        }

        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed"))?;
        flush_resource_batches(input, &mut self.manager)?;

        Ok(frame_changed)
    }

    /// Send a new logical page viewport to this renderer's active document.
    pub fn send_viewport_resize(&mut self, width: u32, height: u32) -> io::Result<()> {
        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::BrowserViewportResize {
                document_context_id: self.document_context_id,
                width,
                height,
            },
        };

        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed"))?;

        write_message(input, &message)
    }

    /// Send the trusted audio timeline for one HTML video element to the child.
    pub fn send_html_video_audio_clock(
        &mut self,
        node_index: usize,
        media_time_seconds: f64,
        audio_available: bool,
        playing: bool,
    ) -> io::Result<()> {
        if !media_time_seconds.is_finite() || media_time_seconds < 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTML video audio clock position is invalid",
            ));
        }

        let media_time_micros = (media_time_seconds * 1_000_000.0).round();
        if !media_time_micros.is_finite()
            || media_time_micros > MAX_IPC_HTML_VIDEO_TIME_MICROS as f64
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTML video audio clock position exceeds IPC policy",
            ));
        }

        let node_index = u32::try_from(node_index).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTML video DOM node index exceeds IPC policy",
            )
        })?;

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind: IpcMessageKind::BrowserHtmlVideoAudioClock {
                document_context_id: self.document_context_id,
                node_index,
                media_time_micros: media_time_micros as u64,
                audio_available,
                playing,
            },
        };
        message.validate()?;

        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed"))?;
        write_message(input, &message)
    }

    /// Send one validated browser input event to this renderer's active document.
    pub fn send_input_message(&mut self, kind: IpcMessageKind) -> io::Result<()> {
        let event_context = match &kind {
            IpcMessageKind::BrowserPointerMove {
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
            } => *document_context_id,

            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "only browser input messages can be sent through this method",
                ));
            }
        };

        if event_context != self.document_context_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "input event document context does not match the active renderer",
            ));
        }

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind,
        };

        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed"))?;

        write_message(input, &message)
    }

    /// Gracefully stop the renderer, then release its process and reader thread.
    pub fn shutdown(&mut self, timeout: Duration) -> io::Result<()> {
        if self.process.is_none() {
            return Ok(());
        }

        let shutdown_request_id = 2;
        let shutdown_message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: shutdown_request_id,
            kind: IpcMessageKind::Shutdown,
        };

        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed"))?;
        write_message(input, &shutdown_message)?;

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "renderer did not acknowledge shutdown",
                ));
            }

            match receive_renderer_event(&self.events, remaining)? {
                RendererProcessEvent::Frame(frame) => {
                    self.latest_frame = Some(frame);
                }
                RendererProcessEvent::AudioFrame(_) => {}
                RendererProcessEvent::Message(message)
                    if message.request_id == shutdown_request_id
                        && message.kind == IpcMessageKind::ShutdownAck =>
                {
                    break;
                }
                RendererProcessEvent::Message(message) => {
                    if matches!(
                        &message.kind,
                        IpcMessageKind::RendererNavigationRequest { .. }
                    ) {
                        continue;
                    }
                    let input = self.input.as_mut().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "renderer input is closed")
                    })?;
                    handle_broker_message(input, &mut self.manager, &message)?;
                    flush_resource_batches(input, &mut self.manager)?;
                }
            }
        }

        self.input.take();

        if let Some(mut process) = self.process.take() {
            process.shutdown(timeout)?;
        }

        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .map_err(|_| io::Error::other("renderer IPC reader thread panicked"))?;
        }

        Ok(())
    }
}

impl Drop for RendererProcessHost {
    fn drop(&mut self) {
        if self.process.is_some() {
            if let Some(input) = self.input.as_mut() {
                let _ = write_message(
                    input,
                    &IpcMessage {
                        protocol_version: IPC_PROTOCOL_VERSION,
                        request_id: 2,
                        kind: IpcMessageKind::Shutdown,
                    },
                );
            }

            self.input.take();

            if let Some(mut process) = self.process.take() {
                process.terminate();
            }
        }

        // The process has been terminated above. Detach the reader here:
        // dropping the receiver after this method returns releases a reader
        // that may currently be blocked on the bounded event channel.
        drop(self.reader.take());
    }
}

fn advance_html_video_audio_frame_id(
    last_frame_id: &mut u64,
    next_frame_id: u64,
) -> io::Result<()> {
    if next_frame_id <= *last_frame_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTML video PCM frame ID did not advance",
        ));
    }

    *last_frame_id = next_frame_id;
    Ok(())
}

#[cfg(test)]
mod renderer_host_tests {
    use super::*;
    use std::io::Cursor;

    fn hello_message(process_id: u32) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 1,
            kind: IpcMessageKind::RendererHello { process_id },
        }
    }

    fn host_with_message(message: IpcMessage) -> RendererProcessHost {
        message
            .validate()
            .expect("test message must be structurally valid");

        let (sender, events) = mpsc::sync_channel::<io::Result<RendererProcessEvent>>(1);

        assert!(
            sender
                .send(Ok(RendererProcessEvent::Message(message)))
                .is_ok()
        );

        RendererProcessHost {
            input: None,
            events,
            reader: None,
            process: None,
            manager: ResourceManager::new(
                KatzNetworkLoader::new().expect("network loader should initialize"),
            ),
            document_context_id: [0x11; 16],
            latest_frame: None,
            final_url: Url::parse("https://example.test/").unwrap(),
            pending_navigation: None,
            pending_html_video_audio: VecDeque::new(),
            html_video_node_admission: RendererHtmlVideoNodeAdmission::default(),
            last_html_video_audio_frame_id: 0,
        }
    }

    fn foreign_context_message(kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind,
        }
    }

    #[test]
    fn rejects_navigation_request_for_another_document_context() {
        let message = foreign_context_message(IpcMessageKind::RendererNavigationRequest {
            document_context_id: [0x22; 16],
            destination: "https://attacker.example/".to_owned(),
        });

        let mut host = host_with_message(message);
        let error = host
            .poll()
            .expect_err("foreign navigation must be rejected");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(host.pending_navigation.is_none());
    }

    #[test]
    fn rejects_video_playback_for_another_document_context() {
        let message = foreign_context_message(IpcMessageKind::RendererHtmlVideoPlayback {
            document_context_id: [0x22; 16],
            node_index: 1,
            command: HtmlVideoPlaybackCommand::Pause,
            media_time_micros: 0,
        });

        let mut host = host_with_message(message);
        let error = host.poll().expect_err("foreign playback must be rejected");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(host.pending_html_video_audio.is_empty());
        assert!(host.html_video_node_admission.node_indices.is_empty());
    }

    #[test]
    fn rejects_video_audio_status_for_another_document_context() {
        let message = foreign_context_message(IpcMessageKind::RendererHtmlVideoAudioStatus {
            document_context_id: [0x22; 16],
            node_index: 1,
            status: HtmlVideoAudioStatus::Unavailable,
            media_time_micros: 0,
            playing: false,
        });

        let mut host = host_with_message(message);
        let error = host
            .poll()
            .expect_err("foreign audio status must be rejected");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(host.pending_html_video_audio.is_empty());
        assert!(host.html_video_node_admission.node_indices.is_empty());
    }

    #[test]
    fn html_video_audio_ring_budget_is_bounded_and_released_by_owners() {
        let budget = RendererHtmlVideoMediaBudget::default();

        assert!(
            budget
                .try_reserve_audio_ring_buffer(MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM + 1)
                .is_err()
        );

        let first = budget
            .try_reserve_audio_ring_buffer(MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM)
            .unwrap();
        let second = budget
            .try_reserve_audio_ring_buffer(MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM)
            .unwrap();

        assert!(
            budget.try_reserve_audio_ring_buffer(1).is_err(),
            "aggregate audio ring memory must remain bounded"
        );
        assert_eq!(
            budget.usage_for_test(),
            (0, 0, MAX_HTML_VIDEO_AUDIO_RING_BYTES)
        );

        let worker_owner = first.clone();
        drop(first);
        assert_eq!(
            budget.usage_for_test(),
            (0, 0, MAX_HTML_VIDEO_AUDIO_RING_BYTES)
        );

        drop(worker_owner);
        assert_eq!(
            budget.usage_for_test(),
            (0, 0, MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM)
        );

        drop(second);
        assert_eq!(budget.usage_for_test(), (0, 0, 0));
    }

    #[test]
    fn bounded_audio_event_dequeue_preserves_order_and_retains_remainder() {
        let playback_event = |node_index, command, media_time_seconds| {
            RendererHtmlVideoAudioEvent::Playback(RendererHtmlVideoPlaybackEvent {
                node_index,
                command,
                media_time_seconds,
            })
        };

        let mut pending = VecDeque::from([
            playback_event(11, HtmlVideoPlaybackCommand::Play, 1.0),
            playback_event(12, HtmlVideoPlaybackCommand::Pause, 2.0),
            playback_event(
                13,
                HtmlVideoPlaybackCommand::Seek {
                    resume_after_seek: true,
                },
                3.0,
            ),
        ]);

        let first = take_pending_html_video_audio_events(&mut pending, 2);
        let first_nodes: Vec<usize> = first
            .into_iter()
            .map(|event| match event {
                RendererHtmlVideoAudioEvent::Playback(event) => event.node_index,
                _ => panic!("expected playback event"),
            })
            .collect();

        assert_eq!(first_nodes, vec![11, 12]);
        assert_eq!(pending.len(), 1);

        let second = take_pending_html_video_audio_events(&mut pending, 2);
        let second_nodes: Vec<usize> = second
            .into_iter()
            .map(|event| match event {
                RendererHtmlVideoAudioEvent::Playback(event) => event.node_index,
                _ => panic!("expected playback event"),
            })
            .collect();

        assert_eq!(second_nodes, vec![13]);
        assert!(pending.is_empty());
        assert!(take_pending_html_video_audio_events(&mut pending, 1).is_empty());
    }

    #[test]
    fn html_video_audio_frame_ids_must_advance_strictly() {
        let mut last_frame_id = 0;

        advance_html_video_audio_frame_id(&mut last_frame_id, 1).unwrap();
        advance_html_video_audio_frame_id(&mut last_frame_id, 2).unwrap();
        assert_eq!(last_frame_id, 2);

        // A replay, duplicate, or backwards frame must fail without
        // changing the last accepted ID.
        for replayed_frame_id in [2, 1, 0] {
            let error = advance_html_video_audio_frame_id(&mut last_frame_id, replayed_frame_id)
                .unwrap_err();

            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(last_frame_id, 2);
        }

        advance_html_video_audio_frame_id(&mut last_frame_id, 3).unwrap();
        assert_eq!(last_frame_id, 3);
    }

    #[test]
    fn html_video_node_admission_is_bounded_and_per_document() {
        let mut first_document = RendererHtmlVideoNodeAdmission::default();

        for node_index in 10..(10 + MAX_IPC_HTML_VIDEO_NODES as u32) {
            first_document.admit(node_index).unwrap();
        }

        // PCM, status, and playback messages for an already admitted node
        // all share the same admission and must remain accepted.
        for _event_kind in 0..3 {
            first_document.admit(10).unwrap();
        }
        assert_eq!(first_document.node_indices.len(), MAX_IPC_HTML_VIDEO_NODES);

        let error = first_document
            .admit(99)
            .expect_err("a fifth unique node must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(first_document.node_indices.len(), MAX_IPC_HTML_VIDEO_NODES);
        assert!(!first_document.node_indices.contains(&99));

        // A newly constructed host has a fresh admission set for its document.
        let mut next_document = RendererHtmlVideoNodeAdmission::default();
        for node_index in 90..(90 + MAX_IPC_HTML_VIDEO_NODES as u32) {
            next_document.admit(node_index).unwrap();
        }
        assert_eq!(next_document.node_indices.len(), MAX_IPC_HTML_VIDEO_NODES);
    }

    #[test]
    fn reader_thread_forwards_message_then_reports_eof() {
        let expected = hello_message(42);
        let mut bytes = Vec::new();
        write_message(&mut bytes, &expected).unwrap();

        let (events, reader) = spawn_renderer_reader(Cursor::new(bytes), [0x51; 16]).unwrap();

        let first = events
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should forward its first message")
            .expect("valid renderer message should be accepted");

        match first {
            RendererProcessEvent::Message(message) => assert_eq!(message, expected),
            RendererProcessEvent::Frame(_) => panic!("unexpected renderer frame"),
            RendererProcessEvent::AudioFrame(_) => panic!("unexpected audio frame"),
        }

        let terminal_error = match events.recv_timeout(Duration::from_secs(2)) {
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("reader should stop after reaching EOF"),
            Err(error) => panic!("reader did not report EOF: {error}"),
        };

        assert_eq!(terminal_error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        ));

        reader.join().expect("reader thread should exit cleanly");
    }

    #[test]
    fn reader_thread_reports_malformed_message_and_stops() {
        // A one-byte JSON payload is not a valid IPC message.
        let bytes = vec![1, 0, 0, 0, b'{'];
        let (events, reader) = spawn_renderer_reader(Cursor::new(bytes), [0x52; 16]).unwrap();

        let error = match events.recv_timeout(Duration::from_secs(2)) {
            Ok(Err(error)) => error,
            Ok(Ok(_)) => panic!("malformed IPC data must not produce an event"),
            Err(error) => panic!("reader did not report malformed input: {error}"),
        };

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        ));

        reader.join().expect("reader thread should exit cleanly");
    }

    #[test]
    fn receive_renderer_event_distinguishes_timeout_and_disconnect() {
        let (sender, receiver) = mpsc::channel();

        let timeout_error = match receive_renderer_event(&receiver, Duration::from_millis(10)) {
            Err(error) => error,
            Ok(_) => panic!("empty channel should time out"),
        };

        assert_eq!(timeout_error.kind(), io::ErrorKind::TimedOut);

        drop(sender);

        let disconnect_error = match receive_renderer_event(&receiver, Duration::from_secs(1)) {
            Err(error) => error,
            Ok(_) => panic!("closed channel should report disconnection"),
        };

        assert_eq!(disconnect_error.kind(), io::ErrorKind::BrokenPipe);
    }

    struct SignallingReader {
        inner: Cursor<Vec<u8>>,
        total_bytes: usize,
        bytes_read: usize,
        completed: Option<mpsc::Sender<()>>,
    }

    impl Read for SignallingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.bytes_read += count;

            if self.bytes_read >= self.total_bytes {
                if let Some(completed) = self.completed.take() {
                    let _ = completed.send(());
                }
            }

            Ok(count)
        }
    }

    #[test]
    fn dropping_full_event_receiver_unblocks_reader_thread() {
        let mut bytes = Vec::new();

        // One more event than the bounded queue can hold makes the reader
        // block while trying to send the final event.
        for process_id in 1..=(RENDERER_EVENT_CHANNEL_CAPACITY as u32 + 1) {
            write_message(&mut bytes, &hello_message(process_id)).unwrap();
        }

        let total_bytes = bytes.len();
        let (completed_sender, completed_receiver) = mpsc::channel();

        let output = SignallingReader {
            inner: Cursor::new(bytes),
            total_bytes,
            bytes_read: 0,
            completed: Some(completed_sender),
        };

        let (events, reader) = spawn_renderer_reader(output, [0x53; 16]).unwrap();

        completed_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("reader should consume all queued input");

        // The channel is full. Dropping the receiver must wake the blocked
        // sender so the detached reader can exit.
        drop(events);

        reader
            .join()
            .expect("reader should exit after its event receiver is dropped");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_renderer_cgroup_policy_tests {
    use super::*;

    #[test]
    fn missing_renderer_cgroup_configuration_fails_closed() {
        let error = require_renderer_cgroup::<()>(None)
            .expect_err("isolated Linux renderer must require a delegated cgroup");

        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error.to_string().contains("KATZ_RENDERER_CGROUP_ROOT"),
            "error should identify the missing configuration"
        );
        assert!(
            error
                .to_string()
                .contains("CPU, memory, and pids controllers"),
            "error should identify the required resource controllers"
        );
    }

    #[test]
    fn configured_renderer_cgroup_is_accepted() {
        assert_eq!(require_renderer_cgroup(Some(42)).unwrap(), 42);
    }
}
