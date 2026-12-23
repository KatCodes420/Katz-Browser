use std::num::NonZeroU32;

use crate::renderer_host::RendererProcessHost;

use super::{
    LocalVideoPlayback, TOOLBAR_HEIGHT_PX, draw_toolbar, draw_video_frame, renderer_compositor,
    scale_pixels_bilinear,
};

impl super::KatzGui {
    pub(super) fn draw_renderer_process_frame(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        render_width: u32,
        render_height: u32,
    ) {
        let Some(frame) = self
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
        if let Some(frame) = self.video.as_ref().and_then(LocalVideoPlayback::frame) {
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
            &self.toolbar,
            &mut composed,
            render_width,
            render_height,
            self.history_index > 0,
            self.history_index + 1 < self.history.len(),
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
        let Some(composed) = renderer_compositor::compose_renderer_failure_pixels(
            &self.ui_font,
            &self.toolbar,
            render_width,
            render_height,
            self.history_index > 0,
            self.history_index + 1 < self.history.len(),
        ) else {
            eprintln!("Renderer failure frame dimensions overflow");
            return;
        };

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
