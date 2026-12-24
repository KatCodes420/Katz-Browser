use std::collections::HashMap;
use std::time::Instant;

use super::{
    KatzBrowserSession, LayoutTree, LocalVideoPlayback, NodeId, ScrollOffset, TOOLBAR_ACCENT,
    TOOLBAR_BORDER, TOOLBAR_BUTTON, TOOLBAR_HEIGHT_PX, TOOLBAR_INPUT, TOOLBAR_MUTED, TOOLBAR_TEXT,
    UiFont, UiRect, blend_ui_rect, draw_ui_text, fill_ui_rect, has_attribute,
    logical_frame_dimensions, stroke_ui_rect,
};

fn video_control_rects(
    layout: &LayoutTree,
    node_index: usize,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    toolbar_height: u32,
    width: u32,
    height: u32,
) -> Option<(NodeId, UiRect, UiRect, UiRect)> {
    let video_box = layout
        .boxes()
        .into_iter()
        .find(|item| item.node_id.index() == node_index)?;

    if !video_box.visible {
        return None;
    }

    let content = video_box.content_box;
    if !content.x.is_finite()
        || !content.y.is_finite()
        || !content.width.is_finite()
        || !content.height.is_finite()
        || content.width < 150.0
        || content.height < 52.0
    {
        return None;
    }

    let mut scroll_x = 0.0_f32;
    let mut scroll_y = page_scroll_y.max(0.0);

    for ancestor in layout.ancestor_boxes(video_box.node_id) {
        if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
            if offset.x.is_finite() {
                scroll_x += offset.x.max(0.0);
            }
            if offset.y.is_finite() {
                scroll_y += offset.y.max(0.0);
            }
        }
    }

    let panel_x = content.x - scroll_x;
    let panel_y = content.bottom() - scroll_y + toolbar_height as f32 - 52.0;

    let clip = |x: f32, y: f32, w: f32, h: f32| -> Option<UiRect> {
        if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
            return None;
        }

        let left = x.max(0.0);
        let right = (x + w).min(width as f32);
        let top = y.max(toolbar_height as f32);
        let bottom = (y + h).min(height as f32);

        if right <= left || bottom <= top {
            return None;
        }

        let x1 = left.floor() as u32;
        let y1 = top.floor() as u32;
        let x2 = right.ceil().min(width as f32) as u32;
        let y2 = bottom.ceil().min(height as f32) as u32;

        Some(UiRect {
            x: x1,
            y: y1,
            width: x2.saturating_sub(x1),
            height: y2.saturating_sub(y1),
        })
    };

    let panel = clip(panel_x, panel_y, content.width, 52.0)?;
    let button = clip(panel_x + 8.0, panel_y + 6.0, 54.0, 28.0)?;
    let timeline = clip(panel_x + 70.0, panel_y + 36.0, content.width - 82.0, 8.0)?;

    Some((video_box.node_id, panel, button, timeline))
}

pub(super) fn format_video_time(seconds: f64) -> String {
    let seconds = if seconds.is_finite() {
        seconds.max(0.0).floor() as u64
    } else {
        0
    };
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

pub(super) fn video_timeline_position_seconds(track: UiRect, x: f64, duration: f64) -> Option<f64> {
    if track.width == 0 || !x.is_finite() || !duration.is_finite() || duration <= 0.0 {
        return None;
    }

    let fraction = ((x - track.x as f64) / track.width as f64).clamp(0.0, 1.0);
    Some(fraction * duration)
}

// This drawing helper receives independent state for each renderer layer.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_html_video_controls(
    font: &UiFont,
    session: &KatzBrowserSession,
    layout: &LayoutTree,
    players: &HashMap<usize, LocalVideoPlayback>,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    pixels: &mut [u32],
    width: u32,
    height: u32,
    toolbar_height: u32,
) {
    let Some(runtime) = session.runtime() else {
        return;
    };
    let document = runtime.document();

    for (node_index, playback) in players {
        let Some((node_id, panel, button, timeline)) = video_control_rects(
            layout,
            *node_index,
            scroll_offsets,
            page_scroll_y,
            toolbar_height,
            width,
            height,
        ) else {
            continue;
        };

        if !has_attribute(&document, node_id, "controls") {
            continue;
        }

        blend_ui_rect(pixels, width, height, panel, 0x0018202b, 225);
        fill_ui_rect(pixels, width, height, button, TOOLBAR_BUTTON);
        stroke_ui_rect(pixels, width, height, button, TOOLBAR_BORDER);

        let label = if playback.is_paused() {
            "Play"
        } else {
            "Pause"
        };

        draw_ui_text(
            font,
            pixels,
            width,
            height,
            label,
            button.x as f32 + 7.0,
            button.y as f32 + 19.0,
            12.0,
            button.width.saturating_sub(12) as f32,
            TOOLBAR_TEXT,
        );

        let elapsed = format_video_time(playback.position_seconds());
        draw_ui_text(
            font,
            pixels,
            width,
            height,
            &elapsed,
            panel.x as f32 + 70.0,
            panel.y as f32 + 25.0,
            12.0,
            44.0,
            TOOLBAR_TEXT,
        );

        let total = playback
            .duration_seconds
            .map(format_video_time)
            .unwrap_or_else(|| "--:--".to_owned());

        draw_ui_text(
            font,
            pixels,
            width,
            height,
            &total,
            panel.x.saturating_add(panel.width.saturating_sub(46)) as f32,
            panel.y as f32 + 25.0,
            12.0,
            44.0,
            TOOLBAR_MUTED,
        );

        fill_ui_rect(pixels, width, height, timeline, TOOLBAR_INPUT);
        stroke_ui_rect(pixels, width, height, timeline, TOOLBAR_BORDER);

        if let Some(duration) = playback
            .duration_seconds
            .filter(|duration| duration.is_finite() && *duration > 0.0)
        {
            let fraction = (playback.position_seconds() / duration).clamp(0.0, 1.0);
            let progress_width = (timeline.width as f64 * fraction).round() as u32;

            if progress_width > 0 {
                fill_ui_rect(
                    pixels,
                    width,
                    height,
                    UiRect {
                        x: timeline.x,
                        y: timeline.y.saturating_add(2),
                        width: progress_width.min(timeline.width),
                        height: 4,
                    },
                    TOOLBAR_ACCENT,
                );
            }

            let playhead = UiRect {
                x: timeline
                    .x
                    .saturating_add(progress_width.min(timeline.width))
                    .saturating_sub(2),
                y: timeline.y.saturating_sub(2),
                width: 4,
                height: 12,
            };
            fill_ui_rect(pixels, width, height, playhead, TOOLBAR_TEXT);
        }
    }
}

impl super::KatzGui {
    pub(super) fn html_video_control_at_pointer(&self, x: f64, y: f64) -> Option<usize> {
        let layout = self.active_tab.layout.as_ref()?;
        let runtime = self.active_tab.session.runtime()?;
        let document = runtime.document();
        let window = self.window.as_ref()?;
        let size = window.inner_size();
        let (width, height) =
            logical_frame_dimensions(size.width, size.height, window.scale_factor());

        for node_index in self.active_tab.html_video_players.keys() {
            let Some((node_id, _panel, button, _timeline)) = video_control_rects(
                layout,
                *node_index,
                &self.active_tab.input_dispatcher.scroll_offsets,
                self.active_tab.input_dispatcher.page_scroll_y,
                TOOLBAR_HEIGHT_PX,
                width,
                height,
            ) else {
                continue;
            };

            if has_attribute(&document, node_id, "controls") && button.contains(x, y) {
                return Some(*node_index);
            }
        }
        None
    }

    fn html_video_timeline_rect_for_node(&self, node_index: usize) -> Option<UiRect> {
        let layout = self.active_tab.layout.as_ref()?;
        let runtime = self.active_tab.session.runtime()?;
        let document = runtime.document();
        let window = self.window.as_ref()?;
        let size = window.inner_size();
        let (width, height) =
            logical_frame_dimensions(size.width, size.height, window.scale_factor());

        let (node_id, _panel, _button, timeline) = video_control_rects(
            layout,
            node_index,
            &self.active_tab.input_dispatcher.scroll_offsets,
            self.active_tab.input_dispatcher.page_scroll_y,
            TOOLBAR_HEIGHT_PX,
            width,
            height,
        )?;

        has_attribute(&document, node_id, "controls").then_some(timeline)
    }

    fn html_video_timeline_at_pointer(&self, x: f64, y: f64) -> Option<(usize, UiRect)> {
        for node_index in self.active_tab.html_video_players.keys() {
            let Some(playback) = self.active_tab.html_video_players.get(node_index) else {
                continue;
            };

            if playback.duration_seconds.is_none()
                || playback.source_bytes.is_none()
                || playback.media_start_seconds.is_none()
                || playback.pending_seek_seconds.is_some()
            {
                continue;
            }

            let Some(timeline) = self.html_video_timeline_rect_for_node(*node_index) else {
                continue;
            };

            if timeline.contains(x, y) {
                return Some((*node_index, timeline));
            }
        }

        None
    }

    pub(super) fn begin_html_video_timeline_drag(&mut self, x: f64, y: f64) -> bool {
        let Some((node_index, _timeline)) = self.html_video_timeline_at_pointer(x, y) else {
            return false;
        };

        let now = Instant::now();
        let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) else {
            return false;
        };

        let was_playing = !playback.is_paused();
        if was_playing {
            playback.toggle_play_pause(now);
        }

        self.active_tab.dragging_video_timeline = Some((node_index, was_playing));
        self.update_html_video_timeline_preview(node_index, x);
        self.request_redraw();
        true
    }

    pub(super) fn update_html_video_timeline_preview(&mut self, node_index: usize, x: f64) {
        let Some(timeline) = self.html_video_timeline_rect_for_node(node_index) else {
            return;
        };

        let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) else {
            return;
        };

        let Some(duration) = playback.duration_seconds else {
            return;
        };

        playback.scrub_preview_seconds = video_timeline_position_seconds(timeline, x, duration);
    }

    pub(super) fn finish_html_video_timeline_drag(&mut self, x: f64) {
        let Some((node_index, resume_after_seek)) = self.active_tab.dragging_video_timeline.take()
        else {
            return;
        };

        self.update_html_video_timeline_preview(node_index, x);

        let now = Instant::now();
        let mut failure = None;

        if let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) {
            if let Some(target) = playback.scrub_preview_seconds.take() {
                if let Err(error) = playback.seek_to_seconds(target, now, resume_after_seek) {
                    if resume_after_seek && playback.is_paused() {
                        playback.toggle_play_pause(now);
                    }
                    failure = Some(error);
                }
            } else if resume_after_seek && playback.is_paused() {
                playback.toggle_play_pause(now);
            }
        }

        if let Some(error) = failure {
            eprintln!("Could not seek HTML video for DOM node {node_index}: {error}");
        }

        self.request_redraw();
    }
}
