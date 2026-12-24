use super::{key_matches_character, next_char_boundary, previous_char_boundary};
use winit::keyboard::{Key, ModifiersState, NamedKey};

impl super::KatzGui {
    pub(super) fn focus_address(&mut self) {
        self.active_tab.input_dispatcher.page_input = None;
        self.active_tab.toolbar.address_focused = true;
        self.active_tab.toolbar.select_all = true;
        self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(true);
        }

        self.request_redraw();
    }

    pub(super) fn blur_address(&mut self) {
        self.active_tab.toolbar.address_focused = false;
        self.active_tab.toolbar.select_all = false;

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(self.active_tab.input_dispatcher.page_input.is_some());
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

        if self.active_tab.toolbar.select_all {
            self.active_tab.toolbar.address.clear();
            self.active_tab.toolbar.cursor = 0;
            self.active_tab.toolbar.select_all = false;
        }

        let cursor = self
            .active_tab
            .toolbar
            .cursor
            .min(self.active_tab.toolbar.address.len());
        self.active_tab
            .toolbar
            .address
            .insert_str(cursor, &filtered);
        self.active_tab.toolbar.cursor = cursor + filtered.len();
        self.request_redraw();
    }

    fn delete_address_before_cursor(&mut self) {
        if self.active_tab.toolbar.select_all {
            self.active_tab.toolbar.address.clear();
            self.active_tab.toolbar.cursor = 0;
            self.active_tab.toolbar.select_all = false;
        } else if self.active_tab.toolbar.cursor > 0 {
            let previous = previous_char_boundary(
                &self.active_tab.toolbar.address,
                self.active_tab.toolbar.cursor,
            );

            self.active_tab
                .toolbar
                .address
                .drain(previous..self.active_tab.toolbar.cursor);
            self.active_tab.toolbar.cursor = previous;
        }

        self.request_redraw();
    }

    fn delete_address_at_cursor(&mut self) {
        if self.active_tab.toolbar.select_all {
            self.active_tab.toolbar.address.clear();
            self.active_tab.toolbar.cursor = 0;
            self.active_tab.toolbar.select_all = false;
        } else {
            let next = next_char_boundary(
                &self.active_tab.toolbar.address,
                self.active_tab.toolbar.cursor,
            );

            if next > self.active_tab.toolbar.cursor {
                self.active_tab
                    .toolbar
                    .address
                    .drain(self.active_tab.toolbar.cursor..next);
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
            self.active_tab.toolbar.select_all = true;
            self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();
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
                if self.active_tab.toolbar.select_all {
                    self.active_tab.toolbar.cursor = 0;
                    self.active_tab.toolbar.select_all = false;
                } else {
                    self.active_tab.toolbar.cursor = previous_char_boundary(
                        &self.active_tab.toolbar.address,
                        self.active_tab.toolbar.cursor,
                    );
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowRight) => {
                if self.active_tab.toolbar.select_all {
                    self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();
                    self.active_tab.toolbar.select_all = false;
                } else {
                    self.active_tab.toolbar.cursor = next_char_boundary(
                        &self.active_tab.toolbar.address,
                        self.active_tab.toolbar.cursor,
                    );
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::Home) => {
                self.active_tab.toolbar.cursor = 0;
                self.active_tab.toolbar.select_all = false;
                self.request_redraw();
            }
            Key::Named(NamedKey::End) => {
                self.active_tab.toolbar.cursor = self.active_tab.toolbar.address.len();
                self.active_tab.toolbar.select_all = false;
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
