use std::num::NonZeroU32;

use crate::renderer_host::RendererProcessHost;

use super::{
    LocalVideoPlayback, TOOLBAR_HEIGHT_PX, TOOLBAR_MUTED, TOOLBAR_TEXT, draw_tab_strip,
    draw_toolbar, draw_ui_text, draw_video_frame, measure_ui_text, renderer_compositor,
    scale_pixels_bilinear,
};

impl super::KatzGui {
    pub(super) fn draw_new_tab_frame(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        render_width: u32,
        render_height: u32,
    ) {
        let Some(pixel_count) = (render_width as usize).checked_mul(render_height as usize) else {
            eprintln!("New-tab frame dimensions overflow");
            return;
        };
        let mut composed = vec![0x00101824; pixel_count];

        draw_toolbar(
            &self.ui_font,
            &self.active_tab.toolbar,
            &mut composed,
            render_width,
            render_height,
            false,
            false,
        );
        let tab_items = self.tab_strip_items();
        draw_tab_strip(
            &self.ui_font,
            &tab_items,
            &mut composed,
            render_width,
            render_height,
        );

        let content_top = TOOLBAR_HEIGHT_PX as f32;
        let content_height = render_height.saturating_sub(TOOLBAR_HEIGHT_PX) as f32;
        let center_x = render_width as f32 / 2.0;

        let heading = "New tab";
        let heading_size = 30.0;
        let heading_width = measure_ui_text(&self.ui_font, heading, heading_size);
        draw_ui_text(
            &self.ui_font,
            &mut composed,
            render_width,
            render_height,
            heading,
            (center_x - heading_width / 2.0).max(0.0),
            content_top + content_height * 0.43,
            heading_size,
            render_width as f32,
            TOOLBAR_TEXT,
        );

        let subtitle = "Type a web address above to get started";
        let subtitle_size = 14.0;
        let subtitle_width = measure_ui_text(&self.ui_font, subtitle, subtitle_size);
        draw_ui_text(
            &self.ui_font,
            &mut composed,
            render_width,
            render_height,
            subtitle,
            (center_x - subtitle_width / 2.0).max(0.0),
            content_top + content_height * 0.43 + 34.0,
            subtitle_size,
            render_width as f32,
            TOOLBAR_MUTED,
        );

        let hint = "Ctrl+L focuses the address bar";
        let hint_size = 12.0;
        let hint_width = measure_ui_text(&self.ui_font, hint, hint_size);
        draw_ui_text(
            &self.ui_font,
            &mut composed,
            render_width,
            render_height,
            hint,
            (center_x - hint_width / 2.0).max(0.0),
            content_top + content_height * 0.43 + 60.0,
            hint_size,
            render_width as f32,
            TOOLBAR_MUTED,
        );

        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if let Err(error) = surface.resize(width, height) {
            eprintln!("Could not resize the new-tab surface: {error}");
            return;
        }

        let mut buffer = match surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("Could not acquire the new-tab surface buffer: {error}");
                return;
            }
        };

        if !scale_pixels_bilinear(
            &composed,
            render_width,
            render_height,
            &mut buffer,
            width.get(),
            height.get(),
        ) {
            eprintln!("Could not scale the new-tab frame to the window");
            return;
        }

        if let Err(error) = buffer.present() {
            eprintln!("Could not present the new-tab frame: {error}");
        }
    }

    pub(super) fn draw_renderer_process_frame(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        render_width: u32,
        render_height: u32,
    ) {
        let Some(frame) = self
            .active_tab
            .renderer_state
            .process()
            .and_then(RendererProcessHost::latest_frame)
        else {
            return;
        };

        let mut composed = match renderer_compositor::compose_isolated_page_pixels(
            &frame.pixels,
            frame.width,
            frame.height,
            render_width,
            render_height,
        ) {
            Ok(pixels) => pixels,
            Err(renderer_compositor::RendererPageCompositionError::FrameDimensionsOverflow) => {
                eprintln!("Isolated renderer frame dimensions overflow");
                return;
            }
            Err(renderer_compositor::RendererPageCompositionError::PageDimensionsOverflow) => {
                eprintln!("Isolated renderer page dimensions overflow");
                return;
            }
            Err(renderer_compositor::RendererPageCompositionError::PageScalingFailed) => {
                eprintln!("Could not scale the isolated renderer frame");
                return;
            }
        };

        // Local video decoding and audio remain in the trusted GUI process.
        // Composite the current frame over the isolated page without touching
        // the browser toolbar.
        if let Some(frame) = self
            .active_tab
            .video
            .as_ref()
            .and_then(LocalVideoPlayback::frame)
        {
            if !draw_video_frame(
                frame,
                &mut composed,
                render_width,
                render_height,
                TOOLBAR_HEIGHT_PX,
            ) {
                eprintln!("Could not composite the local video frame.");
            }
        }

        draw_toolbar(
            &self.ui_font,
            &self.active_tab.toolbar,
            &mut composed,
            render_width,
            render_height,
            self.active_tab.history_index > 0,
            self.active_tab.history_index + 1 < self.active_tab.history.len(),
        );
        let tab_items = self.tab_strip_items();
        draw_tab_strip(
            &self.ui_font,
            &tab_items,
            &mut composed,
            render_width,
            render_height,
        );

        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if let Err(error) = surface.resize(width, height) {
            eprintln!("Could not resize the window surface: {error}");
            return;
        }

        let mut buffer = match surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("Could not acquire the window buffer: {error}");
                return;
            }
        };

        if !scale_pixels_bilinear(
            &composed,
            render_width,
            render_height,
            &mut buffer,
            width.get(),
            height.get(),
        ) {
            eprintln!("Could not scale the isolated renderer frame to the window");
            return;
        }

        if let Err(error) = buffer.present() {
            eprintln!("Could not present the isolated renderer frame: {error}");
        }
    }

    pub(super) fn draw_renderer_failure_frame(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        render_width: u32,
        render_height: u32,
    ) {
        let Some(mut composed) = renderer_compositor::compose_renderer_failure_pixels(
            &self.ui_font,
            &self.active_tab.toolbar,
            render_width,
            render_height,
            self.active_tab.history_index > 0,
            self.active_tab.history_index + 1 < self.active_tab.history.len(),
        ) else {
            eprintln!("Renderer failure frame dimensions overflow");
            return;
        };

        let tab_items = self.tab_strip_items();
        draw_tab_strip(
            &self.ui_font,
            &tab_items,
            &mut composed,
            render_width,
            render_height,
        );

        let Some(surface) = self.surface.as_mut() else {
            return;
        };

        if let Err(error) = surface.resize(width, height) {
            eprintln!("Could not resize the renderer failure surface: {error}");
            return;
        }

        let mut buffer = match surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("Could not acquire the renderer failure surface buffer: {error}");
                return;
            }
        };

        if !scale_pixels_bilinear(
            &composed,
            render_width,
            render_height,
            &mut buffer,
            width.get(),
            height.get(),
        ) {
            eprintln!("Could not scale the renderer failure page");
            return;
        }

        if let Err(error) = buffer.present() {
            eprintln!("Could not present the renderer failure page: {error}");
        }
    }
}
