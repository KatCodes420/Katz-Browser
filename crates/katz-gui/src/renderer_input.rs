use super::*;
use katz_browser::MouseEventData;

/// Dispatches page pointer input inside the renderer-owned document.
///
/// DOM node identifiers remain private to this dispatcher and its browser
/// session; callers exchange coordinates and input data instead.
#[derive(Default)]
pub struct RendererInputDispatcher {
    pub(super) mouse_down_target: Option<NodeId>,
    pub(super) last_mouse_down_allowed: bool,
    pub(super) pending_keyboard_activations:
        HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
    pub(super) scroll_offsets: HashMap<usize, ScrollOffset>,
    pub(super) page_scroll_y: f32,
    pub(super) page_input: Option<PageInputEdit>,
}

fn keyboard_default_action_for_name(key: &str, shift: bool) -> Option<KeyboardDefaultAction> {
    match key {
        "Tab" => Some(KeyboardDefaultAction::FocusNext { backwards: shift }),
        "ArrowLeft" => Some(KeyboardDefaultAction::ScrollBy { x: -48.0, y: 0.0 }),
        "ArrowRight" => Some(KeyboardDefaultAction::ScrollBy { x: 48.0, y: 0.0 }),
        "ArrowDown" => Some(KeyboardDefaultAction::ScrollBy { x: 0.0, y: 48.0 }),
        "ArrowUp" => Some(KeyboardDefaultAction::ScrollBy { x: 0.0, y: -48.0 }),
        "PageDown" => Some(KeyboardDefaultAction::PageScroll { direction: 1.0 }),
        "PageUp" => Some(KeyboardDefaultAction::PageScroll { direction: -1.0 }),
        "Home" => Some(KeyboardDefaultAction::ScrollToVerticalEdge { to_end: false }),
        "End" => Some(KeyboardDefaultAction::ScrollToVerticalEdge { to_end: true }),
        _ => None,
    }
}

impl RendererInputDispatcher {
    pub fn pointer_move(
        &mut self,
        session: &mut KatzBrowserSession,
        styles: &ComputedStyles,
        layout: &LayoutTree,
        mouse: MouseEventData,
    ) -> Result<(), String> {
        if mouse.client_y < 0.0 {
            return Ok(());
        }

        let target = session.runtime().and_then(|runtime| {
            let document = runtime.document();
            event_target_at_point(
                &document,
                styles,
                layout,
                &self.scroll_offsets,
                self.page_scroll_y,
                mouse.client_x,
                mouse.client_y,
            )
        });

        if let Some(target) = target {
            dispatch_host_mouse_event_with_data(session, target, "mousemove", mouse)?;
        }

        Ok(())
    }

    /// Processes a mouse button transition. On release, returns a link
    /// destination only when the completed click activates an eligible link.
    /// Processes a mouse button transition. On release, returns a link
    /// destination only when the completed click activates an eligible link.
    pub fn mouse_button(
        &mut self,
        session: &mut KatzBrowserSession,
        styles: &ComputedStyles,
        layout: &LayoutTree,
        pressed: bool,
        mouse: MouseEventData,
    ) -> Result<Option<String>, String> {
        let target = if mouse.client_y >= 0.0 {
            session.runtime().and_then(|runtime| {
                let document = runtime.document();
                event_target_at_point(
                    &document,
                    styles,
                    layout,
                    &self.scroll_offsets,
                    self.page_scroll_y,
                    mouse.client_x,
                    mouse.client_y,
                )
            })
        } else {
            None
        };

        if pressed {
            if mouse.button == 0 {
                self.mouse_down_target = target;
                self.last_mouse_down_allowed = false;
            }

            if let Some(target) = target {
                let not_canceled =
                    dispatch_host_mouse_event_with_data(session, target, "mousedown", mouse)?;

                if mouse.button == 0 {
                    self.last_mouse_down_allowed = not_canceled;
                }

                // Only primary-button presses change page focus.
                if mouse.button == 0 && not_canceled {
                    let focus_target = session.runtime().and_then(|runtime| {
                        let document = runtime.document();
                        focus_target_at_point(
                            &document,
                            styles,
                            layout,
                            &self.scroll_offsets,
                            self.page_scroll_y,
                            mouse.client_x,
                            mouse.client_y,
                        )
                    });

                    if let Some(focus_target) = focus_target {
                        if let Some(runtime) = session.runtime_mut() {
                            runtime
                                .focus_element(focus_target)
                                .map_err(|error| format!("{error:?}"))?;
                        }
                    }
                }
            } else if mouse.button == 0 {
                self.mouse_down_target = None;
            }

            return Ok(None);
        }

        let pressed_target = if mouse.button == 0 {
            self.mouse_down_target.take()
        } else {
            None
        };

        let Some(released_target) = target else {
            return Ok(None);
        };

        if mouse.button == 0 {
            if let Some(pressed_target) = pressed_target {
                return complete_mouse_click_with_data(
                    session,
                    pressed_target,
                    released_target,
                    mouse,
                    mouse,
                );
            }
        }

        dispatch_host_mouse_event_with_data(session, released_target, "mouseup", mouse)?;
        Ok(None)
    }

    /// Dispatch keyboard transitions without applying layout-dependent defaults.
    /// This form remains useful to unit tests and non-window renderer callers.
    pub fn keyboard_event(
        &mut self,
        session: &mut KatzBrowserSession,
        pressed: bool,
        keyboard: KeyboardEventData,
    ) -> Result<Option<String>, String> {
        self.keyboard_event_inner(session, pressed, keyboard, None)
    }

    /// Dispatch page keyboard input and apply browser defaults using renderer
    /// layout and viewport state. Pointer coordinates exclude the toolbar.
    // Keep the established public input API stable for renderer callers.
    #[allow(clippy::too_many_arguments)]
    pub fn keyboard_event_with_layout(
        &mut self,
        session: &mut KatzBrowserSession,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        viewport: Rect,
        pointer_x: f64,
        pointer_y: f64,
        pressed: bool,
        keyboard: KeyboardEventData,
    ) -> Result<Option<String>, String> {
        self.keyboard_event_inner(
            session,
            pressed,
            keyboard,
            Some((layout, styles, viewport, pointer_x, pointer_y)),
        )
    }

    fn keyboard_event_inner(
        &mut self,
        session: &mut KatzBrowserSession,
        pressed: bool,
        keyboard: KeyboardEventData,
        layout_context: Option<(&LayoutTree, &ComputedStyles, Rect, f64, f64)>,
    ) -> Result<Option<String>, String> {
        let focused = focused_element(session);
        let text_control_focused =
            focused.and_then(|target| page_text_control_value(session, target).map(|_| target));

        if pressed {
            if let Some(target) = text_control_focused {
                if self.page_input.is_none_or(|edit| edit.node_id != target) {
                    self.sync_text_control_focus(session, Some(target));
                }

                let key = keyboard.key.clone();
                let control_or_meta = keyboard.ctrl_key || keyboard.meta_key;
                let shift = keyboard.shift_key;
                let allowed =
                    dispatch_keyboard_event_for_current_target(session, "keydown", keyboard)?;

                if !allowed {
                    return Ok(None);
                }

                // Tab moves focus even when a text control currently owns it.
                if key == "Tab" {
                    if let Some((layout, styles, viewport, x, y)) = layout_context {
                        self.apply_keyboard_default_action(
                            session,
                            KeyboardDefaultAction::FocusNext { backwards: shift },
                            layout,
                            styles,
                            viewport,
                            x,
                            y,
                        )?;
                    }
                    return Ok(None);
                }

                self.edit_page_input_key(session, &key, control_or_meta)?;
                return Ok(None);
            }

            self.page_input = None;

            let activation_key = match keyboard.key.as_str() {
                "Enter" => Some(KeyboardActivationKey::Enter),
                " " | "Space" => Some(KeyboardActivationKey::Space),
                _ => None,
            };

            if let Some(activation_key) = activation_key {
                return dispatch_keyboard_activation_key_down_with_data(
                    session,
                    activation_key,
                    &mut self.pending_keyboard_activations,
                    keyboard,
                );
            }

            let key = keyboard.key.clone();
            let shift = keyboard.shift_key;
            let allowed = dispatch_keyboard_event_for_current_target(session, "keydown", keyboard)?;

            if allowed {
                if let Some((layout, styles, viewport, x, y)) = layout_context {
                    if let Some(action) = keyboard_default_action_for_name(&key, shift) {
                        self.apply_keyboard_default_action(
                            session, action, layout, styles, viewport, x, y,
                        )?;
                    }
                }
            }

            return Ok(None);
        }

        if let Some(target) = text_control_focused {
            if self.page_input.is_none_or(|edit| edit.node_id != target) {
                self.sync_text_control_focus(session, Some(target));
            }

            dispatch_keyboard_event_for_current_target(session, "keyup", keyboard)?;
            return Ok(None);
        }

        self.page_input = None;

        let activation_key = match keyboard.key.as_str() {
            "Enter" => Some(KeyboardActivationKey::Enter),
            " " | "Space" => Some(KeyboardActivationKey::Space),
            _ => None,
        };

        if let Some(activation_key) = activation_key {
            if self
                .pending_keyboard_activations
                .contains_key(&activation_key)
            {
                return dispatch_keyboard_activation_key_up_with_data(
                    session,
                    activation_key,
                    &mut self.pending_keyboard_activations,
                    keyboard,
                );
            }
        }

        dispatch_keyboard_event_for_current_target(session, "keyup", keyboard)?;
        Ok(None)
    }

    // The default action consumes independent layout and pointer context.
    #[allow(clippy::too_many_arguments)]
    fn apply_keyboard_default_action(
        &mut self,
        session: &mut KatzBrowserSession,
        action: KeyboardDefaultAction,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        viewport: Rect,
        pointer_x: f64,
        pointer_y: f64,
    ) -> Result<(), String> {
        match action {
            KeyboardDefaultAction::FocusNext { backwards } => {
                let _ = focus_next_element(
                    session,
                    styles,
                    layout,
                    backwards,
                    &mut self.page_scroll_y,
                    &mut self.scroll_offsets,
                    viewport,
                )?;

                self.sync_text_control_focus(session, focused_element(session));
            }
            KeyboardDefaultAction::ScrollBy { x, y } => {
                self.scroll_wheel(layout, styles, viewport.height, pointer_x, pointer_y, x, y);
            }
            KeyboardDefaultAction::PageScroll { direction } => {
                let candidates = scroll_candidates_at_cursor(
                    layout,
                    styles,
                    &self.scroll_offsets,
                    self.page_scroll_y,
                    pointer_x,
                    pointer_y,
                );
                let step = keyboard_page_step(&candidates, viewport.height);

                self.scroll_wheel(
                    layout,
                    styles,
                    viewport.height,
                    pointer_x,
                    pointer_y,
                    0.0,
                    step * direction,
                );
            }
            KeyboardDefaultAction::ScrollToVerticalEdge { to_end } => {
                let candidates = scroll_candidates_at_cursor(
                    layout,
                    styles,
                    &self.scroll_offsets,
                    self.page_scroll_y,
                    pointer_x,
                    pointer_y,
                );

                if set_nested_scroll_edge(&mut self.scroll_offsets, candidates, to_end).is_none() {
                    let max_scroll = (layout.document_height - viewport.height).max(0.0);
                    self.page_scroll_y = if to_end { max_scroll } else { 0.0 };
                }
            }
        }

        Ok(())
    }

    /// Synchronize editable state with the currently focused text control.
    pub fn sync_text_control_focus(
        &mut self,
        session: &KatzBrowserSession,
        target: Option<NodeId>,
    ) {
        self.page_input = target.and_then(|node_id| {
            page_text_control_value(session, node_id).map(|(value, _)| PageInputEdit {
                node_id,
                cursor: value.len(),
                selection: None,
            })
        });
    }

    fn apply_text_control_value(
        session: &mut KatzBrowserSession,
        node_id: NodeId,
        is_textarea: bool,
        value: &str,
    ) -> Result<(), String> {
        let runtime = session
            .runtime_mut()
            .ok_or_else(|| "No active document runtime".to_owned())?;

        {
            let mut document = runtime.document_mut();

            if is_textarea {
                let children = document
                    .get(node_id)
                    .ok_or_else(|| "Textarea no longer exists".to_owned())?
                    .children()
                    .to_vec();

                for child in children {
                    document
                        .remove_child(node_id, child)
                        .map_err(|error| format!("{error:?}"))?;
                }

                if !value.is_empty() {
                    let text_node = document.create_text(value.to_owned());
                    document
                        .insert_node_before(node_id, text_node, None)
                        .map_err(|error| format!("{error:?}"))?;
                }
            } else {
                document
                    .set_attribute(node_id, "value", value.to_owned())
                    .map_err(|error| format!("{error:?}"))?;
            }
        }

        runtime
            .dispatch_event(node_id, "input", true, false)
            .map_err(|error| format!("{error:?}"))?;

        Ok(())
    }

    /// Insert committed text at the active text control's cursor or selection.
    pub fn text_input(
        &mut self,
        session: &mut KatzBrowserSession,
        text: &str,
    ) -> Result<bool, String> {
        let Some(mut edit) = self.page_input else {
            return Ok(false);
        };

        let Some((mut value, is_textarea)) = page_text_control_value(session, edit.node_id) else {
            let target = focused_element(session);
            self.sync_text_control_focus(session, target);
            return Ok(false);
        };

        let filtered = text
            .chars()
            .filter(|character| !character.is_control() || (is_textarea && *character == '\n'))
            .collect::<String>();

        if filtered.is_empty() {
            return Ok(false);
        }

        let (start, end) = edit.selection.unwrap_or((edit.cursor, edit.cursor));
        let start = start.min(value.len());
        let end = end.min(value.len()).max(start);

        if !value.is_char_boundary(start) || !value.is_char_boundary(end) {
            edit.cursor = value.len();
            edit.selection = None;
            self.page_input = Some(edit);
            return Ok(false);
        }

        value.replace_range(start..end, &filtered);
        edit.cursor = start + filtered.len();
        edit.selection = None;
        self.page_input = Some(edit);

        Self::apply_text_control_value(session, edit.node_id, is_textarea, &value)?;
        Ok(true)
    }

    /// Apply basic editing keys to the focused text control.
    pub fn edit_page_input_key(
        &mut self,
        session: &mut KatzBrowserSession,
        key: &str,
        control_or_meta: bool,
    ) -> Result<bool, String> {
        let Some(mut edit) = self.page_input else {
            return Ok(false);
        };

        let Some((mut value, is_textarea)) = page_text_control_value(session, edit.node_id) else {
            return Ok(false);
        };

        edit.cursor = edit.cursor.min(value.len());
        while !value.is_char_boundary(edit.cursor) {
            edit.cursor -= 1;
        }

        if control_or_meta && key.eq_ignore_ascii_case("a") {
            edit.cursor = value.len();
            edit.selection = Some((0, value.len()));
            self.page_input = Some(edit);
            return Ok(true);
        }

        if key == "Enter" && is_textarea {
            return self.text_input(session, "\n");
        }

        match key {
            "Backspace" | "Delete" => {
                let (mut start, mut end) = edit.selection.unwrap_or((edit.cursor, edit.cursor));

                if start == end {
                    if key == "Backspace" {
                        start = previous_char_boundary(&value, start);
                    } else {
                        end = next_char_boundary(&value, end);
                    }
                }

                if start != end {
                    value.replace_range(start..end, "");
                    edit.cursor = start;
                    edit.selection = None;
                    self.page_input = Some(edit);
                    Self::apply_text_control_value(session, edit.node_id, is_textarea, &value)?;
                } else {
                    self.page_input = Some(edit);
                }

                Ok(true)
            }
            "ArrowLeft" => {
                edit.cursor = if let Some((start, end)) = edit.selection {
                    start.min(end)
                } else {
                    previous_char_boundary(&value, edit.cursor)
                };
                edit.selection = None;
                self.page_input = Some(edit);
                Ok(true)
            }
            "ArrowRight" => {
                edit.cursor = if let Some((start, end)) = edit.selection {
                    start.max(end)
                } else {
                    next_char_boundary(&value, edit.cursor)
                };
                edit.selection = None;
                self.page_input = Some(edit);
                Ok(true)
            }
            "Home" => {
                edit.cursor = 0;
                edit.selection = None;
                self.page_input = Some(edit);
                Ok(true)
            }
            "End" => {
                edit.cursor = value.len();
                edit.selection = None;
                self.page_input = Some(edit);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Apply wheel deltas to nested scroll containers, then to the document.
    /// Coordinates are CSS pixels relative to the document viewport.
    // Keep the established public wheel-input API stable for callers.
    #[allow(clippy::too_many_arguments)]
    pub fn scroll_wheel(
        &mut self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        viewport_height: f32,
        client_x: f64,
        client_y: f64,
        amount_x: f32,
        amount_y: f32,
    ) -> bool {
        if (!amount_x.is_finite() || amount_x == 0.0) && (!amount_y.is_finite() || amount_y == 0.0)
        {
            return false;
        }

        let candidates = scroll_candidates_at_cursor(
            layout,
            styles,
            &self.scroll_offsets,
            self.page_scroll_y,
            client_x,
            client_y,
        );

        let remainder =
            consume_nested_scroll_deltas(&mut self.scroll_offsets, candidates, amount_x, amount_y);

        let max_page_scroll = if layout.document_height.is_finite() && viewport_height.is_finite() {
            (layout.document_height - viewport_height.max(0.0)).max(0.0)
        } else {
            0.0
        };

        let current_page_scroll = if self.page_scroll_y.is_finite() {
            self.page_scroll_y.clamp(0.0, max_page_scroll)
        } else {
            0.0
        };

        let next_page_scroll = (current_page_scroll + remainder.y).clamp(0.0, max_page_scroll);
        let applied_page_scroll = next_page_scroll - current_page_scroll;
        let mut changed = remainder.changed;

        if applied_page_scroll.abs() > 0.001 {
            self.page_scroll_y = next_page_scroll;
            changed = true;
        } else if !self.page_scroll_y.is_finite() {
            self.page_scroll_y = current_page_scroll;
        }

        changed
    }

    pub fn page_scroll_y(&self) -> f32 {
        self.page_scroll_y
    }

    pub fn scroll_offsets(&self) -> &HashMap<usize, ScrollOffset> {
        &self.scroll_offsets
    }

    /// Dispatch a cancelled primary-button release without synthesizing a click.
    pub fn dispatch_cancelled_mouse_press(
        &mut self,
        session: &mut KatzBrowserSession,
        mouse: MouseEventData,
    ) -> Result<(), String> {
        let pressed_target = self.mouse_down_target.take();
        self.last_mouse_down_allowed = false;

        if let Some(target) = pressed_target {
            let target_is_connected = session
                .runtime()
                .is_some_and(|runtime| runtime.document().is_connected(target));

            if target_is_connected {
                dispatch_host_mouse_event_with_data(session, target, "mouseup", mouse)?;
            }
        }

        Ok(())
    }

    pub fn cancel_mouse_press(&mut self) {
        self.mouse_down_target = None;
        self.last_mouse_down_allowed = false;
    }
}

#[cfg(test)]
mod tests;
