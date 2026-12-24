// Coordinates audio playback associated with isolated HTML video elements.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::mpsc::{self, SyncSender, TrySendError, sync_channel},
    thread,
};

use katz_ipc::MAX_IPC_HTML_VIDEO_NODES;
use katz_media::AudioFrame;

use super::*;
use crate::renderer_host::{
    RendererHtmlVideoMediaBudget, RendererHtmlVideoPlaybackEvent, RendererProcessHost,
};

struct PcmIsolatedHtmlVideoAudio {
    playback: LocalAudioPlayback,
    sender: Option<SyncSender<AudioFrame>>,
}

struct PendingPcmIsolatedHtmlVideoAudio {
    receiver: Receiver<Result<Option<LocalAudioPlayback>, String>>,
    sender: Option<SyncSender<AudioFrame>>,
    media_time_seconds: f64,
    playing: bool,
}

const MAX_DEFERRED_PCM_FRAMES: usize = 64;
const MAX_DEFERRED_PCM_BYTES: usize = 12 * 1024 * 1024;

/// Holds frames that could not yet enter the bounded audio-worker channel.
/// Limits apply across all video elements, not separately to each node.
#[derive(Default)]
struct DeferredPcmFrames {
    by_node: HashMap<usize, VecDeque<AudioFrame>>,
    frame_count: usize,
    byte_count: usize,
}

impl DeferredPcmFrames {
    fn frame_bytes(frame: &AudioFrame) -> usize {
        frame
            .samples
            .len()
            .saturating_mul(std::mem::size_of::<f32>())
    }

    fn push(&mut self, node_index: usize, frame: AudioFrame) -> Result<(), AudioFrame> {
        let bytes = Self::frame_bytes(&frame);
        let Some(next_byte_count) = self.byte_count.checked_add(bytes) else {
            return Err(frame);
        };

        if self.frame_count >= MAX_DEFERRED_PCM_FRAMES || next_byte_count > MAX_DEFERRED_PCM_BYTES {
            return Err(frame);
        }

        self.by_node.entry(node_index).or_default().push_back(frame);
        self.frame_count += 1;
        self.byte_count = next_byte_count;
        Ok(())
    }

    fn contains_node(&self, node_index: usize) -> bool {
        self.by_node
            .get(&node_index)
            .is_some_and(|frames| !frames.is_empty())
    }

    fn node_indices(&self) -> Vec<usize> {
        self.by_node.keys().copied().collect()
    }

    fn remove_node(&mut self, node_index: usize) {
        let Some(frames) = self.by_node.remove(&node_index) else {
            return;
        };

        for frame in frames {
            self.frame_count = self.frame_count.saturating_sub(1);
            self.byte_count = self.byte_count.saturating_sub(Self::frame_bytes(&frame));
        }
    }

    /// Sends as many queued frames as the worker can currently accept.
    /// A full channel leaves the unsent frame at the front for the next poll.
    fn flush_to(&mut self, node_index: usize, sender: &SyncSender<AudioFrame>) -> Result<(), ()> {
        loop {
            let frame = self
                .by_node
                .get_mut(&node_index)
                .and_then(VecDeque::pop_front);

            let Some(frame) = frame else {
                self.by_node.remove(&node_index);
                return Ok(());
            };

            let bytes = Self::frame_bytes(&frame);
            match sender.try_send(frame) {
                Ok(()) => {
                    self.frame_count = self.frame_count.saturating_sub(1);
                    self.byte_count = self.byte_count.saturating_sub(bytes);
                }
                Err(TrySendError::Full(frame)) => {
                    self.by_node
                        .entry(node_index)
                        .or_default()
                        .push_front(frame);
                    return Ok(());
                }
                Err(TrySendError::Disconnected(_frame)) => {
                    self.frame_count = self.frame_count.saturating_sub(1);
                    self.byte_count = self.byte_count.saturating_sub(bytes);
                    self.remove_node(node_index);
                    return Err(());
                }
            }
        }
    }
}

pub(super) struct IsolatedHtmlVideoAudio {
    media_budget: RendererHtmlVideoMediaBudget,
    pcm_audio: HashMap<usize, PcmIsolatedHtmlVideoAudio>,
    pending_pcm_audio: HashMap<usize, PendingPcmIsolatedHtmlVideoAudio>,
    pcm_unavailable: HashSet<usize>,
    pcm_ended: HashSet<usize>,
    pcm_desired_state: HashMap<usize, (f64, bool)>,
    admitted_nodes: HashSet<usize>,
    deferred_pcm: DeferredPcmFrames,
    last_clock: Option<Instant>,
}

impl IsolatedHtmlVideoAudio {
    pub(super) fn new(media_budget: RendererHtmlVideoMediaBudget) -> Self {
        Self {
            media_budget,
            pcm_audio: HashMap::new(),
            pending_pcm_audio: HashMap::new(),
            pcm_unavailable: HashSet::new(),
            pcm_ended: HashSet::new(),
            pcm_desired_state: HashMap::new(),
            admitted_nodes: HashSet::new(),
            deferred_pcm: DeferredPcmFrames::default(),
            last_clock: None,
        }
    }

    fn admit_node(&mut self, node_index: usize) -> bool {
        if self.admitted_nodes.contains(&node_index) {
            return true;
        }

        if self.admitted_nodes.len() >= MAX_IPC_HTML_VIDEO_NODES {
            return false;
        }

        self.admitted_nodes.insert(node_index)
    }

    pub(super) fn media_budget(&self) -> RendererHtmlVideoMediaBudget {
        self.media_budget.clone()
    }

    pub(super) fn has_active_audio(&self) -> bool {
        !self.pcm_audio.is_empty()
    }

    pub(super) fn has_pending_audio(&self) -> bool {
        !self.pending_pcm_audio.is_empty()
    }

    /// Reserve room for the largest possible batch returned by one renderer poll.
    pub(super) fn available_deferred_frame_slots(&self) -> usize {
        MAX_DEFERRED_PCM_FRAMES.saturating_sub(self.deferred_pcm.frame_count)
    }

    fn pcm_input_sender(&self, node_index: usize) -> Option<SyncSender<AudioFrame>> {
        self.pending_pcm_audio
            .get(&node_index)
            .and_then(|pending| pending.sender.clone())
            .or_else(|| {
                self.pcm_audio
                    .get(&node_index)
                    .and_then(|active| active.sender.clone())
            })
    }

    fn close_pcm_input(&mut self, node_index: usize) {
        if let Some(active) = self.pcm_audio.get_mut(&node_index) {
            active.sender.take();
        }
        if let Some(pending) = self.pending_pcm_audio.get_mut(&node_index) {
            pending.sender.take();
        }
    }

    fn defer_pcm_frame(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        frame: AudioFrame,
        media_time_seconds: f64,
        playing: bool,
    ) {
        if self.deferred_pcm.push(node_index, frame).is_err() {
            self.fail_pcm_audio(
                renderer_process,
                node_index,
                media_time_seconds,
                playing,
                "bounded deferred PCM queue reached its capacity",
            );
        }
    }

    fn send_or_defer_pcm_frame(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        frame: AudioFrame,
        media_time_seconds: f64,
        playing: bool,
    ) {
        // Never allow a later packet for this node to overtake a deferred one.
        if self.deferred_pcm.contains_node(node_index) {
            self.defer_pcm_frame(
                renderer_process,
                node_index,
                frame,
                media_time_seconds,
                playing,
            );
            return;
        }

        let Some(sender) = self.pcm_input_sender(node_index) else {
            self.fail_pcm_audio(
                renderer_process,
                node_index,
                media_time_seconds,
                playing,
                "PCM input channel is unavailable",
            );
            return;
        };

        match sender.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(frame)) => self.defer_pcm_frame(
                renderer_process,
                node_index,
                frame,
                media_time_seconds,
                playing,
            ),
            Err(TrySendError::Disconnected(_frame)) => self.fail_pcm_audio(
                renderer_process,
                node_index,
                media_time_seconds,
                playing,
                "PCM-to-device worker has stopped",
            ),
        }
    }

    /// Retry deferred packets without blocking the GUI event loop.
    pub(super) fn flush_deferred_pcm(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
    ) {
        for node_index in self.deferred_pcm.node_indices() {
            let Some(sender) = self.pcm_input_sender(node_index) else {
                let (media_time, playing) = self
                    .pcm_desired_state
                    .get(&node_index)
                    .copied()
                    .unwrap_or((0.0, false));
                self.fail_pcm_audio(
                    renderer_process,
                    node_index,
                    media_time,
                    playing,
                    "PCM input channel closed while frames were deferred",
                );
                continue;
            };

            if self.deferred_pcm.flush_to(node_index, &sender).is_err() {
                let (media_time, playing) = self
                    .pcm_desired_state
                    .get(&node_index)
                    .copied()
                    .unwrap_or((0.0, false));
                self.fail_pcm_audio(
                    renderer_process,
                    node_index,
                    media_time,
                    playing,
                    "PCM-to-device worker disconnected while draining deferred frames",
                );
                continue;
            }

            // End-of-stream closes the worker input only after every deferred
            // packet has been handed to it.
            if self.pcm_ended.contains(&node_index) && !self.deferred_pcm.contains_node(node_index)
            {
                self.close_pcm_input(node_index);
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.pcm_audio.clear();
        self.pending_pcm_audio.clear();
        self.pcm_unavailable.clear();
        self.pcm_ended.clear();
        self.pcm_desired_state.clear();
        self.admitted_nodes.clear();
        self.deferred_pcm = DeferredPcmFrames::default();
        self.last_clock = None;
    }

    fn send_audio_clock(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        media_time_seconds: f64,
        audio_available: bool,
        playing: bool,
    ) {
        let Some(renderer) = renderer_process.as_mut() else {
            return;
        };

        if let Err(error) = renderer.send_html_video_audio_clock(
            node_index,
            media_time_seconds,
            audio_available,
            playing,
        ) {
            eprintln!("Could not send HTML video audio clock for node {node_index}: {error}");
        }
    }

    fn fail_pcm_audio(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        media_time_seconds: f64,
        playing: bool,
        reason: &str,
    ) {
        eprintln!("Isolated HTML video PCM audio unavailable for node {node_index}: {reason}");
        self.pcm_audio.remove(&node_index);
        self.pending_pcm_audio.remove(&node_index);
        self.deferred_pcm.remove_node(node_index);
        self.pcm_unavailable.insert(node_index);
        self.send_audio_clock(
            renderer_process,
            node_index,
            media_time_seconds,
            false,
            playing,
        );
    }

    fn start_pcm_audio(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        first_frame: AudioFrame,
        playing: bool,
    ) {
        let media_time_seconds = first_frame
            .timestamp_seconds
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or(0.0);

        // A bounded queue separates the GTK event loop from device startup.
        let (pcm_sender, pcm_receiver) = sync_channel(32);
        let (startup_sender, startup_receiver) = mpsc::channel();
        let media_budget = self.media_budget.clone();

        let spawn_result = thread::Builder::new()
            .name("katz-isolated-pcm-output-startup".to_owned())
            .spawn(move || {
                let result = LocalAudioPlayback::spawn_pcm_frames_at(
                    pcm_receiver,
                    media_time_seconds,
                    !playing,
                    Some(media_budget),
                )
                .map_err(|error| error.to_string());
                let _ = startup_sender.send(result);
            });

        if let Err(error) = spawn_result {
            self.fail_pcm_audio(
                renderer_process,
                node_index,
                media_time_seconds,
                playing,
                &format!("could not start PCM output worker: {error}"),
            );
            return;
        }

        self.pending_pcm_audio.insert(
            node_index,
            PendingPcmIsolatedHtmlVideoAudio {
                receiver: startup_receiver,
                sender: Some(pcm_sender),
                media_time_seconds,
                playing,
            },
        );

        self.send_or_defer_pcm_frame(
            renderer_process,
            node_index,
            first_frame,
            media_time_seconds,
            playing,
        );
    }

    /// Accept a validated decoded PCM packet. Container parsing is not done here.
    pub(super) fn handle_pcm_frame(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        frame: katz_ipc::AssembledRendererAudioFrame,
    ) {
        let node_index = frame.node_index as usize;
        if !self.admit_node(node_index) {
            return;
        }
        let media_time_seconds = frame.timestamp_micros as f64 / 1_000_000.0;

        if frame.channels == 0
            || frame.sample_rate == 0
            || frame.samples.is_empty()
            || frame.samples.len() % usize::from(frame.channels) != 0
        {
            self.fail_pcm_audio(
                renderer_process,
                node_index,
                media_time_seconds,
                true,
                "received PCM packet has invalid dimensions",
            );
            return;
        }

        if self.pcm_unavailable.contains(&node_index) || self.pcm_ended.contains(&node_index) {
            return;
        }

        let desired = self
            .pcm_desired_state
            .get(&node_index)
            .copied()
            .unwrap_or((media_time_seconds, true));

        let audio_frame = AudioFrame {
            sample_rate: frame.sample_rate,
            channels: usize::from(frame.channels),
            timestamp_seconds: Some(media_time_seconds),
            samples: frame.samples,
        };

        if self.pcm_input_sender(node_index).is_some()
            || self.deferred_pcm.contains_node(node_index)
        {
            self.send_or_defer_pcm_frame(
                renderer_process,
                node_index,
                audio_frame,
                desired.0,
                desired.1,
            );
        } else {
            self.start_pcm_audio(renderer_process, node_index, audio_frame, desired.1);
        }
    }

    pub(super) fn handle_audio_status(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        event: super::renderer_host::RendererHtmlVideoAudioStatusEvent,
    ) {
        use katz_ipc::HtmlVideoAudioStatus;

        let node_index = event.node_index;
        if !self.admit_node(node_index) {
            return;
        }
        self.pcm_desired_state
            .insert(node_index, (event.media_time_seconds, event.playing));

        match event.status {
            HtmlVideoAudioStatus::Unavailable => {
                self.pcm_audio.remove(&node_index);
                self.pending_pcm_audio.remove(&node_index);
                self.deferred_pcm.remove_node(node_index);
                self.pcm_unavailable.insert(node_index);
                self.pcm_ended.remove(&node_index);
                self.send_audio_clock(
                    renderer_process,
                    node_index,
                    event.media_time_seconds,
                    false,
                    event.playing,
                );
                eprintln!(
                    "HTML video DOM node {node_index} has no supported Opus audio track; using video-only timing."
                );
            }
            HtmlVideoAudioStatus::Ended => {
                self.pcm_ended.insert(node_index);

                // Close the input to the PCM worker, but keep the output
                // stream alive so already queued samples are not truncated.
                let has_deferred = self.deferred_pcm.contains_node(node_index);
                let retained = self.pcm_audio.contains_key(&node_index)
                    || self.pending_pcm_audio.contains_key(&node_index)
                    || has_deferred;

                if !has_deferred {
                    self.close_pcm_input(node_index);
                }

                if !retained {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        event.media_time_seconds,
                        false,
                        false,
                    );
                }
            }
        }
    }

    fn handle_pcm_playback(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        event: RendererHtmlVideoPlaybackEvent,
    ) {
        let node_index = event.node_index;
        let media_time_seconds = event.media_time_seconds;

        match event.command {
            HtmlVideoPlaybackCommand::Play => {
                self.pcm_desired_state
                    .insert(node_index, (media_time_seconds, true));

                if self.pcm_unavailable.contains(&node_index) {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        false,
                        true,
                    );
                } else if let Some(audio) = self.pcm_audio.get_mut(&node_index) {
                    if let Err(error) = audio.playback.set_paused(false) {
                        eprintln!(
                            "Could not resume isolated PCM audio for node {node_index}: {error}"
                        );
                    }
                } else if let Some(pending) = self.pending_pcm_audio.get_mut(&node_index) {
                    pending.playing = true;
                } else {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        false,
                        true,
                    );
                }
            }
            HtmlVideoPlaybackCommand::Pause => {
                self.pcm_desired_state
                    .insert(node_index, (media_time_seconds, false));

                if let Some(audio) = self.pcm_audio.get_mut(&node_index) {
                    if let Err(error) = audio.playback.set_paused(true) {
                        eprintln!(
                            "Could not pause isolated PCM audio for node {node_index}: {error}"
                        );
                    }
                } else if let Some(pending) = self.pending_pcm_audio.get_mut(&node_index) {
                    pending.playing = false;
                } else {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        false,
                        false,
                    );
                }
            }
            HtmlVideoPlaybackCommand::Seek { resume_after_seek } => {
                self.deferred_pcm.remove_node(node_index);
                self.pcm_audio.remove(&node_index);
                self.pending_pcm_audio.remove(&node_index);
                self.pcm_unavailable.remove(&node_index);
                self.pcm_ended.remove(&node_index);
                self.pcm_desired_state
                    .insert(node_index, (media_time_seconds, resume_after_seek));
            }
        }
    }

    pub(super) fn handle_playback(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        event: RendererHtmlVideoPlaybackEvent,
    ) {
        if !self.admit_node(event.node_index) {
            return;
        }
        self.handle_pcm_playback(renderer_process, event);
    }

    pub(super) fn poll_startups(&mut self, renderer_process: &mut Option<RendererProcessHost>) {
        let pcm_nodes: Vec<usize> = self.pending_pcm_audio.keys().copied().collect();

        for node_index in pcm_nodes {
            let result = self
                .pending_pcm_audio
                .get(&node_index)
                .map(|pending| pending.receiver.try_recv());

            match result {
                Some(Ok(Ok(Some(mut playback)))) => {
                    let Some(pending) = self.pending_pcm_audio.remove(&node_index) else {
                        continue;
                    };

                    if playback.is_paused() != !pending.playing {
                        if let Err(error) = playback.set_paused(!pending.playing) {
                            eprintln!(
                                "Could not apply isolated PCM audio state for node {node_index}: {error}"
                            );
                        }
                    }

                    let media_time = playback.clock.media_time_seconds();
                    let playing = !playback.is_paused();
                    self.pcm_audio.insert(
                        node_index,
                        PcmIsolatedHtmlVideoAudio {
                            playback,
                            sender: pending.sender,
                        },
                    );
                    self.send_audio_clock(renderer_process, node_index, media_time, true, playing);
                    eprintln!("Isolated HTML video PCM audio started for DOM node {node_index}.");
                }
                Some(Ok(Ok(None))) => {
                    let Some(pending) = self.pending_pcm_audio.remove(&node_index) else {
                        continue;
                    };
                    self.fail_pcm_audio(
                        renderer_process,
                        node_index,
                        pending.media_time_seconds,
                        pending.playing,
                        "audio output device is unavailable",
                    );
                }
                Some(Ok(Err(error))) => {
                    let Some(pending) = self.pending_pcm_audio.remove(&node_index) else {
                        continue;
                    };
                    self.fail_pcm_audio(
                        renderer_process,
                        node_index,
                        pending.media_time_seconds,
                        pending.playing,
                        &error,
                    );
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    let Some(pending) = self.pending_pcm_audio.remove(&node_index) else {
                        continue;
                    };
                    self.fail_pcm_audio(
                        renderer_process,
                        node_index,
                        pending.media_time_seconds,
                        pending.playing,
                        "PCM output startup worker disconnected",
                    );
                }
                Some(Err(TryRecvError::Empty)) | None => {}
            }
        }
    }

    pub(super) fn send_clocks(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        now: Instant,
    ) {
        if renderer_process.is_none() {
            return;
        }

        if self
            .last_clock
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_millis(33))
        {
            return;
        }

        self.last_clock = Some(now);

        let pcm_clocks: Vec<(usize, f64, bool)> = self
            .pcm_audio
            .iter()
            .map(|(node_index, audio)| {
                (
                    *node_index,
                    audio.playback.clock.media_time_seconds(),
                    !audio.playback.is_paused(),
                )
            })
            .collect();

        for (node_index, media_time, playing) in pcm_clocks {
            self.send_audio_clock(renderer_process, node_index, media_time, true, playing);
        }

        let drained_nodes: Vec<usize> = self
            .pcm_audio
            .iter()
            .filter_map(|(node_index, audio)| {
                (self.pcm_ended.contains(node_index) && audio.playback.is_drained())
                    .then_some(*node_index)
            })
            .collect();

        for node_index in drained_nodes {
            if let Some(audio) = self.pcm_audio.remove(&node_index) {
                let media_time = audio.playback.clock.media_time_seconds();
                drop(audio);

                self.send_audio_clock(renderer_process, node_index, media_time, false, false);
            }
        }
    }
}

#[cfg(test)]
mod isolated_html_video_audio_lifecycle_tests {
    use super::*;
    use std::sync::mpsc::TryRecvError;

    fn test_audio_frame(value: f32) -> AudioFrame {
        AudioFrame {
            sample_rate: 48_000,
            channels: 2,
            timestamp_seconds: Some(0.0),
            samples: vec![value, value],
        }
    }

    #[test]
    fn deferred_pcm_frames_retry_without_reordering() {
        let mut deferred = DeferredPcmFrames::default();
        let (sender, receiver) = sync_channel(1);

        assert!(sender.try_send(test_audio_frame(0.0)).is_ok());
        assert!(deferred.push(7, test_audio_frame(1.0)).is_ok());
        assert!(deferred.push(7, test_audio_frame(2.0)).is_ok());

        // The channel is full. Neither deferred packet may be discarded.
        assert!(deferred.flush_to(7, &sender).is_ok());
        assert_eq!(deferred.frame_count, 2);
        assert_eq!(deferred.byte_count, 16);

        assert_eq!(receiver.try_recv().unwrap().samples, vec![0.0, 0.0]);

        // Capacity returns. Packets must leave the deferred queue in order.
        assert!(deferred.flush_to(7, &sender).is_ok());
        assert_eq!(receiver.try_recv().unwrap().samples, vec![1.0, 1.0]);

        assert!(deferred.flush_to(7, &sender).is_ok());
        assert_eq!(receiver.try_recv().unwrap().samples, vec![2.0, 2.0]);
        assert_eq!(deferred.frame_count, 0);
        assert_eq!(deferred.byte_count, 0);
        assert!(!deferred.contains_node(7));
    }

    #[test]
    fn deferred_pcm_queue_enforces_aggregate_frame_limit() {
        let mut deferred = DeferredPcmFrames::default();

        for index in 0..MAX_DEFERRED_PCM_FRAMES {
            assert!(deferred.push(1, test_audio_frame(index as f32)).is_ok());
        }

        assert_eq!(deferred.frame_count, MAX_DEFERRED_PCM_FRAMES);
        assert!(deferred.push(1, test_audio_frame(99.0)).is_err());
        assert_eq!(deferred.frame_count, MAX_DEFERRED_PCM_FRAMES);

        deferred.remove_node(1);
        assert_eq!(deferred.frame_count, 0);
        assert_eq!(deferred.byte_count, 0);
    }

    #[test]
    fn clear_discards_pending_startup_and_disconnects_pcm_input() {
        let mut audio = IsolatedHtmlVideoAudio::new(RendererHtmlVideoMediaBudget::default());

        let (startup_sender, startup_receiver) = mpsc::channel();
        let (pcm_sender, pcm_receiver) = sync_channel(1);

        audio.pending_pcm_audio.insert(
            7,
            PendingPcmIsolatedHtmlVideoAudio {
                receiver: startup_receiver,
                sender: Some(pcm_sender),
                media_time_seconds: 1.0,
                playing: true,
            },
        );
        audio.pcm_unavailable.insert(8);
        audio.pcm_ended.insert(9);
        audio.pcm_desired_state.insert(7, (1.0, true));
        assert!(audio.admit_node(7));
        assert!(audio.deferred_pcm.push(7, test_audio_frame(0.5)).is_ok());
        audio.last_clock = Some(Instant::now());

        audio.clear();

        assert!(!audio.has_pending_audio());
        assert!(!audio.has_active_audio());
        assert!(audio.pcm_unavailable.is_empty());
        assert!(audio.pcm_ended.is_empty());
        assert!(audio.pcm_desired_state.is_empty());
        assert!(audio.admitted_nodes.is_empty());
        assert_eq!(audio.deferred_pcm.frame_count, 0);
        assert_eq!(audio.deferred_pcm.byte_count, 0);
        assert!(audio.last_clock.is_none());

        assert!(
            matches!(pcm_receiver.try_recv(), Err(TryRecvError::Disconnected)),
            "clearing navigation state must close the old PCM input"
        );

        assert!(
            startup_sender.send(Ok(None)).is_err(),
            "a late startup completion must not be delivered to a cleared coordinator"
        );
    }

    #[test]
    fn coordinator_rejects_unadmitted_nodes_without_growing_state() {
        let mut audio = IsolatedHtmlVideoAudio::new(RendererHtmlVideoMediaBudget::default());
        let mut renderer_process = None;

        for node_index in 0..MAX_IPC_HTML_VIDEO_NODES {
            audio.handle_playback(
                &mut renderer_process,
                RendererHtmlVideoPlaybackEvent {
                    node_index,
                    command: HtmlVideoPlaybackCommand::Pause,
                    media_time_seconds: 0.0,
                },
            );
        }

        let rejected_node = MAX_IPC_HTML_VIDEO_NODES;
        audio.handle_playback(
            &mut renderer_process,
            RendererHtmlVideoPlaybackEvent {
                node_index: rejected_node,
                command: HtmlVideoPlaybackCommand::Play,
                media_time_seconds: 1.0,
            },
        );
        audio.handle_audio_status(
            &mut renderer_process,
            super::renderer_host::RendererHtmlVideoAudioStatusEvent {
                node_index: rejected_node,
                status: katz_ipc::HtmlVideoAudioStatus::Unavailable,
                media_time_seconds: 1.0,
                playing: true,
            },
        );
        audio.handle_pcm_frame(
            &mut renderer_process,
            katz_ipc::AssembledRendererAudioFrame {
                node_index: rejected_node as u32,
                frame_id: 1,
                sample_rate: 48_000,
                channels: 2,
                timestamp_micros: 1_000_000,
                samples: Vec::new(),
            },
        );

        assert_eq!(audio.admitted_nodes.len(), MAX_IPC_HTML_VIDEO_NODES);
        assert_eq!(audio.pcm_desired_state.len(), MAX_IPC_HTML_VIDEO_NODES);
        assert!(!audio.pcm_desired_state.contains_key(&rejected_node));
        assert!(!audio.pcm_unavailable.contains(&rejected_node));
        assert!(!audio.pcm_ended.contains(&rejected_node));
        assert!(!audio.pcm_audio.contains_key(&rejected_node));
        assert!(!audio.pending_pcm_audio.contains_key(&rejected_node));
        assert!(!audio.deferred_pcm.contains_node(rejected_node));
    }

    #[test]
    fn seek_cancels_pending_pcm_startup_and_rejects_late_completion() {
        let mut audio = IsolatedHtmlVideoAudio::new(RendererHtmlVideoMediaBudget::default());

        let (startup_sender, startup_receiver) = mpsc::channel();
        let (pcm_sender, pcm_receiver) = sync_channel(1);

        audio.pending_pcm_audio.insert(
            12,
            PendingPcmIsolatedHtmlVideoAudio {
                receiver: startup_receiver,
                sender: Some(pcm_sender),
                media_time_seconds: 2.0,
                playing: false,
            },
        );
        assert!(audio.deferred_pcm.push(12, test_audio_frame(0.5)).is_ok());

        let mut renderer_process = None;
        audio.handle_playback(
            &mut renderer_process,
            RendererHtmlVideoPlaybackEvent {
                node_index: 12,
                command: HtmlVideoPlaybackCommand::Seek {
                    resume_after_seek: true,
                },
                media_time_seconds: 12.5,
            },
        );

        assert!(!audio.has_pending_audio());
        assert!(!audio.has_active_audio());
        assert_eq!(audio.deferred_pcm.frame_count, 0);
        assert_eq!(audio.deferred_pcm.byte_count, 0);
        assert_eq!(
            audio.pcm_desired_state.get(&12),
            Some(&(12.5, true)),
            "the new seek position and playback intent must be retained"
        );

        assert!(
            matches!(pcm_receiver.try_recv(), Err(TryRecvError::Disconnected)),
            "seek must disconnect the previous startup PCM input"
        );

        assert!(
            startup_sender.send(Ok(None)).is_err(),
            "completion from the cancelled startup must not reach the coordinator"
        );
    }
}
