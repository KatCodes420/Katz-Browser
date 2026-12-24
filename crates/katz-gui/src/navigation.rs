use std::time::Duration;
use url::Url;

use crate::renderer_host::RendererProcessHost;

use super::{document_page_title, document_video_sources, normalize_address};

impl super::KatzGui {
    pub(super) fn navigate_to(&mut self, address: &str) {
        let _ = self.navigate_url(address, true);
    }

    fn navigate_isolated_url(&mut self, address: &str, add_history: bool) -> bool {
        let normalized = match normalize_address(address) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("Invalid navigation address: {error}");
                return false;
            }
        };

        let requested_url = match Url::parse(&normalized) {
            Ok(url)
                if matches!(url.scheme(), "http" | "https")
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none() =>
            {
                url
            }
            Ok(_) => {
                eprintln!("Isolated renderer supports only credential-free HTTP(S) navigation.");
                return false;
            }
            Err(error) => {
                eprintln!("Could not parse navigation URL: {error}");
                return false;
            }
        };

        // Keep the current renderer alive until the candidate has fetched,
        // initialized and produced its first committed frame.
        let candidate = match RendererProcessHost::launch_with_html_video_media_budget(
            &requested_url,
            self.active_tab.isolated_video_audio.media_budget(),
        ) {
            Ok(candidate) => candidate,
            Err(error) => {
                eprintln!("Isolated navigation failed for {requested_url}: {error}");
                return false;
            }
        };

        let final_url = candidate.final_url().as_str().to_owned();
        let page_title = final_url.clone();

        if add_history {
            self.active_tab
                .history
                .truncate(self.active_tab.history_index.saturating_add(1));

            if self.active_tab.history.last().map(String::as_str) != Some(final_url.as_str()) {
                self.active_tab.history.push(final_url.clone());
            }

            if self.active_tab.history.is_empty() {
                self.active_tab.history.push(final_url.clone());
            }

            if self.active_tab.history.len() > 256 {
                self.active_tab.history.remove(0);
            }

            self.active_tab.history_index = self.active_tab.history.len().saturating_sub(1);
        }

        self.active_tab.toolbar.address = final_url.clone();
        self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();
        self.active_tab.toolbar.address_focused = false;
        self.active_tab.toolbar.select_all = false;
        self.active_tab.toolbar.page_title = page_title.clone();
        self.active_tab.title = format!("Katz Browser — {page_title}");

        self.active_tab.video = None;
        self.active_tab._audio = None;
        self.active_tab.pending_remote_audio = None;
        self.active_tab.isolated_video_audio.clear();
        self.active_tab.html_video_players.clear();
        self.active_tab.pending_html_video_requests.clear();
        self.active_tab.queued_html_video_sources.clear();

        self.active_tab.input_dispatcher.page_scroll_y = 0.0;
        self.active_tab.input_dispatcher.scroll_offsets.clear();
        self.active_tab.input_dispatcher.mouse_down_target = None;
        self.active_tab
            .input_dispatcher
            .pending_keyboard_activations
            .clear();
        self.active_tab.input_dispatcher.page_input = None;
        self.active_tab.dragging_scrollbar = None;
        self.active_tab.dragging_video_timeline = None;
        self.active_tab.touch_video_play_button = None;
        self.mouse_buttons = 0;
        self.active_tab.touch_input.reset();
        self.active_tab.renderer_touch_drag_active = false;
        self.active_tab.layout = None;
        self.active_tab.styles = None;

        if !self.servicing_background_tab {
            if let Some(window) = self.window.as_ref() {
                window.set_title(&self.active_tab.title);
                window.set_ime_allowed(false);
            }
        }

        // Swapping drops the previous renderer only after candidate success.
        self.active_tab.renderer_state.replace_process(candidate);
        self.active_tab.is_new_tab = false;
        self.queue_renderer_viewport_resize(Duration::ZERO);
        self.flush_pending_renderer_viewport();
        self.request_redraw();
        eprintln!("Loaded {final_url} in isolated renderer.");
        true
    }

    pub(super) fn navigate_url(&mut self, address: &str, add_history: bool) -> bool {
        if self.active_tab.renderer_state.is_enabled() {
            return self.navigate_isolated_url(address, add_history);
        }

        match self.active_tab.session.navigate(address) {
            Ok(navigation) => {
                let final_url = navigation.final_url.clone();

                if add_history {
                    self.active_tab
                        .history
                        .truncate(self.active_tab.history_index.saturating_add(1));

                    if self.active_tab.history.last().map(String::as_str)
                        != Some(final_url.as_str())
                    {
                        self.active_tab.history.push(final_url.clone());
                    }

                    if self.active_tab.history.is_empty() {
                        self.active_tab.history.push(final_url.clone());
                    }

                    if self.active_tab.history.len() > 256 {
                        self.active_tab.history.remove(0);
                    }

                    self.active_tab.history_index = self.active_tab.history.len().saturating_sub(1);
                }

                let page_title = document_page_title(&self.active_tab.session)
                    .unwrap_or_else(|| final_url.clone());

                self.active_tab.toolbar.address = final_url.clone();
                self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();
                self.active_tab.toolbar.address_focused = false;
                self.active_tab.toolbar.select_all = false;
                self.active_tab.toolbar.page_title = page_title.clone();

                self.active_tab.title = format!("Katz Browser — {page_title}");
                self.active_tab.is_new_tab = false;

                // Video node IDs belong to one document. Never carry players
                // or request mappings across a successful navigation.
                self.active_tab.video = None;
                self.active_tab._audio = None;
                self.active_tab.pending_remote_audio = None;
                self.active_tab.isolated_video_audio.clear();
                self.active_tab.html_video_players.clear();
                self.active_tab.pending_html_video_requests.clear();
                self.active_tab.queued_html_video_sources =
                    document_video_sources(&self.active_tab.session);
                self.start_next_html_video_request();

                self.active_tab.input_dispatcher.page_scroll_y = 0.0;
                self.active_tab.input_dispatcher.scroll_offsets.clear();
                self.active_tab.dragging_scrollbar = None;
                self.active_tab.dragging_video_timeline = None;
                self.active_tab.touch_video_play_button = None;
                self.mouse_buttons = 0;
                self.active_tab.touch_input.reset();
                self.active_tab.renderer_touch_drag_active = false;
                self.active_tab.input_dispatcher.mouse_down_target = None;
                self.active_tab
                    .input_dispatcher
                    .pending_keyboard_activations
                    .clear();
                self.active_tab.input_dispatcher.page_input = None;
                self.active_tab.layout = None;
                self.active_tab.styles = None;

                if !self.servicing_background_tab {
                    if let Some(window) = self.window.as_ref() {
                        window.set_title(&self.active_tab.title);
                        window.set_ime_allowed(false);
                    }
                }

                self.relayout();
                self.request_redraw();
                eprintln!("Loaded {final_url}");
                true
            }
            Err(error) => {
                eprintln!("Navigation failed for {address}: {error:?}");
                false
            }
        }
    }

    pub(super) fn go_back(&mut self) {
        let Some(index) = self.active_tab.history_index.checked_sub(1) else {
            return;
        };

        let Some(address) = self.active_tab.history.get(index).cloned() else {
            return;
        };

        if self.navigate_url(&address, false) {
            self.active_tab.history_index = index;
            self.request_redraw();
        }
    }

    pub(super) fn go_forward(&mut self) {
        let index = self.active_tab.history_index + 1;
        let Some(address) = self.active_tab.history.get(index).cloned() else {
            return;
        };

        if self.navigate_url(&address, false) {
            self.active_tab.history_index = index;
            self.request_redraw();
        }
    }

    pub(super) fn reload_current(&mut self) {
        let address = if self.active_tab.renderer_state.is_enabled() {
            Some(self.active_tab.toolbar.address.clone())
        } else {
            self.active_tab.session.current_url().map(str::to_owned)
        };

        let Some(address) = address else {
            return;
        };

        let _ = self.navigate_url(&address, false);
    }

    pub(super) fn submit_address(&mut self) {
        let address = match normalize_address(&self.active_tab.toolbar.address) {
            Ok(address) => address,
            Err(error) => {
                eprintln!("Address bar: {error}");
                return;
            }
        };

        if self.navigate_url(&address, true) {
            self.blur_address();
        }
    }
}
