use super::{key_matches_character, next_char_boundary, previous_char_boundary};
use winit::keyboard::{Key, ModifiersState, NamedKey};

impl super::KatzGui {
    pub(super) fn focus_address(&mut self) {
        self.input_dispatcher.page_input = None;
        self.toolbar.address_focused = true;
        self.toolbar.select_all = true;
        self.toolbar.cursor = self.toolbar.address.len();

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(true);
        }

        self.request_redraw();
    }

    pub(super) fn blur_address(&mut self) {
        self.toolbar.address_focused = false;
        self.toolbar.select_all = false;

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(self.input_dispatcher.page_input.is_some());
        }

        self.request_redraw();
    }

    pub(super) fn insert_address_text(&mut self, text: &str) {
        let filtered = text
            .chars()
            .filter(|character| !character.is_control())
            .collect::<String>();

        if filtered.is_empty() {
            return;
        }

        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        }

        let cursor = self.toolbar.cursor.min(self.toolbar.address.len());
        self.toolbar.address.insert_str(cursor, &filtered);
        self.toolbar.cursor = cursor + filtered.len();
        self.request_redraw();
    }

    fn delete_address_before_cursor(&mut self) {
        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        } else if self.toolbar.cursor > 0 {
            let previous = previous_char_boundary(&self.toolbar.address, self.toolbar.cursor);

            self.toolbar.address.drain(previous..self.toolbar.cursor);
            self.toolbar.cursor = previous;
        }

        self.request_redraw();
    }

    fn delete_address_at_cursor(&mut self) {
        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        } else {
            let next = next_char_boundary(&self.toolbar.address, self.toolbar.cursor);

            if next > self.toolbar.cursor {
                self.toolbar.address.drain(self.toolbar.cursor..next);
            }
        }

        self.request_redraw();
    }

    pub(super) fn handle_address_key(
        &mut self,
        key: &Key,
        text: Option<&str>,
        modifiers: ModifiersState,
    ) {
        if modifiers.control_key()
            && (key_matches_character(key, "a") || key_matches_character(key, "l"))
        {
            self.toolbar.select_all = true;
            self.toolbar.cursor = self.toolbar.address.len();
            self.request_redraw();
            return;
        }

        match key {
            Key::Named(NamedKey::Enter) => self.submit_address(),
            Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Tab) => {
                self.blur_address();
            }
            Key::Named(NamedKey::Backspace) => {
                self.delete_address_before_cursor();
            }
            Key::Named(NamedKey::Delete) => {
                self.delete_address_at_cursor();
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if self.toolbar.select_all {
                    self.toolbar.cursor = 0;
                    self.toolbar.select_all = false;
                } else {
                    self.toolbar.cursor =
                        previous_char_boundary(&self.toolbar.address, self.toolbar.cursor);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowRight) => {
                if self.toolbar.select_all {
                    self.toolbar.cursor = self.toolbar.address.len();
                    self.toolbar.select_all = false;
                } else {
                    self.toolbar.cursor =
                        next_char_boundary(&self.toolbar.address, self.toolbar.cursor);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::Home) => {
                self.toolbar.cursor = 0;
                self.toolbar.select_all = false;
                self.request_redraw();
            }
            Key::Named(NamedKey::End) => {
                self.toolbar.cursor = self.toolbar.address.len();
                self.toolbar.select_all = false;
                self.request_redraw();
            }
            _ => {
                if !modifiers.control_key() && !modifiers.super_key() {
                    if let Some(text) = text {
                        self.insert_address_text(text);
                    }
                }
            }
        }
    }
}
