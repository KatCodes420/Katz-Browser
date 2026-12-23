// Coordinates audio playback associated with isolated HTML video elements.

use std::{collections::HashSet, sync::Arc, thread};

use super::*;
use crate::renderer_host::{
    RendererHtmlVideoMedia, RendererHtmlVideoMediaBudget, RendererHtmlVideoPlaybackEvent,
    RendererProcessHost,
};

struct PendingIsolatedHtmlVideoAudio {
    receiver: Receiver<Result<Option<LocalAudioPlayback>, String>>,
    media_time_seconds: f64,
    playing: bool,
}

pub(super) struct IsolatedHtmlVideoAudio {
    sources: HashMap<usize, RendererHtmlVideoMedia>,
    media_budget: RendererHtmlVideoMediaBudget,
    audio: HashMap<usize, LocalAudioPlayback>,
    pending_audio: HashMap<usize, PendingIsolatedHtmlVideoAudio>,
    unavailable: HashSet<usize>,
    last_clock: Option<Instant>,
}

impl IsolatedHtmlVideoAudio {
    pub(super) fn new(media_budget: RendererHtmlVideoMediaBudget) -> Self {
        Self {
            sources: HashMap::new(),
            media_budget,
            audio: HashMap::new(),
            pending_audio: HashMap::new(),
            unavailable: HashSet::new(),
            last_clock: None,
        }
    }

    pub(super) fn media_budget(&self) -> RendererHtmlVideoMediaBudget {
        self.media_budget.clone()
    }

    pub(super) fn has_active_audio(&self) -> bool {
        !self.audio.is_empty()
    }

    pub(super) fn has_pending_audio(&self) -> bool {
        !self.pending_audio.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.audio.clear();
        self.pending_audio.clear();
        self.sources.clear();
        self.unavailable.clear();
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

    fn start_audio(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        node_index: usize,
        media_time_seconds: f64,
        playing: bool,
    ) {
        let Some(source) = self.sources.get(&node_index) else {
            return;
        };
        let bytes = Arc::clone(&source.bytes);
        let input_reservation = source.reservation();
        let media_budget = self.media_budget.clone();

        self.pending_audio.remove(&node_index);
        self.unavailable.remove(&node_index);

        let (sender, receiver) = std::sync::mpsc::channel();

        match thread::Builder::new()
            .name("katz-isolated-html-audio".to_owned())
            .spawn(move || {
                let result = LocalAudioPlayback::spawn_shared_bytes_at_with_reservations(
                    bytes,
                    media_time_seconds,
                    !playing,
                    Some(media_budget),
                    Some(input_reservation),
                )
                .map_err(|error| error.to_string());
                let _ = sender.send(result);
            }) {
            Ok(_worker) => {
                self.pending_audio.insert(
                    node_index,
                    PendingIsolatedHtmlVideoAudio {
                        receiver,
                        media_time_seconds,
                        playing,
                    },
                );
            }
            Err(error) => {
                eprintln!("Could not start HTML video audio worker for node {node_index}: {error}");
                self.unavailable.insert(node_index);
                self.send_audio_clock(
                    renderer_process,
                    node_index,
                    media_time_seconds,
                    false,
                    playing,
                );
            }
        }
    }

    pub(super) fn handle_media(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        media: Vec<RendererHtmlVideoMedia>,
    ) {
        for resource in media {
            let node_index = resource.node_index;

            if resource.muted {
                self.sources.remove(&node_index);
                self.audio.remove(&node_index);
                self.pending_audio.remove(&node_index);
                self.unavailable.remove(&node_index);
                continue;
            }

            let existing_source_sizes = self
                .sources
                .iter()
                .map(|(&existing_node, source)| (existing_node, source.bytes.len()));

            if !isolated_html_video_source_budget_allows(
                existing_source_sizes,
                node_index,
                resource.bytes.len(),
            ) {
                // Do not retain a replacement that would exceed the
                // renderer's compressed-media memory budget.
                self.sources.remove(&node_index);
                self.audio.remove(&node_index);
                self.pending_audio.remove(&node_index);
                self.unavailable.insert(node_index);
                self.send_audio_clock(renderer_process, node_index, 0.0, false, true);

                eprintln!(
                    "Rejected isolated HTML video source for DOM node {node_index}:                      retained media budget exceeded (maximum {MAX_ISOLATED_HTML_VIDEO_SOURCES}                      sources / {MAX_ISOLATED_HTML_VIDEO_SOURCE_BYTES} bytes)."
                );
                continue;
            }

            self.sources.insert(node_index, resource);
            self.audio.remove(&node_index);
            self.start_audio(renderer_process, node_index, 0.0, true);

            eprintln!("Received isolated HTML video audio source for DOM node {node_index}.");
        }
    }

    pub(super) fn handle_playback(
        &mut self,
        renderer_process: &mut Option<RendererProcessHost>,
        event: RendererHtmlVideoPlaybackEvent,
    ) {
        let node_index = event.node_index;
        let media_time_seconds = event.media_time_seconds;

        if !self.sources.contains_key(&node_index) {
            return;
        }

        match event.command {
            HtmlVideoPlaybackCommand::Play => {
                if let Some(audio) = self.audio.get_mut(&node_index) {
                    if let Err(error) = audio.set_paused(false) {
                        eprintln!(
                            "Could not resume HTML video audio for node {node_index}: {error}"
                        );
                    }
                } else if let Some(pending) = self.pending_audio.get_mut(&node_index) {
                    pending.playing = true;
                } else if self.unavailable.contains(&node_index) {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        false,
                        true,
                    );
                } else {
                    self.start_audio(renderer_process, node_index, media_time_seconds, true);
                }
            }
            HtmlVideoPlaybackCommand::Pause => {
                if let Some(audio) = self.audio.get_mut(&node_index) {
                    if let Err(error) = audio.set_paused(true) {
                        eprintln!(
                            "Could not pause HTML video audio for node {node_index}: {error}"
                        );
                    }
                } else if let Some(pending) = self.pending_audio.get_mut(&node_index) {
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
                self.audio.remove(&node_index);
                self.pending_audio.remove(&node_index);

                if self.unavailable.contains(&node_index) {
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        false,
                        resume_after_seek,
                    );
                } else {
                    self.start_audio(
                        renderer_process,
                        node_index,
                        media_time_seconds,
                        resume_after_seek,
                    );
                }
            }
        }
    }

    pub(super) fn poll_startups(&mut self, renderer_process: &mut Option<RendererProcessHost>) {
        let nodes: Vec<usize> = self.pending_audio.keys().copied().collect();

        for node_index in nodes {
            let result = self
                .pending_audio
                .get(&node_index)
                .map(|pending| pending.receiver.try_recv());

            match result {
                Some(Ok(Ok(audio_result))) => {
                    let Some(pending) = self.pending_audio.remove(&node_index) else {
                        continue;
                    };

                    match audio_result {
                        Some(mut audio) => {
                            if audio.is_paused() != !pending.playing {
                                if let Err(error) = audio.set_paused(!pending.playing) {
                                    eprintln!(
                                        "Could not apply HTML video audio state for node {node_index}: {error}"
                                    );
                                }
                            }

                            let media_time = audio.clock.media_time_seconds();
                            let playing = !audio.is_paused();
                            self.audio.insert(node_index, audio);
                            self.send_audio_clock(
                                renderer_process,
                                node_index,
                                media_time,
                                true,
                                playing,
                            );

                            eprintln!(
                                "Isolated HTML video Opus audio started for DOM node {node_index}."
                            );
                        }
                        None => {
                            eprintln!(
                                "HTML video DOM node {node_index} has no supported Opus audio track; using video-only timing."
                            );
                            self.unavailable.insert(node_index);
                            self.send_audio_clock(
                                renderer_process,
                                node_index,
                                pending.media_time_seconds,
                                false,
                                pending.playing,
                            );
                        }
                    }
                }
                Some(Ok(Err(error))) => {
                    let Some(pending) = self.pending_audio.remove(&node_index) else {
                        continue;
                    };

                    eprintln!(
                        "Isolated HTML video audio unavailable for node {node_index}: {error}. Continuing video-only."
                    );
                    self.unavailable.insert(node_index);
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        pending.media_time_seconds,
                        false,
                        pending.playing,
                    );
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    let Some(pending) = self.pending_audio.remove(&node_index) else {
                        continue;
                    };

                    eprintln!(
                        "HTML video audio startup worker disconnected for node {node_index}."
                    );
                    self.unavailable.insert(node_index);
                    self.send_audio_clock(
                        renderer_process,
                        node_index,
                        pending.media_time_seconds,
                        false,
                        pending.playing,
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

        let clocks: Vec<(usize, f64, bool)> = self
            .audio
            .iter()
            .map(|(node_index, audio)| {
                (
                    *node_index,
                    audio.clock.media_time_seconds(),
                    !audio.is_paused(),
                )
            })
            .collect();

        for (node_index, media_time, playing) in clocks {
            self.send_audio_clock(renderer_process, node_index, media_time, true, playing);
        }
    }
}
