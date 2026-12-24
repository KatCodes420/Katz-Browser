use std::time::{Duration, Instant};

use katz_ipc::{BrowserInputModifiers, IpcMessageKind};

use super::isolated_renderer_state::RendererPollResult;
use super::logical_frame_dimensions;
use super::toolbar::TOOLBAR_HEIGHT_PX;
use crate::renderer_host::RendererHtmlVideoAudioEvent;

impl super::KatzGui {
    pub(super) fn renderer_input_modifiers(&self) -> BrowserInputModifiers {
        BrowserInputModifiers {
            shift_key: self.modifiers.shift_key(),
            ctrl_key: self.modifiers.control_key(),
            alt_key: self.modifiers.alt_key(),
            meta_key: self.modifiers.super_key(),
        }
    }

    pub(super) fn handle_isolated_renderer_failure(&mut self, detail: String) {
        eprintln!("Isolated renderer stopped: {detail}");

        // Keep isolated mode enabled so the document can never fall back
        // to execution in the browser process.
        self.renderer_state.mark_failed();
        self.renderer_touch_drag_active = false;
        self.isolated_video_audio.clear();

        self.toolbar.page_title = "Renderer stopped — Reload or enter another address".to_owned();
        self.title = "Katz Browser — Renderer stopped".to_owned();

        if let Some(window) = self.window.as_ref() {
            window.set_title(&self.title);
            window.set_ime_allowed(false);
        }

        self.request_redraw();
    }

    pub(super) fn queue_renderer_viewport_resize(&mut self, debounce: Duration) {
        if !self.renderer_state.has_process() {
            return;
        }

        let Some((size, scale_factor)) = self
            .window
            .as_ref()
            .map(|window| (window.inner_size(), window.scale_factor()))
        else {
            return;
        };

        if size.width == 0 || size.height == 0 {
            return;
        }

        let (render_width, render_height) =
            logical_frame_dimensions(size.width, size.height, scale_factor);
        let page_height = render_height.saturating_sub(TOOLBAR_HEIGHT_PX).max(1);

        self.renderer_state
            .queue_viewport_resize((render_width, page_height), debounce);
    }

    pub(super) fn flush_pending_renderer_viewport(&mut self) {
        if let Some(Err(error)) = self.renderer_state.flush_pending_viewport(Instant::now()) {
            eprintln!("Could not update isolated renderer viewport: {error}");
        }
    }

    pub(super) fn send_renderer_input(&mut self, build: impl FnOnce([u8; 16]) -> IpcMessageKind) {
        let Some(renderer) = self.renderer_state.process_mut() else {
            return;
        };

        let message = build(renderer.document_context_id());
        if let Err(error) = renderer.send_input_message(message) {
            eprintln!("Could not forward input to isolated renderer: {error}");
        }
    }
}

impl super::KatzGui {
    pub(super) fn poll_isolated_renderer(&mut self) -> bool {
        // Retry packets first. If the device worker has caught up, this frees
        // bounded deferred capacity before the renderer host is drained.
        self.isolated_video_audio
            .flush_deferred_pcm(self.renderer_state.process_slot_mut());

        let audio_event_limit = self.isolated_video_audio.available_deferred_frame_slots();

        let RendererPollResult {
            frame_changed: renderer_frame_changed,
            navigation_request,
            failure: renderer_failure,
            audio_events: isolated_audio_events,
        } = self
            .renderer_state
            .poll_with_audio_event_limit(audio_event_limit);

        if let Some(detail) = renderer_failure.as_ref() {
            self.handle_isolated_renderer_failure(detail.clone());
        }

        let navigation_succeeded = navigation_request
            .as_deref()
            .is_some_and(|destination| self.navigate_url(destination, true));

        if renderer_failure.is_none() && !navigation_succeeded {
            for event in isolated_audio_events {
                match event {
                    RendererHtmlVideoAudioEvent::PcmFrame(frame) => self
                        .isolated_video_audio
                        .handle_pcm_frame(self.renderer_state.process_slot_mut(), frame),
                    RendererHtmlVideoAudioEvent::Playback(event) => self
                        .isolated_video_audio
                        .handle_playback(self.renderer_state.process_slot_mut(), event),
                    RendererHtmlVideoAudioEvent::Status(event) => self
                        .isolated_video_audio
                        .handle_audio_status(self.renderer_state.process_slot_mut(), event),
                }
            }
            self.isolated_video_audio
                .poll_startups(self.renderer_state.process_slot_mut());
            self.isolated_video_audio
                .flush_deferred_pcm(self.renderer_state.process_slot_mut());
            self.isolated_video_audio
                .send_clocks(self.renderer_state.process_slot_mut(), Instant::now());
        }
        renderer_frame_changed
    }
}
