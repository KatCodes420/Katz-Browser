use katz_dom::NodeId;
use katz_ipc::IpcMessageKind;

impl super::KatzGui {
    pub(super) fn sync_page_input_focus(&mut self, target: Option<NodeId>) {
        self.active_tab
            .input_dispatcher
            .sync_text_control_focus(&self.active_tab.session, target);

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(
                self.active_tab.toolbar.address_focused
                    || self.active_tab.input_dispatcher.page_input.is_some(),
            );
        }
    }

    pub(super) fn insert_page_input_text(&mut self, text: &str) {
        if self.active_tab.renderer_state.is_enabled() {
            if !text.is_empty() {
                let text = text.to_owned();
                self.send_renderer_input(move |document_context_id| {
                    IpcMessageKind::BrowserTextInput {
                        document_context_id,
                        text,
                    }
                });
            }
            return;
        }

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
            Err(error) => {
                eprintln!("Could not update page text control: {error}");
            }
        }
    }
}
