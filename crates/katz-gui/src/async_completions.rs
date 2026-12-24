pub(super) struct AsyncCompletionEffects {
    pub(super) image_reflowed: bool,
    pub(super) timer_executed: bool,
    pub(super) needs_relayout: bool,
}

impl super::KatzGui {
    pub(super) fn process_async_completions(&mut self) -> AsyncCompletionEffects {
        let script_report = self.active_tab.session.process_async_script_completions();
        let timer_report = self.active_tab.session.process_due_timers();
        for error in &timer_report.errors {
            eprintln!("JavaScript timer callback failed: {error:?}");
        }
        let dynamic_report = self.active_tab.session.take_dynamic_script_report();

        let _font_report = self.active_tab.session.process_async_font_completions();
        let image_report = self.active_tab.session.process_async_image_completions();

        self.handle_async_media_completions();

        let timer_executed = timer_report.executed > 0;
        let needs_relayout =
            script_report.executed > 0 || dynamic_report.executed > 0 || timer_executed;

        AsyncCompletionEffects {
            image_reflowed: image_report.reflowed,
            timer_executed,
            needs_relayout,
        }
    }
}

impl super::KatzGui {
    pub(super) fn apply_page_updates(
        &mut self,
        completion_effects: AsyncCompletionEffects,
        video_changed: bool,
        renderer_frame_changed: bool,
    ) {
        let mut page_changed =
            completion_effects.image_reflowed || video_changed || completion_effects.timer_executed;

        if let Some(reflowed) = self.active_tab.session.take_reflowed_layout() {
            self.active_tab.layout = Some(reflowed.layout);
            self.active_tab.styles = Some(reflowed.styles);
            self.clamp_scroll();
            self.clamp_nested_scroll();
            page_changed = true;
        }

        if completion_effects.needs_relayout {
            self.relayout();
            page_changed = true;
        }

        if page_changed || renderer_frame_changed {
            self.request_redraw();
        }
    }
}
