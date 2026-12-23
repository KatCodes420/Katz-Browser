use super::renderer_host::{
    RendererHtmlVideoMedia, RendererHtmlVideoPlaybackEvent, RendererProcessHost,
};
use std::time::{Duration, Instant};

/// Owns the isolated renderer process and its lifecycle-only state.
///
/// Native window operations and window geometry remain in KatzGui.
pub(super) struct IsolatedRendererState {
    process: Option<RendererProcessHost>,
    enabled: bool,
    viewport_size: Option<(u32, u32)>,
    pending_viewport: Option<(u32, u32, Instant)>,
}

/// Events collected during one renderer IPC poll.
#[derive(Default)]
pub(super) struct RendererPollResult {
    pub(super) frame_changed: bool,
    pub(super) navigation_request: Option<String>,
    pub(super) failure: Option<String>,
    pub(super) video_media: Vec<RendererHtmlVideoMedia>,
    pub(super) playback_events: Vec<RendererHtmlVideoPlaybackEvent>,
}

impl IsolatedRendererState {
    pub(super) fn new(enabled: bool, process: Option<RendererProcessHost>) -> Self {
        Self {
            process,
            enabled,
            viewport_size: None,
            pending_viewport: None,
        }
    }

    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn has_process(&self) -> bool {
        self.process.is_some()
    }

    pub(super) fn process(&self) -> Option<&RendererProcessHost> {
        self.process.as_ref()
    }

    pub(super) fn process_mut(&mut self) -> Option<&mut RendererProcessHost> {
        self.process.as_mut()
    }

    /// Poll the child process and collect events for the GUI event loop.
    ///
    /// An absent process produces an empty result. A poll error is returned
    /// as a failure event, matching the previous event-loop behavior.
    pub(super) fn poll(&mut self) -> RendererPollResult {
        let Some(renderer) = self.process.as_mut() else {
            return RendererPollResult::default();
        };

        match renderer.poll() {
            Ok(frame_changed) => RendererPollResult {
                frame_changed,
                navigation_request: renderer.take_navigation_request(),
                failure: None,
                video_media: renderer.take_html_video_media(),
                playback_events: renderer.take_html_video_playback_events(),
            },
            Err(error) => RendererPollResult {
                failure: Some(error.to_string()),
                ..RendererPollResult::default()
            },
        }
    }

    /// Provides the process slot to the HTML video/audio coordinator.
    pub(super) fn process_slot_mut(&mut self) -> &mut Option<RendererProcessHost> {
        &mut self.process
    }

    /// Commit a candidate only after it has launched successfully.
    pub(super) fn replace_process(&mut self, candidate: RendererProcessHost) {
        self.process = Some(candidate);
        self.viewport_size = None;
        self.pending_viewport = None;
    }

    /// Drop a failed child but never permit in-process fallback.
    pub(super) fn mark_failed(&mut self) {
        drop(self.process.take());
        self.pending_viewport = None;
        self.viewport_size = None;
        // `enabled` deliberately remains true.
    }

    pub(super) fn queue_viewport_resize(&mut self, dimensions: (u32, u32), debounce: Duration) {
        if self.process.is_none() {
            return;
        }

        if self.viewport_size == Some(dimensions) {
            self.pending_viewport = None;
            return;
        }

        self.pending_viewport = Some((dimensions.0, dimensions.1, Instant::now() + debounce));
    }

    /// Sends a matured resize and caches dimensions only on success.
    /// `None` means no resize was ready or no renderer remained.
    pub(super) fn flush_pending_viewport(&mut self, now: Instant) -> Option<Result<(), String>> {
        let (width, height, deadline) = self.pending_viewport?;

        if now < deadline {
            return None;
        }

        self.pending_viewport = None;

        let renderer = self.process.as_mut()?;
        let result = renderer
            .send_viewport_resize(width, height)
            .map_err(|error| error.to_string());

        if result.is_ok() {
            self.viewport_size = Some((width, height));
        }

        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_keeps_isolated_mode_enabled_and_clears_viewport_state() {
        let mut state = IsolatedRendererState::new(true, None);
        state.viewport_size = Some((800, 600));
        state.pending_viewport = Some((1024, 768, Instant::now() + Duration::from_secs(1)));

        state.mark_failed();

        assert!(state.is_enabled());
        assert!(!state.has_process());
        assert_eq!(state.viewport_size, None);
        assert_eq!(state.pending_viewport, None);
    }

    #[test]
    fn viewport_resize_is_not_queued_without_a_process() {
        let mut state = IsolatedRendererState::new(true, None);

        state.queue_viewport_resize((1024, 768), Duration::ZERO);

        assert_eq!(state.pending_viewport, None);
        assert!(state.flush_pending_viewport(Instant::now()).is_none());
    }

    #[test]
    fn polling_without_a_process_returns_an_empty_result() {
        let mut state = IsolatedRendererState::new(true, None);

        let result = state.poll();

        assert!(!result.frame_changed);
        assert_eq!(result.navigation_request, None);
        assert_eq!(result.failure, None);
        assert!(result.video_media.is_empty());
        assert!(result.playback_events.is_empty());
    }

    #[test]
    fn disabled_renderer_state_does_not_claim_isolated_mode() {
        let state = IsolatedRendererState::new(false, None);

        assert!(!state.is_enabled());
        assert!(!state.has_process());
    }
}
