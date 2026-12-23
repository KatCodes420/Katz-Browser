use std::{collections::HashMap, num::NonZeroU32};

use katz_render::{RenderOptions, VideoFrameView};

use super::{
    draw_page_input_feedback, draw_video_frame,
    html_video_controls::draw_html_video_controls,
    logical_frame_dimensions, scale_pixels_bilinear,
    toolbar::{TOOLBAR_BACKGROUND, TOOLBAR_HEIGHT_PX, draw_toolbar},
    video_playback::LocalVideoPlayback,
};

impl super::KatzGui {
    pub(super) fn draw(&mut self) {
        let Some((size, scale_factor)) = self
            .window
            .as_ref()
            .map(|window| (window.inner_size(), window.scale_factor()))
        else {
            return;
        };

        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };

        let (render_width, render_height) =
            logical_frame_dimensions(size.width, size.height, scale_factor);

        if render_width == 0 || render_height == 0 {
            return;
        }
        if self.renderer_state.is_enabled() {
            if self.renderer_state.has_process() {
                self.draw_renderer_process_frame(width, height, render_width, render_height);
            } else {
                self.draw_renderer_failure_frame(width, height, render_width, render_height);
            }
            return;
        }

        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let Some(styles) = self.styles.as_ref() else {
            return;
        };

        let focused_node_index = self.session.runtime().and_then(|runtime| {
            let document = runtime.document();
            document.active_element().map(|node| node.index())
        });

        let content_height = render_height.saturating_sub(TOOLBAR_HEIGHT_PX).max(1);

        let options = RenderOptions::new(render_width, content_height)
            .with_scroll(self.input_dispatcher.page_scroll_y);

        let images = self.session.images_for_render();

        let video_frames: HashMap<usize, VideoFrameView<'_>> = self
            .html_video_players
            .iter()
            .filter_map(|(node_index, playback)| {
                let frame = playback.frame()?;
                Some((
                    *node_index,
                    VideoFrameView {
                        width: frame.width,
                        height: frame.height,
                        pixels: &frame.pixels,
                    },
                ))
            })
            .collect();

        let frame = match self
            .renderer
            .render_with_images_and_video_frames_and_styles_and_two_axis_scroll_offsets_and_focus(
                layout,
                styles,
                options,
                &self.input_dispatcher.scroll_offsets,
                focused_node_index,
                &images,
                &video_frames,
            ) {
            Ok(frame) => frame,
            Err(error) => {
                eprintln!("Could not render the page: {error}");
                return;
            }
        };

        let Some(pixel_count) = (render_width as usize).checked_mul(render_height as usize) else {
            eprintln!("Browser frame dimensions overflow");
            return;
        };

        let mut composed = vec![TOOLBAR_BACKGROUND; pixel_count];
        let row_width = render_width as usize;
        let toolbar_offset = TOOLBAR_HEIGHT_PX.min(render_height) as usize;

        for (row, source) in frame.pixels().chunks_exact(row_width).enumerate() {
            let destination_y = toolbar_offset + row;
            if destination_y >= render_height as usize {
                break;
            }

            let start = destination_y * row_width;
            let end = start + source.len();

            if end <= composed.len() {
                composed[start..end].copy_from_slice(source);
            }
        }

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

        draw_html_video_controls(
            &self.ui_font,
            &self.session,
            layout,
            &self.html_video_players,
            &self.input_dispatcher.scroll_offsets,
            self.input_dispatcher.page_scroll_y,
            &mut composed,
            render_width,
            render_height,
            TOOLBAR_HEIGHT_PX,
        );

        if let (Some(edit), Some(layout)) = (self.input_dispatcher.page_input, self.layout.as_ref())
        {
            draw_page_input_feedback(
                &self.ui_font,
                layout,
                &self.session,
                edit,
                &self.input_dispatcher.scroll_offsets,
                self.input_dispatcher.page_scroll_y,
                &mut composed,
                render_width,
                render_height,
                TOOLBAR_HEIGHT_PX,
            );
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
            size.width,
            size.height,
        ) {
            eprintln!(
                "Could not scale {}x{} browser frame to {}x{} window surface",
                render_width, render_height, size.width, size.height
            );
            return;
        }

        if let Err(error) = buffer.present() {
            eprintln!("Could not present the rendered frame: {error}");
        }
    }
}
