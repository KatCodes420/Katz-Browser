use std::{
    error::Error,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TryRecvError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use super::audio_backend::AudioPlaybackClock;
use katz_media::{VideoFrame, WebmVp9Decoder};

pub(super) enum VideoWorkerMessage {
    Duration(Option<f64>),
    Frame(GuiVideoFrame),
    Finished,
    Failed(String),
}

/// Decodes WebM frames away from the GUI event loop.
/// The bounded channel limits queued decoded-frame memory.
pub(super) struct LocalVideoPlayback {
    pub(super) receiver: Receiver<VideoWorkerMessage>,
    pub(super) current_frame: Option<GuiVideoFrame>,
    pub(super) next_frame: Option<GuiVideoFrame>,
    pub(super) started_at: Option<Instant>,
    pub(super) paused_at: Option<Instant>,
    pub(super) media_start_seconds: Option<f64>,
    pub(super) duration_seconds: Option<f64>,
    pub(super) source_bytes: Option<Arc<Vec<u8>>>,
    pub(super) pending_seek_seconds: Option<f64>,
    pub(super) resume_after_seek: bool,
    pub(super) scrub_preview_seconds: Option<f64>,
    pub(super) audio_clock: Option<AudioPlaybackClock>,
    pub(super) finished: bool,
}

impl LocalVideoPlayback {
    pub(super) fn spawn(path: &Path) -> Result<Self, Box<dyn Error>> {
        let path = path.to_path_buf();
        let (sender, receiver) = sync_channel(2);

        let _worker_thread = thread::Builder::new()
            .name("katz-vp9-decoder".to_owned())
            .spawn(move || decode_video_file(path, sender))?;

        Ok(Self {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        })
    }

    pub(super) fn spawn_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Self, Box<dyn Error>> {
        let (sender, receiver) = sync_channel(2);
        let worker_bytes = Arc::clone(&bytes);

        let _worker_thread = thread::Builder::new()
            .name("katz-vp9-network-decoder".to_owned())
            .spawn(move || decode_video_shared_bytes(worker_bytes, sender))?;

        Ok(Self {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: Some(bytes),
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        })
    }

    pub(super) fn frame(&self) -> Option<&GuiVideoFrame> {
        self.current_frame.as_ref()
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// Restore the pause state captured before a tentative touch activation.
    pub(super) fn restore_paused_state(&mut self, was_paused: bool, now: Instant) {
        if self.is_paused() != was_paused {
            self.toggle_play_pause(now);
        }
    }

    pub(super) fn toggle_play_pause(&mut self, now: Instant) {
        if let Some(paused_at) = self.paused_at.take() {
            let pause_duration = now.saturating_duration_since(paused_at);
            if let Some(started_at) = self.started_at {
                self.started_at = started_at.checked_add(pause_duration);
            }
        } else {
            self.paused_at = Some(now);
        }
    }

    pub(super) fn position_seconds(&self) -> f64 {
        if let Some(position) = self.scrub_preview_seconds {
            return position;
        }

        if let Some(position) = self.pending_seek_seconds {
            return position;
        }

        let Some(timestamp) = self
            .current_frame
            .as_ref()
            .and_then(|frame| frame.timestamp_seconds)
            .filter(|seconds| seconds.is_finite())
        else {
            return 0.0;
        };

        (timestamp - self.media_start_seconds.unwrap_or(timestamp)).clamp(0.0, 86_400.0)
    }

    /// Restarts network-backed decoding at the requested media position.
    /// Decoding happens on a worker; the currently displayed frame is kept
    /// until a frame from the new position is ready.
    pub(super) fn seek_to_seconds(
        &mut self,
        seconds: f64,
        now: Instant,
        resume_after_seek: bool,
    ) -> Result<(), String> {
        if !seconds.is_finite() {
            return Err("Video seek position must be finite.".to_owned());
        }

        let bytes = self
            .source_bytes
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| "Seeking is unavailable for this video source.".to_owned())?;

        let duration = self
            .duration_seconds
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .ok_or_else(|| "Video duration is not available yet.".to_owned())?;

        let target = seconds.clamp(0.0, duration);
        let media_start = self
            .media_start_seconds
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        let absolute_target = media_start + target;

        if !absolute_target.is_finite() {
            return Err("Video seek timestamp is invalid.".to_owned());
        }

        let (sender, receiver) = sync_channel(2);
        let _worker_thread = thread::Builder::new()
            .name("katz-vp9-seek-decoder".to_owned())
            .spawn(move || decode_video_shared_bytes_from(bytes, sender, Some(absolute_target)))
            .map_err(|error| format!("Could not start video seek worker: {error}"))?;

        // Replacing the receiver disconnects the previous worker.
        self.receiver = receiver;
        self.next_frame = None;
        self.finished = false;
        self.pending_seek_seconds = Some(target);
        self.started_at = now.checked_sub(Duration::from_secs_f64(target.min(86_400.0)));
        self.resume_after_seek = resume_after_seek;

        // Reset the pause origin for every seek. Otherwise, a video
        // paused long before seeking would shift its playback clock by
        // the entire pre-seek pause when it is eventually resumed.
        self.paused_at = Some(now);

        Ok(())
    }

    pub(super) fn receive_next_frame(&mut self) -> Result<(), String> {
        if self.next_frame.is_some() || self.finished {
            return Ok(());
        }

        loop {
            match self.receiver.try_recv() {
                Ok(VideoWorkerMessage::Duration(duration)) => {
                    self.duration_seconds =
                        duration.filter(|value| value.is_finite() && *value > 0.0);
                }
                Ok(VideoWorkerMessage::Frame(frame)) => {
                    self.next_frame = Some(frame);
                    return Ok(());
                }
                Ok(VideoWorkerMessage::Finished) => {
                    self.finished = true;
                    return Ok(());
                }
                Ok(VideoWorkerMessage::Failed(error)) => {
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

    fn frame_media_offset(&self, frame: &GuiVideoFrame) -> f64 {
        let timestamp = frame
            .timestamp_seconds
            .filter(|seconds| seconds.is_finite())
            .or(self.media_start_seconds)
            .unwrap_or(0.0);

        let media_start = self.media_start_seconds.unwrap_or(timestamp);
        (timestamp - media_start).clamp(0.0, 86_400.0)
    }

    pub(super) fn frame_deadline(&self, frame: &GuiVideoFrame) -> Instant {
        let delay = Duration::from_secs_f64(self.frame_media_offset(frame));

        self.started_at
            .and_then(|start| start.checked_add(delay))
            .unwrap_or_else(Instant::now)
    }

    pub(super) fn frame_is_due(&self, frame: &GuiVideoFrame, now: Instant) -> bool {
        if self.is_paused() {
            return false;
        }
        if let Some(clock) = &self.audio_clock {
            self.frame_media_offset(frame) <= clock.media_time_seconds()
        } else {
            self.frame_deadline(frame) <= now
        }
    }

    pub(super) fn next_frame_deadline(&self, now: Instant) -> Option<Instant> {
        if self.is_paused() {
            return None;
        }
        let frame = self.next_frame.as_ref()?;

        if let Some(clock) = &self.audio_clock {
            let remaining = (self.frame_media_offset(frame) - clock.media_time_seconds()).max(0.0);

            Some(
                now.checked_add(Duration::from_secs_f64(remaining))
                    .unwrap_or(now),
            )
        } else {
            Some(self.frame_deadline(frame))
        }
    }

    /// Presents the newest frame whose timestamp is due.
    /// Frames that are already late are skipped instead of shown in a burst.
    pub(super) fn advance(&mut self, now: Instant) -> Result<bool, String> {
        if self.pending_seek_seconds.is_some() {
            self.receive_next_frame()?;

            let seek_frame_ready = self
                .next_frame
                .as_ref()
                .is_some_and(|frame| self.is_paused() || self.frame_deadline(frame) <= now);

            if seek_frame_ready {
                self.current_frame = self.next_frame.take();
                self.pending_seek_seconds = None;

                if self.resume_after_seek {
                    self.resume_after_seek = false;
                    self.toggle_play_pause(now);
                }

                return Ok(true);
            }

            if self.finished {
                self.pending_seek_seconds = None;
                self.resume_after_seek = false;
            }

            return Ok(false);
        }

        if self.is_paused() {
            return Ok(false);
        }
        let mut changed = false;

        if self.current_frame.is_none() {
            self.receive_next_frame()?;

            let Some(frame) = self.next_frame.take() else {
                return Ok(false);
            };

            self.media_start_seconds = Some(
                frame
                    .timestamp_seconds
                    .filter(|seconds| seconds.is_finite())
                    .unwrap_or(0.0),
            );
            self.started_at = Some(now);
            self.current_frame = Some(frame);

            changed = true;
        }

        while {
            self.receive_next_frame()?;
            self.next_frame
                .as_ref()
                .is_some_and(|frame| self.frame_is_due(frame, now))
        } {
            self.current_frame = self.next_frame.take();

            changed = true;
        }

        Ok(changed)
    }
}

/// Demuxes and decodes the video on the worker thread.
/// GUI-ready video frame using the renderer's packed 0x00RRGGBB format.
pub(super) struct GuiVideoFrame {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) timestamp_seconds: Option<f64>,
    pub(super) pixels: Vec<u32>,
}

/// Convert decoder RGBA bytes to packed RGB pixels.
/// This work happens on the decoder worker, not during window drawing.
pub(super) fn prepare_video_frame(frame: VideoFrame) -> Result<GuiVideoFrame, String> {
    if frame.width == 0 || frame.height == 0 {
        return Err("Decoded video frame has zero dimensions.".to_owned());
    }

    let pixel_count = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "Decoded frame pixel count overflow.".to_owned())?;

    let expected_bytes = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "Decoded RGBA buffer size overflow.".to_owned())?;

    if frame.rgba.len() != expected_bytes {
        return Err(format!(
            "Decoded RGBA buffer has {} bytes; expected {expected_bytes}.",
            frame.rgba.len()
        ));
    }

    let mut pixels = Vec::with_capacity(pixel_count);

    for rgba in frame.rgba.chunks_exact(4) {
        pixels.push((u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]));
    }

    Ok(GuiVideoFrame {
        width: frame.width,
        height: frame.height,
        timestamp_seconds: frame.timestamp_seconds(),
        pixels,
    })
}

/// Demuxes, decodes and prepares video frames on the worker thread.
fn decode_video_file(path: PathBuf, sender: SyncSender<VideoWorkerMessage>) {
    let result = (|| -> Result<(), String> {
        let mut decoder = WebmVp9Decoder::open(&path).map_err(|error| error.to_string())?;

        sender
            .send(VideoWorkerMessage::Duration(decoder.duration_seconds()))
            .map_err(|_| "Video playback receiver was closed.".to_owned())?;

        while let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            let frame = prepare_video_frame(frame)?;

            sender
                .send(VideoWorkerMessage::Frame(frame))
                .map_err(|_| "Video playback receiver was closed.".to_owned())?;
        }

        Ok(())
    })();

    let message = match result {
        Ok(()) => VideoWorkerMessage::Finished,
        Err(error) => VideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(message);
}

/// Decodes a shared network response away from the GUI event loop.
fn decode_video_shared_bytes(bytes: Arc<Vec<u8>>, sender: SyncSender<VideoWorkerMessage>) {
    decode_video_shared_bytes_from(bytes, sender, None);
}

/// Reopens a WebM stream and decodes forward to the requested absolute
/// timestamp. If the requested position is beyond the final frame, the
/// final preceding frame is presented instead.
fn decode_video_shared_bytes_from(
    bytes: Arc<Vec<u8>>,
    sender: SyncSender<VideoWorkerMessage>,
    target_timestamp_seconds: Option<f64>,
) {
    let result = (|| -> Result<(), String> {
        let mut decoder =
            WebmVp9Decoder::from_shared_bytes(bytes).map_err(|error| error.to_string())?;

        sender
            .send(VideoWorkerMessage::Duration(decoder.duration_seconds()))
            .map_err(|_| "Video playback receiver was closed.".to_owned())?;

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

            let frame = prepare_video_frame(frame)?;
            sender
                .send(VideoWorkerMessage::Frame(frame))
                .map_err(|_| "Video playback receiver was closed.".to_owned())?;
            reached_target = true;
        }

        if !reached_target {
            if let Some(frame) = last_before_target {
                let frame = prepare_video_frame(frame)?;
                sender
                    .send(VideoWorkerMessage::Frame(frame))
                    .map_err(|_| "Video playback receiver was closed.".to_owned())?;
            }
        }

        Ok(())
    })();

    let message = match result {
        Ok(()) => VideoWorkerMessage::Finished,
        Err(error) => VideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(message);
}

impl super::KatzGui {
    pub(super) fn poll_video_playback(&mut self) -> (bool, Instant) {
        // Wait for audio prebuffering to finish before starting video timing.
        let audio_start_result = self
            .active_tab
            .pending_remote_audio
            .as_ref()
            .map(|receiver| receiver.try_recv());

        match audio_start_result {
            Some(Ok(Ok(Some(audio)))) => {
                if let Some(video) = self.active_tab.video.as_mut() {
                    video.audio_clock = Some(audio.clock.clone());
                }

                self.active_tab._audio = Some(audio);
                self.active_tab.pending_remote_audio = None;
                eprintln!("Remote Opus audio output started.");
            }
            Some(Ok(Ok(None))) => {
                self.active_tab.pending_remote_audio = None;
                eprintln!("Remote WebM has no Opus audio track; continuing video only.");
            }
            Some(Ok(Err(error))) => {
                self.active_tab.pending_remote_audio = None;
                eprintln!("Remote audio unavailable: {error}. Continuing video only.");
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.active_tab.pending_remote_audio = None;
                eprintln!("Remote audio startup worker disconnected; continuing video only.");
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        let audio_initializing = self.active_tab.pending_remote_audio.is_some();
        let now = Instant::now();

        let video_result = if audio_initializing {
            None
        } else {
            self.active_tab
                .video
                .as_mut()
                .map(|video| video.advance(now))
        };

        let video_changed = match video_result {
            Some(Ok(changed)) => changed,
            Some(Err(error)) => {
                eprintln!("Local video playback stopped: {error}");
                self.active_tab.video = None;
                false
            }
            None => false,
        };

        let mut html_video_changed = false;
        let mut failed_html_video_nodes = Vec::new();

        for (node_index, playback) in &mut self.active_tab.html_video_players {
            match playback.advance(now) {
                Ok(changed) => {
                    html_video_changed |= changed;
                }
                Err(error) => {
                    eprintln!("HTML video playback for DOM node {node_index} stopped: {error}");
                    failed_html_video_nodes.push(*node_index);
                }
            }
        }

        for node_index in failed_html_video_nodes {
            self.active_tab.html_video_players.remove(&node_index);
        }
        (video_changed || html_video_changed, now)
    }
}

impl super::KatzGui {
    fn active_tab_next_wake_deadline(&self, now: Instant) -> Instant {
        // Keep the normal asynchronous browser poll while also waking at
        // the next video presentation timestamp when it is sooner.
        let poll_interval = if self.active_tab.isolated_video_audio.has_active_audio()
            || self.active_tab.isolated_video_audio.has_pending_audio()
            || self
                .active_tab
                .video
                .as_ref()
                .is_some_and(|video| video.audio_clock.is_some())
            || self
                .active_tab
                .html_video_players
                .values()
                .any(|video| !video.is_paused() || video.pending_seek_seconds.is_some())
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(50)
        };

        let fallback_wake = now + poll_interval;
        self.active_tab
            .video
            .as_ref()
            .and_then(|video| video.next_frame_deadline(now))
            .into_iter()
            .chain(
                self.active_tab
                    .html_video_players
                    .values()
                    .filter_map(|video| video.next_frame_deadline(now)),
            )
            .chain(self.active_tab.session.next_timer_deadline())
            .min()
            .map_or(fallback_wake, |deadline| deadline.min(fallback_wake))
    }

    pub(super) fn next_wake_deadline(&mut self, now: Instant) -> Instant {
        let Some(active_id) = self.tabs.active_id() else {
            return now + Duration::from_millis(50);
        };

        let tab_ids = self.tabs.tab_ids().to_vec();
        let mut earliest = now + Duration::from_millis(50);

        for id in tab_ids {
            if self.tabs.activate(id, &mut self.active_tab) {
                earliest = earliest.min(self.active_tab_next_wake_deadline(now));
            }
        }

        let restored = self.tabs.activate(active_id, &mut self.active_tab);
        debug_assert!(restored, "wake scheduling lost the active tab");

        earliest
    }
}

#[cfg(test)]
mod touch_cancel_tests {
    use super::{LocalVideoPlayback, VideoWorkerMessage};
    use std::sync::mpsc::sync_channel;
    use std::time::Instant;

    fn playback(initially_paused: bool) -> LocalVideoPlayback {
        let (sender, receiver) = sync_channel::<VideoWorkerMessage>(1);
        drop(sender);

        LocalVideoPlayback {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            paused_at: initially_paused.then(Instant::now),
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        }
    }

    #[test]
    fn cancelled_touch_restores_original_pause_state() {
        let mut playing = playback(false);
        playing.toggle_play_pause(Instant::now());
        assert!(playing.is_paused());

        playing.restore_paused_state(false, Instant::now());
        assert!(!playing.is_paused());

        let mut paused = playback(true);
        paused.toggle_play_pause(Instant::now());
        assert!(!paused.is_paused());

        paused.restore_paused_state(true, Instant::now());
        assert!(paused.is_paused());
    }
}
