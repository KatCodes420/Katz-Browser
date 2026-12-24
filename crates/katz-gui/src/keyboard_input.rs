use katz_browser::KeyboardEventData;
use katz_ipc::{BrowserInputModifiers, IpcMessageKind};
use katz_layout::Rect;
use winit::keyboard::{Key, ModifiersState, NamedKey};

use super::host_input::{focused_element, page_text_control_value};
use super::key_matches_character;
use super::toolbar::TOOLBAR_HEIGHT;

impl super::KatzGui {
    pub(super) fn handle_browser_shortcut(
        &mut self,
        key: &Key,
        modifiers: ModifiersState,
        repeat: bool,
    ) -> bool {
        if repeat && self.is_browser_shortcut(key, modifiers) {
            return true;
        }

        if modifiers.control_key() {
            if key_matches_character(key, "t") {
                self.create_new_tab();
                return true;
            }

            if key_matches_character(key, "w") {
                self.close_active_tab();
                return true;
            }

            if matches!(key, Key::Named(NamedKey::Tab)) {
                self.cycle_tabs(modifiers.shift_key());
                return true;
            }

            if let Key::Character(character) = key {
                if let Some(digit) = character
                    .as_str()
                    .chars()
                    .next()
                    .filter(|digit| ('1'..='9').contains(digit))
                {
                    if character.as_str().len() == 1 {
                        let index = if digit == '9' {
                            self.tabs.len().saturating_sub(1)
                        } else {
                            digit.to_digit(10).unwrap_or(1) as usize - 1
                        };

                        self.activate_tab_at_index(index);
                        return true;
                    }
                }
            }
        }

        if modifiers.control_key() && key_matches_character(key, "l") {
            self.focus_address();
            return true;
        }

        if modifiers.control_key() && key_matches_character(key, "r") {
            self.reload_current();
            return true;
        }

        if modifiers.alt_key() {
            match key {
                Key::Named(NamedKey::ArrowLeft) => {
                    self.go_back();
                    return true;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.go_forward();
                    return true;
                }
                _ => {}
            }
        }

        false
    }

    pub(super) fn is_browser_shortcut(&self, key: &Key, modifiers: ModifiersState) -> bool {
        if modifiers.control_key() {
            if key_matches_character(key, "t")
                || key_matches_character(key, "w")
                || key_matches_character(key, "l")
                || key_matches_character(key, "r")
                || matches!(key, Key::Named(NamedKey::Tab))
            {
                return true;
            }

            if matches!(key, Key::Character(character)
                if character.as_str().len() == 1
                    && character.as_str().chars().next().is_some_and(|digit| ('1'..='9').contains(&digit)))
            {
                return true;
            }
        }

        modifiers.alt_key() && matches!(key, Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight))
    }

    pub(super) fn handle_key(
        &mut self,
        _key: &Key,
        keyboard: KeyboardEventData,
        _shift: bool,
        text: Option<&str>,
    ) {
        if self.active_tab.renderer_state.is_enabled() {
            let modifiers = BrowserInputModifiers {
                shift_key: keyboard.shift_key,
                ctrl_key: keyboard.ctrl_key,
                alt_key: keyboard.alt_key,
                meta_key: keyboard.meta_key,
            };
            let allow_ime = keyboard.key == "Tab";
            let key = keyboard.key;
            let code = keyboard.code;
            let repeat = keyboard.repeat;
            let text = text.map(str::to_owned);

            self.send_renderer_input(move |document_context_id| {
                IpcMessageKind::BrowserKeyboardEvent {
                    document_context_id,
                    key,
                    code,
                    pressed: true,
                    repeat,
                    modifiers,
                    text,
                }
            });

            if allow_ime {
                if let Some(window) = self.window.as_ref() {
                    window.set_ime_allowed(true);
                }
            }
            return;
        }

        let was_text_control_focused =
            focused_element(&self.active_tab.session).is_some_and(|target| {
                page_text_control_value(&self.active_tab.session, target).is_some()
            });
        let key_name = keyboard.key.clone();
        let can_insert_text = !keyboard.ctrl_key && !keyboard.alt_key && !keyboard.meta_key;

        let pointer = match self.cursor_position {
            Some((x, y)) if x.is_finite() && y.is_finite() => (x, y - TOOLBAR_HEIGHT as f64),
            _ => (0.0, -1.0),
        };

        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: self.viewport_width(),
            height: self.viewport_height(),
        };

        let result = match self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        {
            Some((layout, styles)) => self.active_tab.input_dispatcher.keyboard_event_with_layout(
                &mut self.active_tab.session,
                layout,
                styles,
                viewport,
                pointer.0,
                pointer.1,
                true,
                keyboard,
            ),
            None => self.active_tab.input_dispatcher.keyboard_event(
                &mut self.active_tab.session,
                true,
                keyboard,
            ),
        };

        match result {
            Ok(Some(destination)) => self.navigate_to(&destination),
            Ok(None) => {}
            Err(error) => eprintln!("Could not dispatch page keydown: {error}"),
        }

        self.request_redraw();

        if key_name == "Tab" {
            if let Some(window) = self.window.as_ref() {
                window.set_ime_allowed(
                    self.active_tab.toolbar.address_focused
                        || self.active_tab.input_dispatcher.page_input.is_some(),
                );
            }
        }

        // Preserve the existing Winit text fallback; committed IME text is
        // handled separately by WindowEvent::Ime.
        if was_text_control_focused
            && can_insert_text
            && !matches!(
                key_name.as_str(),
                "Enter" | "Backspace" | "Delete" | "ArrowLeft" | "ArrowRight" | "Home" | "End"
            )
        {
            if let Some(text) = text {
                match self
                    .active_tab
                    .input_dispatcher
                    .text_input(&mut self.active_tab.session, text)
                {
                    Ok(true) => {
                        self.relayout();
                        self.request_redraw();
                    }
                    Ok(false) => {}
                    Err(error) => eprintln!("Could not insert page text: {error}"),
                }
            }
        }
    }

    pub(super) fn handle_key_release(&mut self, _key: &Key, keyboard: KeyboardEventData) {
        if self.active_tab.renderer_state.is_enabled() {
            let modifiers = BrowserInputModifiers {
                shift_key: keyboard.shift_key,
                ctrl_key: keyboard.ctrl_key,
                alt_key: keyboard.alt_key,
                meta_key: keyboard.meta_key,
            };
            let key = keyboard.key;
            let code = keyboard.code;
            let repeat = keyboard.repeat;

            self.send_renderer_input(move |document_context_id| {
                IpcMessageKind::BrowserKeyboardEvent {
                    document_context_id,
                    key,
                    code,
                    pressed: false,
                    repeat,
                    modifiers,
                    text: None,
                }
            });
            return;
        }

        let pointer = match self.cursor_position {
            Some((x, y)) if x.is_finite() && y.is_finite() => (x, y - TOOLBAR_HEIGHT as f64),
            _ => (0.0, -1.0),
        };

        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: self.viewport_width(),
            height: self.viewport_height(),
        };

        let result = match self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        {
            Some((layout, styles)) => self.active_tab.input_dispatcher.keyboard_event_with_layout(
                &mut self.active_tab.session,
                layout,
                styles,
                viewport,
                pointer.0,
                pointer.1,
                false,
                keyboard,
            ),
            None => self.active_tab.input_dispatcher.keyboard_event(
                &mut self.active_tab.session,
                false,
                keyboard,
            ),
        };

        match result {
            Ok(Some(destination)) => self.navigate_to(&destination),
            Ok(None) => {}
            Err(error) => eprintln!("Could not dispatch page keyup: {error}"),
        }

        self.request_redraw();
    }
}
