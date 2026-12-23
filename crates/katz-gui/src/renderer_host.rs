//! Browser-owned host for a persistent, isolated renderer process.
//!
//! The browser process owns navigation and network access. The renderer gets
//! the document bytes and must request every subresource through this host.

use std::{
    collections::VecDeque,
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
    AssembledRendererFrame, HtmlVideoPlaybackCommand, IPC_PROTOCOL_VERSION, IpcMessage,
    IpcMessageKind, MAX_IPC_HTML_VIDEO_TIME_MICROS, MAX_IPC_RESOURCE_BODY_BYTES, read_message,
    read_renderer_frame_payload, write_document_response, write_message,
};
use katz_net::KatzNetworkLoader;
use url::Url;

#[cfg(windows)]
use katz_sandbox::{RendererLaunchMode, SandboxedRenderer, spawn_renderer_with_mode};

enum RendererProcessEvent {
    Message(IpcMessage),
    Frame(AssembledRendererFrame),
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
        let cgroup = katz_sandbox::RendererCgroup::prepare_from_env()?;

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

const MAX_RETAINED_HTML_VIDEO_MEDIA_SOURCES: usize = 4;
const MAX_RETAINED_HTML_VIDEO_MEDIA_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTML_VIDEO_AUDIO_RING_BYTES_PER_STREAM: usize = 8 * 1024 * 1024;
const MAX_HTML_VIDEO_AUDIO_RING_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct RendererHtmlVideoMediaBudgetUsage {
    source_count: usize,
    source_bytes: usize,
    audio_ring_bytes: usize,
}

#[derive(Clone, Default)]
pub struct RendererHtmlVideoMediaBudget {
    usage: Arc<Mutex<RendererHtmlVideoMediaBudgetUsage>>,
}

#[derive(Clone, Copy)]
enum RendererHtmlVideoReservationKind {
    Source,
    AudioRing,
}

/// Clones share one reservation. The budget is released only after the
/// final owner of the media allocation drops its reservation.
#[derive(Clone)]
pub struct RendererHtmlVideoMediaReservation {
    _lease: Arc<RendererHtmlVideoMediaReservationLease>,
}

struct RendererHtmlVideoMediaReservationLease {
    usage: Arc<Mutex<RendererHtmlVideoMediaBudgetUsage>>,
    kind: RendererHtmlVideoReservationKind,
    bytes: usize,
}

impl RendererHtmlVideoMediaBudget {
    fn lock_usage(&self) -> std::sync::MutexGuard<'_, RendererHtmlVideoMediaBudgetUsage> {
        self.usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn make_reservation(
        &self,
        kind: RendererHtmlVideoReservationKind,
        bytes: usize,
    ) -> RendererHtmlVideoMediaReservation {
        RendererHtmlVideoMediaReservation {
            _lease: Arc::new(RendererHtmlVideoMediaReservationLease {
                usage: Arc::clone(&self.usage),
                kind,
                bytes,
            }),
        }
    }

    fn try_reserve_source(&self, bytes: usize) -> io::Result<RendererHtmlVideoMediaReservation> {
        if bytes == 0 || bytes > MAX_IPC_RESOURCE_BODY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "HTML video source size is outside host policy",
            ));
        }

        let mut usage = self.lock_usage();
        let next_count = usage
            .source_count
            .checked_add(1)
            .ok_or_else(|| io::Error::other("HTML video source count overflow"))?;
        let next_bytes = usage
            .source_bytes
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("HTML video source budget overflow"))?;

        if next_count > MAX_RETAINED_HTML_VIDEO_MEDIA_SOURCES
            || next_bytes > MAX_RETAINED_HTML_VIDEO_MEDIA_BYTES
        {
            return Err(io::Error::other(
                "shared HTML video compressed-media budget exhausted",
            ));
        }

        usage.source_count = next_count;
        usage.source_bytes = next_bytes;
        drop(usage);

        Ok(self.make_reservation(RendererHtmlVideoReservationKind::Source, bytes))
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

        Ok(self.make_reservation(RendererHtmlVideoReservationKind::AudioRing, bytes))
    }

    #[cfg(test)]
    fn usage_for_test(&self) -> (usize, usize, usize) {
        let usage = self.lock_usage();
        (
            usage.source_count,
            usage.source_bytes,
            usage.audio_ring_bytes,
        )
    }
}

impl Drop for RendererHtmlVideoMediaReservationLease {
    fn drop(&mut self) {
        let mut usage = self
            .usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match self.kind {
            RendererHtmlVideoReservationKind::Source => {
                usage.source_count = usage.source_count.saturating_sub(1);
                usage.source_bytes = usage.source_bytes.saturating_sub(self.bytes);
            }
            RendererHtmlVideoReservationKind::AudioRing => {
                usage.audio_ring_bytes = usage.audio_ring_bytes.saturating_sub(self.bytes);
            }
        }
    }
}

/// Complete WebM media bytes handed back from the isolated renderer.
#[derive(Clone)]
pub struct RendererHtmlVideoMedia {
    pub node_index: usize,
    pub bytes: Arc<Vec<u8>>,
    pub muted: bool,
    reservation: RendererHtmlVideoMediaReservation,
}

impl RendererHtmlVideoMedia {
    pub fn reservation(&self) -> RendererHtmlVideoMediaReservation {
        self.reservation.clone()
    }
}

pub struct RendererHtmlVideoPlaybackEvent {
    pub node_index: usize,
    pub command: HtmlVideoPlaybackCommand,
    pub media_time_seconds: f64,
}

struct RendererHtmlVideoMediaAssembly {
    node_index: u32,
    expected_bytes: usize,
    bytes: Vec<u8>,
    muted: bool,
    reservation: RendererHtmlVideoMediaReservation,
}

const MAX_PENDING_HTML_VIDEO_MEDIA: usize = 2;
const MAX_PENDING_HTML_VIDEO_PLAYBACK_EVENTS: usize = 64;

struct RendererHtmlVideoMediaReceiver {
    document_context_id: [u8; 16],
    pending: VecDeque<RendererHtmlVideoMedia>,
    assembly: Option<RendererHtmlVideoMediaAssembly>,
    budget: RendererHtmlVideoMediaBudget,
}

impl RendererHtmlVideoMediaReceiver {
    #[cfg(test)]
    fn new(document_context_id: [u8; 16]) -> Self {
        Self::with_budget(document_context_id, RendererHtmlVideoMediaBudget::default())
    }

    fn with_budget(document_context_id: [u8; 16], budget: RendererHtmlVideoMediaBudget) -> Self {
        Self {
            document_context_id,
            pending: VecDeque::new(),
            assembly: None,
            budget,
        }
    }

    fn take(&mut self) -> Vec<RendererHtmlVideoMedia> {
        self.pending.drain(..).collect()
    }

    fn accept(&mut self, message: &IpcMessage) -> io::Result<()> {
        message.validate()?;

        let invalid = |detail: &str| io::Error::new(io::ErrorKind::InvalidData, detail);

        match &message.kind {
            IpcMessageKind::RendererHtmlVideoMediaStart {
                document_context_id,
                node_index,
                total_bytes,
                muted,
            } => {
                if message.request_id != 0 || *document_context_id != self.document_context_id {
                    return Err(invalid(
                        "HTML video media start has an invalid document context",
                    ));
                }
                if self.assembly.is_some() {
                    return Err(invalid("overlapping HTML video media transfers"));
                }
                if self.pending.len() >= MAX_PENDING_HTML_VIDEO_MEDIA {
                    return Err(invalid("HTML video media queue is full"));
                }

                let expected_bytes = *total_bytes as usize;
                if expected_bytes == 0 || expected_bytes > MAX_IPC_RESOURCE_BODY_BYTES {
                    return Err(invalid("HTML video media size exceeds host policy"));
                }

                // Reserve the complete allocation before creating its buffer.
                // This lease follows the bytes through the queue and GUI.
                let reservation = self
                    .budget
                    .try_reserve_source(expected_bytes)
                    .map_err(|_| invalid("shared HTML video media budget exhausted"))?;

                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(expected_bytes)
                    .map_err(|_| invalid("could not allocate HTML video media buffer"))?;

                self.assembly = Some(RendererHtmlVideoMediaAssembly {
                    node_index: *node_index,
                    expected_bytes,
                    bytes,
                    muted: *muted,
                    reservation,
                });
            }
            IpcMessageKind::RendererHtmlVideoMediaChunk {
                document_context_id,
                node_index,
                offset,
                bytes,
            } => {
                if message.request_id != 0 || *document_context_id != self.document_context_id {
                    return Err(invalid(
                        "HTML video media chunk has an invalid document context",
                    ));
                }

                let assembly = self
                    .assembly
                    .as_mut()
                    .ok_or_else(|| invalid("HTML video media chunk has no active transfer"))?;

                if assembly.node_index != *node_index || *offset as usize != assembly.bytes.len() {
                    return Err(invalid("HTML video media chunk is out of sequence"));
                }

                let end = assembly
                    .bytes
                    .len()
                    .checked_add(bytes.len())
                    .ok_or_else(|| invalid("HTML video media length overflow"))?;
                if end > assembly.expected_bytes || end > MAX_IPC_RESOURCE_BODY_BYTES {
                    return Err(invalid("HTML video media chunks exceed declared size"));
                }

                assembly.bytes.extend_from_slice(bytes);
            }
            IpcMessageKind::RendererHtmlVideoMediaComplete {
                document_context_id,
                node_index,
                total_bytes,
            } => {
                if message.request_id != 0 || *document_context_id != self.document_context_id {
                    return Err(invalid(
                        "HTML video media completion has an invalid document context",
                    ));
                }

                let assembly = self
                    .assembly
                    .take()
                    .ok_or_else(|| invalid("HTML video media completion has no active transfer"))?;

                if assembly.node_index != *node_index
                    || assembly.expected_bytes != *total_bytes as usize
                    || assembly.bytes.len() != assembly.expected_bytes
                {
                    return Err(invalid(
                        "HTML video media completion does not match transferred bytes",
                    ));
                }

                self.pending.push_back(RendererHtmlVideoMedia {
                    node_index: assembly.node_index as usize,
                    bytes: Arc::new(assembly.bytes),
                    muted: assembly.muted,
                    reservation: assembly.reservation,
                });
            }
            _ => return Err(invalid("unexpected HTML video media message")),
        }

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
    html_video_media: RendererHtmlVideoMediaReceiver,
    pending_html_video_playback: VecDeque<RendererHtmlVideoPlaybackEvent>,
}

impl RendererProcessHost {
    /// Fetch and start one document in a dedicated renderer process.
    pub fn launch(url: &Url) -> Result<Self, Box<dyn std::error::Error>> {
        Self::launch_with_html_video_media_budget(url, RendererHtmlVideoMediaBudget::default())
    }

    pub fn launch_with_html_video_media_budget(
        url: &Url,
        budget: RendererHtmlVideoMediaBudget,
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
            RendererProcessEvent::Frame(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "renderer sent a frame before its identity handshake",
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
            html_video_media: RendererHtmlVideoMediaReceiver::with_budget(
                document_context_id,
                budget,
            ),
            pending_html_video_playback: VecDeque::new(),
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

    /// Take complete HTML video resources transferred by the child.
    pub fn take_html_video_media(&mut self) -> Vec<RendererHtmlVideoMedia> {
        self.html_video_media.take()
    }

    /// Take playback commands sent by the isolated renderer.
    pub fn take_html_video_playback_events(&mut self) -> Vec<RendererHtmlVideoPlaybackEvent> {
        self.pending_html_video_playback.drain(..).collect()
    }

    /// Drain renderer messages, authorize resource work and collect new frames.
    ///
    /// Returns true when at least one newer frame was received.
    pub fn poll(&mut self) -> io::Result<bool> {
        let mut frame_changed = false;

        for _ in 0..64 {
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
                Ok(Ok(RendererProcessEvent::Message(message))) => match &message.kind {
                    IpcMessageKind::RendererHtmlVideoMediaStart { .. }
                    | IpcMessageKind::RendererHtmlVideoMediaChunk { .. }
                    | IpcMessageKind::RendererHtmlVideoMediaComplete { .. } => {
                        self.html_video_media.accept(&message)?;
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
                        if self.pending_html_video_playback.len()
                            >= MAX_PENDING_HTML_VIDEO_PLAYBACK_EVENTS
                        {
                            return Err(io::Error::other(
                                "HTML video playback command queue is full",
                            ));
                        }
                        self.pending_html_video_playback.push_back(
                            RendererHtmlVideoPlaybackEvent {
                                node_index: *node_index as usize,
                                command: *command,
                                media_time_seconds: *media_time_micros as f64 / 1_000_000.0,
                            },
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

    fn html_video_message(kind: IpcMessageKind) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 0,
            kind,
        }
    }

    fn push_small_video_transfer(
        receiver: &mut RendererHtmlVideoMediaReceiver,
        context_id: [u8; 16],
        node_index: u32,
        bytes: &[u8],
        muted: bool,
    ) {
        let total_bytes = bytes.len() as u32;

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaStart {
                    document_context_id: context_id,
                    node_index,
                    total_bytes,
                    muted,
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaChunk {
                    document_context_id: context_id,
                    node_index,
                    offset: 0,
                    bytes: bytes.to_vec(),
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaComplete {
                    document_context_id: context_id,
                    node_index,
                    total_bytes,
                },
            ))
            .unwrap();
    }

    #[test]
    fn html_video_receiver_accepts_ordered_context_bound_transfer() {
        let context = [0x71; 16];
        let mut receiver = RendererHtmlVideoMediaReceiver::new(context);

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaStart {
                    document_context_id: context,
                    node_index: 7,
                    total_bytes: 5,
                    muted: false,
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaChunk {
                    document_context_id: context,
                    node_index: 7,
                    offset: 0,
                    bytes: b"ab".to_vec(),
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaChunk {
                    document_context_id: context,
                    node_index: 7,
                    offset: 2,
                    bytes: b"cde".to_vec(),
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaComplete {
                    document_context_id: context,
                    node_index: 7,
                    total_bytes: 5,
                },
            ))
            .unwrap();

        let media = receiver.take();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].node_index, 7);
        assert_eq!(media[0].bytes.as_slice(), b"abcde");
        assert!(!media[0].muted);
    }

    #[test]
    fn html_video_receiver_rejects_wrong_context_and_chunks_without_start() {
        let context = [0x72; 16];
        let wrong_context = [0x73; 16];
        let mut receiver = RendererHtmlVideoMediaReceiver::new(context);

        let wrong_start = html_video_message(IpcMessageKind::RendererHtmlVideoMediaStart {
            document_context_id: wrong_context,
            node_index: 1,
            total_bytes: 1,
            muted: false,
        });
        assert_eq!(
            receiver.accept(&wrong_start).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let orphan_chunk = html_video_message(IpcMessageKind::RendererHtmlVideoMediaChunk {
            document_context_id: context,
            node_index: 1,
            offset: 0,
            bytes: vec![1],
        });
        assert_eq!(
            receiver.accept(&orphan_chunk).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn html_video_receiver_rejects_overlapping_and_out_of_order_transfers() {
        let context = [0x74; 16];
        let mut receiver = RendererHtmlVideoMediaReceiver::new(context);

        let start = html_video_message(IpcMessageKind::RendererHtmlVideoMediaStart {
            document_context_id: context,
            node_index: 2,
            total_bytes: 4,
            muted: false,
        });
        receiver.accept(&start).unwrap();

        assert_eq!(
            receiver.accept(&start).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "a second start must not overlap the active transfer"
        );

        let gap = html_video_message(IpcMessageKind::RendererHtmlVideoMediaChunk {
            document_context_id: context,
            node_index: 2,
            offset: 1,
            bytes: vec![1],
        });
        assert_eq!(
            receiver.accept(&gap).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn html_video_receiver_rejects_incomplete_completion() {
        let context = [0x75; 16];
        let mut receiver = RendererHtmlVideoMediaReceiver::new(context);

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaStart {
                    document_context_id: context,
                    node_index: 3,
                    total_bytes: 4,
                    muted: true,
                },
            ))
            .unwrap();

        receiver
            .accept(&html_video_message(
                IpcMessageKind::RendererHtmlVideoMediaChunk {
                    document_context_id: context,
                    node_index: 3,
                    offset: 0,
                    bytes: vec![1, 2],
                },
            ))
            .unwrap();

        let incomplete = html_video_message(IpcMessageKind::RendererHtmlVideoMediaComplete {
            document_context_id: context,
            node_index: 3,
            total_bytes: 4,
        });
        assert_eq!(
            receiver.accept(&incomplete).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(receiver.take().is_empty());
    }

    #[test]
    fn html_video_receiver_enforces_pending_media_queue_limit() {
        let context = [0x76; 16];
        let mut receiver = RendererHtmlVideoMediaReceiver::new(context);

        push_small_video_transfer(&mut receiver, context, 1, b"a", false);
        push_small_video_transfer(&mut receiver, context, 2, b"b", true);

        let third_start = html_video_message(IpcMessageKind::RendererHtmlVideoMediaStart {
            document_context_id: context,
            node_index: 3,
            total_bytes: 1,
            muted: false,
        });
        assert_eq!(
            receiver.accept(&third_start).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        assert_eq!(receiver.take().len(), MAX_PENDING_HTML_VIDEO_MEDIA);
    }

    #[test]
    fn html_video_source_reservation_survives_queue_and_playback_handoffs() {
        let context = [0x78; 16];
        let budget = RendererHtmlVideoMediaBudget::default();
        let mut receiver = RendererHtmlVideoMediaReceiver::with_budget(context, budget.clone());

        push_small_video_transfer(&mut receiver, context, 9, b"abcd", false);
        assert_eq!(budget.usage_for_test(), (1, 4, 0));

        let queued = receiver.take();
        assert_eq!(queued.len(), 1);
        assert_eq!(budget.usage_for_test(), (1, 4, 0));

        let playback_reservation = queued[0].reservation();
        drop(queued);
        assert_eq!(
            budget.usage_for_test(),
            (1, 4, 0),
            "a playback owner must keep the original allocation reserved"
        );

        drop(receiver);
        assert_eq!(budget.usage_for_test(), (1, 4, 0));

        drop(playback_reservation);
        assert_eq!(budget.usage_for_test(), (0, 0, 0));
    }

    #[test]
    fn html_video_incomplete_transfer_releases_its_reservation() {
        let context = [0x79; 16];
        let budget = RendererHtmlVideoMediaBudget::default();
        let mut receiver = RendererHtmlVideoMediaReceiver::with_budget(context, budget.clone());

        let start = html_video_message(IpcMessageKind::RendererHtmlVideoMediaStart {
            document_context_id: context,
            node_index: 10,
            total_bytes: 64,
            muted: false,
        });
        receiver.accept(&start).unwrap();
        assert_eq!(budget.usage_for_test(), (1, 64, 0));

        drop(receiver);
        assert_eq!(budget.usage_for_test(), (0, 0, 0));
    }

    #[test]
    fn html_video_shared_budget_enforces_source_count_and_byte_limits() {
        let budget = RendererHtmlVideoMediaBudget::default();
        let mut reservations = Vec::new();

        for _ in 0..MAX_RETAINED_HTML_VIDEO_MEDIA_SOURCES {
            reservations.push(budget.try_reserve_source(1).unwrap());
        }

        assert!(budget.try_reserve_source(1).is_err());
        assert_eq!(
            budget.usage_for_test(),
            (MAX_RETAINED_HTML_VIDEO_MEDIA_SOURCES, 4, 0)
        );

        drop(reservations);
        assert_eq!(budget.usage_for_test(), (0, 0, 0));

        let first_large = budget
            .try_reserve_source(MAX_IPC_RESOURCE_BODY_BYTES)
            .unwrap();
        let second_large = budget
            .try_reserve_source(MAX_IPC_RESOURCE_BODY_BYTES)
            .unwrap();

        assert_eq!(
            budget.usage_for_test(),
            (2, MAX_RETAINED_HTML_VIDEO_MEDIA_BYTES, 0)
        );
        assert!(
            budget.try_reserve_source(1).is_err(),
            "a transfer must not exceed the aggregate compressed-media limit"
        );

        drop(first_large);
        drop(second_large);
        assert_eq!(budget.usage_for_test(), (0, 0, 0));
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
