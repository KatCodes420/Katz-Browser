use std::{sync::Arc, thread};

use super::audio_backend::LocalAudioPlayback;
use super::video_playback::LocalVideoPlayback;

impl super::KatzGui {
    pub(super) fn start_next_html_video_request(&mut self) {
        // Keep only one HTML video request active at a time.
        if !self.pending_html_video_requests.is_empty() {
            return;
        }

        while let Some((node_index, src)) = self.queued_html_video_sources.pop_front() {
            match self.session.request_media_resource(&src) {
                Ok(request_id) => {
                    self.pending_html_video_requests
                        .insert(request_id, node_index);

                    eprintln!(
                        "Scheduled HTML video request {request_id} for DOM node {node_index}: {src}"
                    );
                    break;
                }
                Err(error) if error.contains("already in progress") => {
                    // For example, the command-line media request may still
                    // be active. Keep this source queued and retry on completion.
                    self.queued_html_video_sources.push_front((node_index, src));
                    break;
                }
                Err(error) => {
                    eprintln!("Could not schedule HTML video for DOM node {node_index}: {error}");
                }
            }
        }
    }

    pub(super) fn handle_async_media_completions(&mut self) {
        let media_report = self.session.process_async_media_completions();

        for error in media_report.errors {
            eprintln!("Remote media request failed: {error}");
        }

        for resource in media_report.resources {
            let final_url = resource.final_url;
            let shared_bytes = Arc::new(resource.body);

            if let Some(node_index) = self
                .pending_html_video_requests
                .remove(&resource.request_id)
            {
                match LocalVideoPlayback::spawn_shared_bytes(Arc::clone(&shared_bytes)) {
                    Ok(playback) => {
                        self.html_video_players.insert(node_index, playback);
                        eprintln!("Started HTML WebM video for DOM node {node_index}: {final_url}");
                    }
                    Err(error) => {
                        eprintln!("Could not start HTML video for DOM node {node_index}: {error}");
                    }
                }

                continue;
            }

            // Resources not associated with an HTML element retain the
            // existing command-line --video-url playback behavior.
            match LocalVideoPlayback::spawn_shared_bytes(Arc::clone(&shared_bytes)) {
                Ok(playback) => {
                    self.video = Some(playback);
                    self._audio = None;
                    self.pending_remote_audio = None;

                    let (audio_sender, audio_receiver) = std::sync::mpsc::channel();
                    let audio_bytes = Arc::clone(&shared_bytes);

                    match thread::Builder::new()
                        .name("katz-remote-audio-startup".to_owned())
                        .spawn(move || {
                            let result = LocalAudioPlayback::spawn_shared_bytes(audio_bytes)
                                .map_err(|error| error.to_string());

                            let _ = audio_sender.send(result);
                        }) {
                        Ok(_startup_thread) => {
                            self.pending_remote_audio = Some(audio_receiver);
                        }
                        Err(error) => {
                            eprintln!(
                                "Could not start remote audio initialization: {error}.                                  Continuing with video only."
                            );
                        }
                    }

                    eprintln!("Started remote WebM video decoder: {final_url}");
                }
                Err(error) => {
                    eprintln!("Could not start remote WebM decoder: {error}");
                }
            }
        }

        if media_report.failed > 0 {
            self.pending_html_video_requests.clear();
        }

        if media_report.completed > 0 {
            self.start_next_html_video_request();
        }
    }
}
