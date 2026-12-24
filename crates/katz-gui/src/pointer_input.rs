use std::time::Instant;

use katz_browser::MouseEventData;
use katz_ipc::IpcMessageKind;
use winit::event::TouchPhase;

use super::host_input::mouse_event_data;
use super::host_scroll::{TouchEndOutcome, TouchStartOutcome};
use super::toolbar::{TOOLBAR_HEIGHT, tab_strip_geometry, toolbar_geometry};

impl super::KatzGui {
    pub(super) fn handle_toolbar_press(&mut self, x: f64, y: f64) -> bool {
        if y >= TOOLBAR_HEIGHT as f64 {
            return false;
        }

        let width = self.viewport_width().round().max(0.0) as u32;
        let strip = tab_strip_geometry(width, self.tabs.len());

        for (index, rect) in strip.tabs.iter().enumerate() {
            if rect.contains(x, y) {
                self.activate_tab_at_index(index);
                self.request_redraw();
                return true;
            }
        }

        if strip.add.contains(x, y) {
            self.create_new_tab();
            self.request_redraw();
            return true;
        }

        let geometry = toolbar_geometry(width);

        if geometry.back.contains(x, y) {
            self.blur_address();
            self.go_back();
        } else if geometry.forward.contains(x, y) {
            self.blur_address();
            self.go_forward();
        } else if geometry.reload.contains(x, y) {
            self.blur_address();
            self.reload_current();
        } else if geometry.address.contains(x, y) {
            self.focus_address();
        } else if geometry.go.contains(x, y) {
            self.submit_address();
        } else {
            self.blur_address();
        }

        self.request_redraw();
        true
    }

    fn restore_touch_video_play_button(&mut self) {
        if let Some((node_index, was_paused)) = self.active_tab.touch_video_play_button.take() {
            if let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) {
                playback.restore_paused_state(was_paused, Instant::now());
            }
        }
    }

    fn send_renderer_touch_pointer_move(&mut self, x: f64, y: f64) {
        let modifiers = self.renderer_input_modifiers();
        self.send_renderer_input(
            move |document_context_id| IpcMessageKind::BrowserPointerMove {
                document_context_id,
                client_x: x,
                client_y: y - TOOLBAR_HEIGHT as f64,
                buttons: 0,
                modifiers,
            },
        );
    }

    fn begin_renderer_touch_drag(&mut self, x: f64, y: f64) {
        self.mouse_buttons &= !1;
        self.restore_touch_video_play_button();
        self.active_tab.renderer_touch_drag_active = true;

        let modifiers = self.renderer_input_modifiers();
        self.send_renderer_input(move |document_context_id| {
            IpcMessageKind::BrowserTouchDragStart {
                document_context_id,
                client_x: x,
                client_y: y - TOOLBAR_HEIGHT as f64,
                modifiers,
            }
        });

        // The child needs this first post-threshold position to update a
        // video timeline preview immediately, before the next touch event.
        self.send_renderer_touch_pointer_move(x, y);
    }

    // Cancel a page/control press while keeping the active touch gesture
    // available for subsequent scrolling movement.
    fn cancel_touch_pointer_press(&mut self, x: f64, y: f64) {
        let had_primary_press = self.mouse_buttons & 1 != 0;
        self.mouse_buttons &= !1;
        self.restore_touch_video_play_button();

        let mouse = mouse_event_data(
            x,
            y - TOOLBAR_HEIGHT as f64,
            0,
            self.mouse_buttons,
            self.modifiers,
        );

        let had_renderer_drag = self.active_tab.renderer_touch_drag_active;

        if self.active_tab.renderer_state.is_enabled() {
            if (had_primary_press || had_renderer_drag)
                && mouse.client_x.is_finite()
                && mouse.client_y.is_finite()
                && mouse.client_y >= 0.0
            {
                let modifiers = self.renderer_input_modifiers();
                self.send_renderer_input(move |document_context_id| {
                    IpcMessageKind::BrowserMouseCancel {
                        document_context_id,
                        client_x: mouse.client_x,
                        client_y: mouse.client_y,
                        buttons: mouse.buttons,
                        modifiers,
                    }
                });
            }
        } else if had_primary_press {
            if let Err(error) = self
                .active_tab
                .input_dispatcher
                .dispatch_cancelled_mouse_press(&mut self.active_tab.session, mouse)
            {
                eprintln!("Could not cancel touch-generated page press: {error}");
            }
        }

        self.active_tab.renderer_touch_drag_active = false;
        self.active_tab.input_dispatcher.cancel_mouse_press();
        self.request_redraw();
    }

    fn cancel_touch_compatibility_press(&mut self, x: f64, y: f64) {
        self.active_tab.dragging_scrollbar = None;

        // A local timeline drag pauses playback while previewing. Discard
        // the preview and restore the original playback state on cancellation.
        if let Some((node_index, was_playing)) = self.active_tab.dragging_video_timeline.take() {
            if let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) {
                playback.scrub_preview_seconds = None;

                if was_playing && playback.is_paused() {
                    playback.toggle_play_pause(Instant::now());
                }
            }
        }

        self.cancel_touch_pointer_press(x, y);
        self.active_tab.touch_input.clear_gesture();
    }

    pub(super) fn handle_mouse_press(&mut self, x: f64, y: f64, mouse: MouseEventData) {
        self.active_tab.input_dispatcher.cancel_mouse_press();

        if self.handle_toolbar_press(x, y) {
            return;
        }

        self.blur_address();

        if let Some(node_index) = self.html_video_control_at_pointer(x, y) {
            self.active_tab.touch_video_play_button = None;

            let from_touch = self.active_tab.touch_input.has_gesture();
            if let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) {
                if from_touch {
                    self.active_tab.touch_video_play_button =
                        Some((node_index, playback.is_paused()));
                }
                playback.toggle_play_pause(Instant::now());
            }
            self.request_redraw();
            return;
        }

        if self.begin_html_video_timeline_drag(x, y) {
            return;
        }

        if self.begin_scrollbar_drag(x, y) {
            return;
        }

        if self.active_tab.renderer_state.is_enabled() {
            if y >= TOOLBAR_HEIGHT as f64 {
                let modifiers = self.renderer_input_modifiers();
                self.send_renderer_input(move |document_context_id| {
                    IpcMessageKind::BrowserMouseButton {
                        document_context_id,
                        client_x: mouse.client_x,
                        client_y: mouse.client_y,
                        button: mouse.button,
                        buttons: mouse.buttons,
                        pressed: true,
                        modifiers,
                    }
                });

                if let Some(window) = self.window.as_ref() {
                    window.set_ime_allowed(true);
                }
            }
            return;
        }

        let Some((layout, styles)) = self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        else {
            return;
        };

        if let Err(error) = self.active_tab.input_dispatcher.mouse_button(
            &mut self.active_tab.session,
            styles,
            layout,
            true,
            mouse,
        ) {
            eprintln!("Could not dispatch page mousedown: {error}");
            return;
        }

        // The dispatcher already performed the DOM focus transition.
        // This updates IME/text-edit state and reveals the focused control.
        if self.active_tab.input_dispatcher.last_mouse_down_allowed {
            self.focus_at_pointer(x, y);
        }
    }

    pub(super) fn handle_mouse_release(&mut self, x: f64, _y: f64, mouse: MouseEventData) {
        if self.active_tab.dragging_video_timeline.is_some() {
            self.finish_html_video_timeline_drag(x);
            self.active_tab.input_dispatcher.cancel_mouse_press();
            return;
        }

        // A scrollbar press/release is not a document click.
        if self.active_tab.dragging_scrollbar.take().is_some() {
            self.active_tab.input_dispatcher.cancel_mouse_press();
            return;
        }

        if self.active_tab.renderer_state.is_enabled() {
            let modifiers = self.renderer_input_modifiers();
            self.send_renderer_input(move |document_context_id| {
                IpcMessageKind::BrowserMouseButton {
                    document_context_id,
                    client_x: mouse.client_x,
                    client_y: mouse.client_y,
                    button: mouse.button,
                    buttons: mouse.buttons,
                    pressed: false,
                    modifiers,
                }
            });
            return;
        }

        let Some((layout, styles)) = self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        else {
            self.active_tab.input_dispatcher.cancel_mouse_press();
            return;
        };

        match self.active_tab.input_dispatcher.mouse_button(
            &mut self.active_tab.session,
            styles,
            layout,
            false,
            mouse,
        ) {
            Ok(Some(destination)) => self.navigate_to(&destination),
            Ok(None) => {}
            Err(error) => eprintln!("Could not complete page mouse click: {error}"),
        }
    }

    pub(super) fn handle_touch_event(&mut self, finger_id: u64, phase: TouchPhase, x: f64, y: f64) {
        match phase {
            TouchPhase::Started => {
                match self.active_tab.touch_input.start(finger_id, x, y) {
                    TouchStartOutcome::Ignored | TouchStartOutcome::Suppressed => return,
                    TouchStartOutcome::CancelPress { cancel_x, cancel_y } => {
                        self.cursor_position = Some((x, y));
                        self.cancel_touch_compatibility_press(cancel_x, cancel_y);
                        return;
                    }
                    TouchStartOutcome::Started => {}
                }

                self.cursor_position = Some((x, y));
                self.mouse_buttons |= 1;

                let mouse = mouse_event_data(
                    x,
                    y - TOOLBAR_HEIGHT as f64,
                    0,
                    self.mouse_buttons,
                    self.modifiers,
                );

                // Reuse the normal press path for hit-testing, scrollbar
                // priority, mousedown dispatch, and focus behavior.
                self.handle_mouse_press(x, y, mouse);
            }

            TouchPhase::Moved => {
                let Some(movement) = self.active_tab.touch_input.move_to(finger_id, x, y) else {
                    return;
                };

                self.cursor_position = Some((x, y));

                if movement.start_y < TOOLBAR_HEIGHT as f64 {
                    return;
                }

                if let Some((node_index, _)) = self.active_tab.dragging_video_timeline {
                    if movement.delta.is_some() {
                        self.update_html_video_timeline_preview(node_index, x);
                        self.request_redraw();
                    }
                    return;
                }

                if let Some((delta_x, delta_y)) = movement.delta {
                    if self.active_tab.dragging_scrollbar.is_some() {
                        self.update_scrollbar_drag(x, y - TOOLBAR_HEIGHT as f64);
                    } else if self.active_tab.renderer_state.is_enabled() {
                        if self.active_tab.renderer_touch_drag_active {
                            self.send_renderer_touch_pointer_move(x, y);
                        } else if self.mouse_buttons & 1 != 0 {
                            self.begin_renderer_touch_drag(x, y);
                        }
                        self.scroll_at_cursor(delta_x as f32, delta_y as f32);
                    } else {
                        // Local rendering cancels the compatibility press
                        // before applying the corresponding page scroll.
                        if self.mouse_buttons & 1 != 0 {
                            self.cancel_touch_pointer_press(x, y);
                        }
                        self.scroll_at_cursor(delta_x as f32, delta_y as f32);
                    }
                }
            }

            TouchPhase::Ended => {
                let gesture = match self.active_tab.touch_input.end(finger_id) {
                    TouchEndOutcome::Ignored | TouchEndOutcome::Suppressed => return,
                    TouchEndOutcome::Completed(gesture) => gesture,
                };

                self.cursor_position = Some((x, y));
                self.mouse_buttons &= !1;

                let mouse = mouse_event_data(
                    x,
                    y - TOOLBAR_HEIGHT as f64,
                    0,
                    self.mouse_buttons,
                    self.modifiers,
                );

                // Keep a video-button toggle for a completed tap. A
                // cancelled gesture restores it before reaching this point.
                self.active_tab.touch_video_play_button = None;

                if self.active_tab.renderer_touch_drag_active {
                    self.send_renderer_input(move |document_context_id| {
                        IpcMessageKind::BrowserTouchDragEnd {
                            document_context_id,
                            client_x: x,
                            client_y: y - TOOLBAR_HEIGHT as f64,
                        }
                    });
                    self.active_tab.renderer_touch_drag_active = false;
                    return;
                }

                if gesture.dragging
                    && self.active_tab.dragging_scrollbar.is_none()
                    && self.active_tab.dragging_video_timeline.is_none()
                {
                    // The original content press was cancelled at threshold.
                } else {
                    // Taps and custom scrollbar/timeline drags use the
                    // normal release handlers.
                    self.handle_mouse_release(x, y, mouse);
                }
            }

            TouchPhase::Cancelled => {
                if let Some((cancel_x, cancel_y)) = self.active_tab.touch_input.cancel(finger_id) {
                    self.cancel_touch_compatibility_press(cancel_x, cancel_y);
                }
            }
        }
    }
}
