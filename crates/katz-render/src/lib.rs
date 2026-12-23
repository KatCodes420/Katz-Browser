//! CPU text rasterization for the Katz browser layout engine.
//!
//! The output uses packed `0x00RRGGBB` pixels, compatible with Softbuffer's
//! software window buffer. CSS layout determines line breaks and positions;
//! fontdue supplies anti-aliased glyph coverage bitmaps.

use std::{collections::HashMap, error::Error, fmt};

mod paint;

use fontdue::{Font, FontSettings};
use katz_css::ComputedStyles;
use katz_image::ImageBitmap;
use katz_layout::{LayoutBox, LayoutFragment, LayoutTree};
use std::sync::Arc;

const MAX_FRAME_PIXELS: usize = 16 * 1024 * 1024;
const MAX_FRAME_DIMENSION: u32 = 16_384;
const MAX_FONT_SIZE_PX: f32 = 256.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ScrollOffset {
    pub x: f32,
    pub y: f32,
}

/// Borrowed packed-RGB video frame supplied by the media playback layer.
///
/// Pixels use the renderer's native 0x00RRGGBB format, so painting does not
/// require converting each decoded frame into an ImageBitmap.
#[derive(Clone, Copy, Debug)]
pub struct VideoFrameView<'a> {
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u32],
}

impl Rgb {
    pub const BLACK: Self = Self::new(0, 0, 0);
    pub const WHITE: Self = Self::new(255, 255, 255);

    pub const fn new(red: u8, green: u8, blue: u8) -> Self {
        Self { red, green, blue }
    }

    /// Packed `0x00RRGGBB` representation used by Softbuffer.
    pub const fn packed(self) -> u32 {
        ((self.red as u32) << 16) | ((self.green as u32) << 8) | self.blue as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderOptions {
    pub width: u32,
    pub height: u32,
    pub scroll_y_px: f32,
    pub font_size_px: f32,
    pub background: Rgb,
    pub foreground: Rgb,
}

impl RenderOptions {
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            scroll_y_px: 0.0,
            font_size_px: 16.0,
            background: Rgb::WHITE,
            foreground: Rgb::BLACK,
        }
    }

    pub const fn with_scroll(mut self, scroll_y_px: f32) -> Self {
        self.scroll_y_px = scroll_y_px;
        self
    }

    pub const fn with_font_size(mut self, font_size_px: f32) -> Self {
        self.font_size_px = font_size_px;
        self
    }

    pub const fn with_colors(mut self, background: Rgb, foreground: Rgb) -> Self {
        self.background = background;
        self.foreground = foreground;
        self
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RenderError {
    InvalidDimensions,
    FrameTooLarge,
    InvalidFont(String),
    InvalidOptions,
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions => {
                write!(f, "render dimensions must be nonzero and within limits")
            }
            Self::FrameTooLarge => {
                write!(f, "requested render frame exceeds the pixel budget")
            }
            Self::InvalidFont(message) => {
                write!(f, "font could not be loaded: {message}")
            }
            Self::InvalidOptions => {
                write!(f, "render options contain invalid numeric values")
            }
        }
    }
}

impl Error for RenderError {}

/// CPU-rendered frame with pixels packed as `0x00RRGGBB`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedFrame {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

impl RenderedFrame {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Pixels can be copied directly into a Softbuffer buffer.
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn pixel_at(&self, x: u32, y: u32) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }

        self.pixels
            .get((y as usize) * (self.width as usize) + (x as usize))
            .copied()
    }
}

/// Rasterizes positioned layout text using a supplied TrueType/OpenType font.
pub struct Renderer {
    font: Font,
}

impl Renderer {
    /// Parse an owned font byte buffer.
    pub fn from_font_bytes(bytes: Vec<u8>) -> Result<Self, RenderError> {
        let font = Font::from_bytes(bytes, FontSettings::default())
            .map_err(|error| RenderError::InvalidFont(format!("{error:?}")))?;

        Ok(Self { font })
    }

    /// Render text fragments into a clipped CPU frame.
    ///
    /// The layout's document-space positions are translated by `scroll_y_px`.
    /// Horizontal glyph advances are adjusted to the measured fragment width,
    /// keeping the rasterized text aligned with the layout engine.
    /// Render text fragments into a clipped CPU frame using default colors.
    pub fn render(
        &self,
        layout: &LayoutTree,
        options: RenderOptions,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal(
            layout,
            None,
            options,
            &HashMap::new(),
            None,
            &HashMap::new(),
        )
    }

    /// Render CSS backgrounds, borders, rounded corners and styled text.
    pub fn render_with_styles(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal(
            layout,
            Some(styles),
            options,
            &HashMap::new(),
            None,
            &HashMap::new(),
        )
    }

    /// Render with independent vertical scroll offsets for CSS scroll containers.
    ///
    /// Offsets are keyed by DOM node index. Each offset affects descendants of
    /// that container, but not the container's own box or its scrollbar.
    pub fn render_with_styles_and_scroll_offsets(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, f32>,
    ) -> Result<RenderedFrame, RenderError> {
        let offsets = scroll_offsets
            .iter()
            .map(|(node, y)| (*node, ScrollOffset { x: 0.0, y: *y }))
            .collect::<HashMap<_, _>>();
        self.render_internal(
            layout,
            Some(styles),
            options,
            &offsets,
            None,
            &HashMap::new(),
        )
    }

    pub fn render_with_styles_and_two_axis_scroll_offsets(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal(
            layout,
            Some(styles),
            options,
            scroll_offsets,
            None,
            &HashMap::new(),
        )
    }

    /// Render with nested scrolling and a visible keyboard focus indicator.
    ///
    /// The focused node is identified by its DOM node index.
    pub fn render_with_styles_and_two_axis_scroll_offsets_and_focus(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
        focused_node_index: Option<usize>,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal(
            layout,
            Some(styles),
            options,
            scroll_offsets,
            focused_node_index,
            &HashMap::new(),
        )
    }

    /// Render decoded images together with styled content, nested scrolling,
    /// and an optional keyboard focus indicator.
    ///
    /// The image map is keyed by DOM node index.
    pub fn render_with_images_and_styles_and_two_axis_scroll_offsets_and_focus(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
        focused_node_index: Option<usize>,
        images: &HashMap<usize, Arc<ImageBitmap>>,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal(
            layout,
            Some(styles),
            options,
            scroll_offsets,
            focused_node_index,
            images,
        )
    }

    /// Render decoded images and packed video frames with styled content,
    /// nested scrolling, and an optional keyboard focus indicator.
    ///
    /// Both resource maps are keyed by DOM node index.
    pub fn render_with_images_and_video_frames_and_styles_and_two_axis_scroll_offsets_and_focus(
        &self,
        layout: &LayoutTree,
        styles: &ComputedStyles,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
        focused_node_index: Option<usize>,
        images: &HashMap<usize, Arc<ImageBitmap>>,
        video_frames: &HashMap<usize, VideoFrameView<'_>>,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal_with_video_frames(
            layout,
            Some(styles),
            options,
            scroll_offsets,
            focused_node_index,
            images,
            video_frames,
        )
    }

    fn render_internal(
        &self,
        layout: &LayoutTree,
        styles: Option<&ComputedStyles>,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
        focused_node_index: Option<usize>,
        image_bitmaps: &HashMap<usize, Arc<ImageBitmap>>,
    ) -> Result<RenderedFrame, RenderError> {
        self.render_internal_with_video_frames(
            layout,
            styles,
            options,
            scroll_offsets,
            focused_node_index,
            image_bitmaps,
            &HashMap::new(),
        )
    }

    fn render_internal_with_video_frames(
        &self,
        layout: &LayoutTree,
        styles: Option<&ComputedStyles>,
        options: RenderOptions,
        scroll_offsets: &HashMap<usize, ScrollOffset>,
        focused_node_index: Option<usize>,
        image_bitmaps: &HashMap<usize, Arc<ImageBitmap>>,
        video_frames: &HashMap<usize, VideoFrameView<'_>>,
    ) -> Result<RenderedFrame, RenderError> {
        if options.width == 0
            || options.height == 0
            || options.width > MAX_FRAME_DIMENSION
            || options.height > MAX_FRAME_DIMENSION
        {
            return Err(RenderError::InvalidDimensions);
        }

        let pixel_count = (options.width as usize)
            .checked_mul(options.height as usize)
            .ok_or(RenderError::FrameTooLarge)?;

        if pixel_count > MAX_FRAME_PIXELS {
            return Err(RenderError::FrameTooLarge);
        }

        if !options.font_size_px.is_finite()
            || options.font_size_px <= 0.0
            || options.font_size_px > MAX_FONT_SIZE_PX
            || !options.scroll_y_px.is_finite()
        {
            return Err(RenderError::InvalidOptions);
        }

        let mut frame = RenderedFrame {
            width: options.width,
            height: options.height,
            pixels: vec![options.background.packed(); pixel_count],
        };

        let scroll_y = options.scroll_y_px.max(0.0);

        // Paint boxes first; later DOM boxes appear above their ancestors.
        if let Some(styles) = styles {
            for layout_box in layout.boxes() {
                if let Some(style) = styles.get(layout_box.node_id) {
                    let box_scroll = effective_scroll(
                        layout.ancestor_boxes(layout_box.node_id),
                        scroll_y,
                        scroll_offsets,
                    );
                    let clips = paint::overflow_clips_for_box(
                        layout,
                        styles,
                        layout_box,
                        scroll_y,
                        scroll_offsets,
                    );
                    paint::paint_layout_box(&mut frame, layout_box, style, box_scroll, &clips);
                }
            }
        }

        // Decoded images and video frames are painted above backgrounds
        // and below text, at the DOM node's actual layout position.
        for layout_box in layout.boxes() {
            let node_index = layout_box.node_id.index();
            let bitmap = image_bitmaps.get(&node_index);
            let video = video_frames.get(&node_index);

            if bitmap.is_none() && video.is_none() {
                continue;
            }

            let resource_scroll = effective_scroll(
                layout.ancestor_boxes(layout_box.node_id),
                scroll_y,
                scroll_offsets,
            );

            let clips = styles
                .map(|styles| {
                    paint::overflow_clips_for_box(
                        layout,
                        styles,
                        layout_box,
                        scroll_y,
                        scroll_offsets,
                    )
                })
                .unwrap_or_default();

            if let Some(video) = video {
                paint_video_frame(&mut frame, layout_box, *video, resource_scroll, &clips);
            } else if let Some(bitmap) = bitmap {
                paint_image(&mut frame, layout_box, bitmap, resource_scroll, &clips);
            }
        }

        // Text is painted after box decorations.
        for fragment in layout.fragments() {
            let mut fragment_options = options;

            let fragment_scroll = effective_scroll(
                layout.ancestor_boxes(fragment.node_id),
                scroll_y,
                scroll_offsets,
            );

            let clips = styles
                .map(|styles| {
                    paint::overflow_clips_for_fragment(
                        layout,
                        styles,
                        fragment,
                        scroll_y,
                        scroll_offsets,
                    )
                })
                .unwrap_or_default();

            if let Some(style) = styles.and_then(|styles| styles.get(fragment.node_id)) {
                if let Some(color) = paint::text_color(style) {
                    fragment_options.foreground = color;
                }
            }

            self.draw_fragment(
                &mut frame,
                fragment,
                fragment_options,
                fragment_scroll,
                &clips,
            );
        }

        if let Some(styles) = styles {
            paint::paint_scrollbars(&mut frame, layout, styles, scroll_y, scroll_offsets);

            if let Some(node_index) = focused_node_index {
                paint::paint_focus_outline(
                    &mut frame,
                    layout,
                    styles,
                    node_index,
                    scroll_y,
                    scroll_offsets,
                );
            }
        }

        Ok(frame)
    }

    fn draw_fragment(
        &self,
        frame: &mut RenderedFrame,
        fragment: &LayoutFragment,
        options: RenderOptions,
        scroll_offset: ScrollOffset,
        clips: &[paint::ClipRegion],
    ) {
        if fragment.text.is_empty()
            || !fragment.rect.x.is_finite()
            || !fragment.rect.y.is_finite()
            || !fragment.rect.width.is_finite()
            || !fragment.rect.height.is_finite()
            || fragment.rect.width <= 0.0
            || fragment.rect.height <= 0.0
        {
            return;
        }

        let font_size = options.font_size_px;

        let mut natural_width = 0.0_f32;
        let mut previous = None;

        for character in fragment.text.chars() {
            if let Some(previous_character) = previous {
                natural_width += self
                    .font
                    .horizontal_kern(previous_character, character, font_size)
                    .unwrap_or(0.0);
            }

            natural_width += self.font.metrics(character, font_size).advance_width;
            previous = Some(character);
        }

        if !natural_width.is_finite() || natural_width <= 0.0 {
            return;
        }

        let scale_x = (fragment.rect.width / natural_width).clamp(0.25, 4.0);
        let mut cursor_x = fragment.rect.x - scroll_offset.x;

        // Approximate baseline placement within the layout line box.
        let baseline = fragment.rect.y - scroll_offset.y
            + ((fragment.rect.height - font_size).max(0.0) * 0.5)
            + font_size * 0.8;

        previous = None;

        for character in fragment.text.chars() {
            if let Some(previous_character) = previous {
                cursor_x += self
                    .font
                    .horizontal_kern(previous_character, character, font_size)
                    .unwrap_or(0.0)
                    * scale_x;
            }

            let (metrics, bitmap) = self.font.rasterize(character, font_size);

            if metrics.width > 0 && metrics.height > 0 {
                let origin_x = (cursor_x + metrics.xmin as f32 * scale_x).round() as i32;
                let origin_y =
                    (baseline - metrics.ymin as f32 - metrics.height as f32).round() as i32;

                self.draw_glyph(
                    frame,
                    origin_x,
                    origin_y,
                    metrics.width,
                    metrics.height,
                    &bitmap,
                    scale_x,
                    options.foreground,
                    clips,
                );
            }

            cursor_x += metrics.advance_width * scale_x;
            previous = Some(character);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_glyph(
        &self,
        frame: &mut RenderedFrame,
        origin_x: i32,
        origin_y: i32,
        source_width: usize,
        source_height: usize,
        coverage: &[u8],
        scale_x: f32,
        color: Rgb,
        clips: &[paint::ClipRegion],
    ) {
        if source_width == 0 || source_height == 0 {
            return;
        }

        let destination_width = ((source_width as f32 * scale_x).round() as usize).max(1);

        if coverage.len() < source_width.saturating_mul(source_height) {
            return;
        }

        for destination_y in 0..source_height {
            let target_y = origin_y.saturating_add(destination_y as i32);

            if target_y < 0 || target_y >= frame.height as i32 {
                continue;
            }

            for destination_x in 0..destination_width {
                let target_x = origin_x.saturating_add(destination_x as i32);

                if target_x < 0 || target_x >= frame.width as i32 {
                    continue;
                }

                if !paint::point_passes_clips(clips, target_x as f32 + 0.5, target_y as f32 + 0.5) {
                    continue;
                }

                let source_x =
                    ((destination_x as f32 / scale_x).floor() as usize).min(source_width - 1);

                let alpha = coverage[destination_y * source_width + source_x];
                if alpha == 0 {
                    continue;
                }

                let index = (target_y as usize) * frame.width as usize + target_x as usize;

                blend_pixel(&mut frame.pixels[index], color, alpha);
            }
        }
    }
}

fn effective_scroll<'a>(
    ancestors: impl IntoIterator<Item = &'a LayoutBox>,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> ScrollOffset {
    let mut total = ScrollOffset {
        x: 0.0,
        y: page_scroll_y,
    };

    for ancestor in ancestors {
        if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
            if offset.x.is_finite() {
                total.x += offset.x.max(0.0);
            }
            if offset.y.is_finite() {
                total.y += offset.y.max(0.0);
            }
        }
    }

    total
}

fn paint_video_frame(
    frame: &mut RenderedFrame,
    layout_box: &LayoutBox,
    video: VideoFrameView<'_>,
    scroll_offset: ScrollOffset,
    clips: &[paint::ClipRegion],
) {
    if !layout_box.visible || video.width == 0 || video.height == 0 {
        return;
    }

    let Some(source_pixel_count) = (video.width as usize).checked_mul(video.height as usize) else {
        return;
    };

    if video.pixels.len() != source_pixel_count {
        return;
    }

    let content = layout_box.content_box;
    let screen_x = content.x - scroll_offset.x;
    let screen_y = content.y - scroll_offset.y;

    if !screen_x.is_finite()
        || !screen_y.is_finite()
        || !content.width.is_finite()
        || !content.height.is_finite()
        || content.width <= 0.0
        || content.height <= 0.0
    {
        return;
    }

    let screen_right = screen_x + content.width;
    let screen_bottom = screen_y + content.height;

    if !screen_right.is_finite() || !screen_bottom.is_finite() {
        return;
    }

    let left = screen_x.floor().max(0.0).min(frame.width as f32) as u32;
    let top = screen_y.floor().max(0.0).min(frame.height as f32) as u32;
    let right = screen_right.ceil().max(0.0).min(frame.width as f32) as u32;
    let bottom = screen_bottom.ceil().max(0.0).min(frame.height as f32) as u32;

    if left >= right || top >= bottom {
        return;
    }

    let source_width = video.width as usize;
    let source_height = video.height as usize;

    for y in top..bottom {
        let local_y = (y as f32 + 0.5 - screen_y) / content.height;
        if !(0.0..1.0).contains(&local_y) {
            continue;
        }

        let source_y = ((local_y * video.height as f32).floor() as usize).min(source_height - 1);

        for x in left..right {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            if !paint::point_passes_clips(clips, px, py) {
                continue;
            }

            let local_x = (px - screen_x) / content.width;
            if !(0.0..1.0).contains(&local_x) {
                continue;
            }

            let source_x = ((local_x * video.width as f32).floor() as usize).min(source_width - 1);

            let source_index = source_y * source_width + source_x;
            let destination_index = y as usize * frame.width as usize + x as usize;

            // Video frames are opaque and already use 0x00RRGGBB pixels.
            frame.pixels[destination_index] = video.pixels[source_index] & 0x00ff_ffff;
        }
    }
}

fn paint_image(
    frame: &mut RenderedFrame,
    layout_box: &LayoutBox,
    bitmap: &ImageBitmap,
    scroll_offset: ScrollOffset,
    clips: &[paint::ClipRegion],
) {
    if !layout_box.visible || bitmap.width() == 0 || bitmap.height() == 0 {
        return;
    }

    let content = layout_box.content_box;
    let screen_x = content.x - scroll_offset.x;
    let screen_y = content.y - scroll_offset.y;

    if !screen_x.is_finite()
        || !screen_y.is_finite()
        || !content.width.is_finite()
        || !content.height.is_finite()
        || content.width <= 0.0
        || content.height <= 0.0
    {
        return;
    }

    let screen_right = screen_x + content.width;
    let screen_bottom = screen_y + content.height;

    if !screen_right.is_finite() || !screen_bottom.is_finite() {
        return;
    }

    let left = screen_x.floor().max(0.0).min(frame.width as f32) as u32;
    let top = screen_y.floor().max(0.0).min(frame.height as f32) as u32;
    let right = screen_right.ceil().max(0.0).min(frame.width as f32) as u32;
    let bottom = screen_bottom.ceil().max(0.0).min(frame.height as f32) as u32;

    if left >= right || top >= bottom {
        return;
    }

    let source_width = bitmap.width() as f32;
    let source_height = bitmap.height() as f32;
    let rgba = bitmap.rgba_bytes();

    for y in top..bottom {
        let local_y = (y as f32 + 0.5 - screen_y) / content.height;
        if !(0.0..1.0).contains(&local_y) {
            continue;
        }

        let source_y = ((local_y * source_height).floor() as u32).min(bitmap.height() - 1);

        for x in left..right {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            if !paint::point_passes_clips(clips, px, py) {
                continue;
            }

            let local_x = (px - screen_x) / content.width;
            if !(0.0..1.0).contains(&local_x) {
                continue;
            }

            let source_x = ((local_x * source_width).floor() as u32).min(bitmap.width() - 1);

            let pixel_index =
                ((source_y as usize * bitmap.width() as usize) + source_x as usize) * 4;

            let Some(pixel) = rgba.get(pixel_index..pixel_index + 4) else {
                continue;
            };

            let frame_index = y as usize * frame.width as usize + x as usize;
            blend_pixel(
                &mut frame.pixels[frame_index],
                Rgb::new(pixel[0], pixel[1], pixel[2]),
                pixel[3],
            );
        }
    }
}

fn blend_pixel(destination: &mut u32, foreground: Rgb, alpha: u8) {
    let source_alpha = alpha as u32;
    let inverse_alpha = 255 - source_alpha;

    let destination_red = (*destination >> 16) & 0xFF;
    let destination_green = (*destination >> 8) & 0xFF;
    let destination_blue = *destination & 0xFF;

    let red = (foreground.red as u32 * source_alpha + destination_red * inverse_alpha + 127) / 255;

    let green =
        (foreground.green as u32 * source_alpha + destination_green * inverse_alpha + 127) / 255;

    let blue =
        (foreground.blue as u32 * source_alpha + destination_blue * inverse_alpha + 127) / 255;

    *destination = (red << 16) | (green << 8) | blue;
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder};
    use katz_core::KatzEngine;
    use katz_css::compute_styles;
    use katz_layout::{LayoutOptions, layout_document};

    fn system_test_font() -> Option<Vec<u8>> {
        Some(include_bytes!("../../katz-image/assets/DejaVuSans.ttf").to_vec())
    }

    #[test]
    fn paints_decoded_images_scaled_and_alpha_blended() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping image renderer test.");
            return;
        };

        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  img { display: block; }
                </style>
              </head>
              <body>
                <img id="paint-target" width="20" height="10">
              </body>
            </html>
            "#,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(80.0));

        let target = layout
            .boxes()
            .into_iter()
            .find(|item| {
                document.get_attribute(item.node_id, "id").ok().flatten() == Some("paint-target")
            })
            .expect("image should have a layout box");

        // A two-pixel PNG: one opaque red pixel, then a half-transparent blue pixel.
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(
                &[255, 0, 0, 255, 0, 0, 255, 128],
                2,
                1,
                ExtendedColorType::Rgba8,
            )
            .unwrap();

        let bitmap = katz_image::decode_image(&encoded).unwrap();
        let mut images = HashMap::new();
        images.insert(target.node_id.index(), Arc::new(bitmap));

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let frame = renderer
            .render_with_images_and_styles_and_two_axis_scroll_offsets_and_focus(
                &layout,
                &styles,
                RenderOptions::new(80, 40),
                &HashMap::new(),
                None,
                &images,
            )
            .unwrap();

        let sample_y = (target.content_box.y + target.content_box.height * 0.5).floor() as u32;
        let opaque_x = (target.content_box.x + 2.0).floor() as u32;
        let translucent_x = (target.content_box.x + 17.0).floor() as u32;

        assert_eq!(
            frame.pixel_at(opaque_x, sample_y),
            Some(Rgb::new(255, 0, 0).packed()),
            "opaque source pixel should be painted and scaled"
        );

        assert_eq!(
            frame.pixel_at(translucent_x, sample_y),
            Some(Rgb::new(127, 127, 255).packed()),
            "translucent source pixel should blend over the white page"
        );
    }

    #[test]
    fn paints_packed_video_frames_inside_the_video_element() {
        let font_bytes = system_test_font().expect("test font should be available");

        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  video { display: block; width: 20px; height: 10px; }
                </style>
              </head>
              <body>
                <video id="paint-target"></video>
              </body>
            </html>
            "#,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(80.0));

        let target = layout
            .boxes()
            .into_iter()
            .find(|item| {
                document.get_attribute(item.node_id, "id").ok().flatten() == Some("paint-target")
            })
            .expect("video should have a layout box");

        let pixels = [Rgb::new(255, 0, 0).packed(), Rgb::new(0, 255, 0).packed()];

        let video_frames = HashMap::from([(
            target.node_id.index(),
            VideoFrameView {
                width: 2,
                height: 1,
                pixels: &pixels,
            },
        )]);

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let frame = renderer
            .render_with_images_and_video_frames_and_styles_and_two_axis_scroll_offsets_and_focus(
                &layout,
                &styles,
                RenderOptions::new(80, 40),
                &HashMap::new(),
                None,
                &HashMap::new(),
                &video_frames,
            )
            .unwrap();

        let sample_y = (target.content_box.y + target.content_box.height * 0.5).floor() as u32;
        let left_x = (target.content_box.x + 2.0).floor() as u32;
        let right_x = (target.content_box.x + 17.0).floor() as u32;

        assert_eq!(
            frame.pixel_at(left_x, sample_y),
            Some(Rgb::new(255, 0, 0).packed()),
            "the first video pixel should be painted on the left"
        );

        assert_eq!(
            frame.pixel_at(right_x, sample_y),
            Some(Rgb::new(0, 255, 0).packed()),
            "the second video pixel should be painted on the right"
        );
    }

    #[test]
    fn rejects_invalid_font_bytes() {
        let result = Renderer::from_font_bytes(b"not a font".to_vec());
        assert!(matches!(result, Err(RenderError::InvalidFont(_))));
    }

    #[test]
    fn renders_antialiased_glyphs_into_the_frame() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping glyph rasterization test.");
            return;
        };

        let document =
            KatzEngine::new().parse_html("<html><body><p>Rendering works</p></body></html>");
        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(400.0));

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let options = RenderOptions::new(400, 120);
        let frame = renderer.render(&layout, options).unwrap();

        assert_eq!(frame.width(), 400);
        assert_eq!(frame.height(), 120);
        assert_eq!(frame.pixel_at(399, 119), Some(Rgb::WHITE.packed()));

        let non_background = frame
            .pixels()
            .iter()
            .filter(|pixel| **pixel != Rgb::WHITE.packed())
            .count();

        assert!(
            non_background > 20,
            "rendered text should contribute visible glyph pixels"
        );
    }

    #[test]
    fn rendering_respects_viewport_scroll_offset() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping scroll rasterization test.");
            return;
        };

        let document = KatzEngine::new()
            .parse_html("<html><body><p>First line</p><p>Second line</p></body></html>");
        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(400.0));

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let unscrolled = renderer
            .render(&layout, RenderOptions::new(400, 120))
            .unwrap();
        let scrolled = renderer
            .render(&layout, RenderOptions::new(400, 120).with_scroll(20.0))
            .unwrap();

        assert_ne!(
            unscrolled.pixels(),
            scrolled.pixels(),
            "scroll offset should change which document pixels are visible"
        );
    }

    #[test]
    fn renders_focus_outline_around_focused_layout_box() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping focus outline test.");
            return;
        };

        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #focus-target {
                    display: block;
                    width: 48px;
                    height: 32px;
                    margin: 24px;
                    padding: 0;
                    border: 0;
                    border-radius: 8px;
                    background-color: #ff0000;
                  }
                </style>
              </head>
              <body><button id="focus-target">Focus</button></body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(120.0));

        let target = layout
            .boxes()
            .into_iter()
            .find(|item| {
                document.get_attribute(item.node_id, "id").ok().flatten() == Some("focus-target")
            })
            .expect("focus target layout box");

        let target_rect = target.border_box;
        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();

        let frame = renderer
            .render_with_styles_and_two_axis_scroll_offsets_and_focus(
                &layout,
                &styles,
                RenderOptions::new(120, 100),
                &HashMap::new(),
                Some(target.node_id.index()),
            )
            .unwrap();

        let ring_x = (target_rect.x + target_rect.width * 0.5).floor() as u32;
        let ring_y = (target_rect.y - 3.0).floor() as u32;

        assert_eq!(
            frame.pixel_at(ring_x, ring_y),
            Some(Rgb::new(37, 99, 235).packed()),
            "focused element should have a blue outline"
        );

        let inside_x = (target_rect.x + 5.0).floor() as u32;
        let inside_y = (target_rect.y + 5.0).floor() as u32;

        assert_eq!(
            frame.pixel_at(inside_x, inside_y),
            Some(Rgb::new(255, 0, 0).packed()),
            "focus outline must not cover the element background"
        );
    }

    #[test]
    fn renders_css_background_borders_rounded_corners_and_inherited_text_color() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping styled rendering test.");
            return;
        };

        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  #card {
                    width: 80px;
                    height: 60px;
                    margin: 0;
                    background-color: #ff0000;
                    border-width: 4px;
                    border-style: solid;
                    border-color: #0000ff;
                    border-radius: 16px;
                    color: #00aa00;
                  }
                </style>
              </head>
              <body><div id="card"><span>Green</span></div></body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(160.0));
        let card = layout
            .boxes()
            .into_iter()
            .find(|item| {
                styles
                    .get(item.node_id)
                    .and_then(|style| style.get("background-color"))
                    == Some("#ff0000")
            })
            .expect("styled card should have a layout box");

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let frame = renderer
            .render_with_styles(&layout, &styles, RenderOptions::new(160, 120))
            .unwrap();

        let x = card.border_box.x.floor() as u32;
        let y = card.border_box.y.floor() as u32;
        let middle_y = y + (card.border_box.height / 2.0).floor() as u32;

        assert_eq!(
            frame.pixel_at(x + 1, middle_y),
            Some(Rgb::new(0, 0, 255).packed()),
            "left border should be blue"
        );
        assert_eq!(
            frame.pixel_at(x + 8, middle_y),
            Some(Rgb::new(255, 0, 0).packed()),
            "card interior should be red"
        );
        assert_eq!(
            frame.pixel_at(x + 1, y + 1),
            Some(Rgb::WHITE.packed()),
            "rounded outer corner should leave the page background visible"
        );

        let green_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| fragment.text.contains("Green"))
            .expect("text fragment should exist");

        assert_eq!(
            styles
                .get(green_fragment.node_id)
                .and_then(|style| style.get("color")),
            Some("#00aa00"),
            "child text should inherit its parent's CSS color"
        );

        assert!(
            frame.pixels().iter().any(|pixel| {
                let red = (pixel >> 16) & 0xff;
                let green = (pixel >> 8) & 0xff;
                let blue = pixel & 0xff;
                green > red && green > blue
            }),
            "styled glyphs should contribute green pixels"
        );
    }

    #[test]
    fn rejects_zero_sized_frames() {
        let Some(font_bytes) = system_test_font() else {
            return;
        };

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let document = KatzEngine::new().parse_html("<html><body>Text</body></html>");
        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(100.0));

        assert!(matches!(
            renderer.render(&layout, RenderOptions::new(0, 100)),
            Err(RenderError::InvalidDimensions)
        ));
    }

    #[test]
    fn overflow_hidden_and_clip_constrain_descendant_boxes_with_rounded_edges() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping overflow rendering test.");
            return;
        };

        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  .wrapper {
                    width: 40px;
                    height: 24px;
                    margin: 0;
                    padding: 0;
                    border-radius: 12px;
                  }
                  #hidden {
                    overflow: hidden;
                    background-color: #ff0000;
                  }
                  #clipped {
                    overflow: clip;
                    background-color: #00aa00;
                  }
                  #visible {
                    overflow: visible;
                    background-color: #ffff00;
                  }
                  .child {
                    width: 100px;
                    height: 24px;
                    margin: 0;
                    padding: 0;
                    background-color: #0000ff;
                  }
                </style>
              </head>
              <body>
                <div id="hidden" class="wrapper"><div class="child"></div></div>
                <div id="clipped" class="wrapper"><div class="child"></div></div>
                <div id="visible" class="wrapper"><div class="child"></div></div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(180.0));

        let find_wrapper = |overflow: &str| {
            layout
                .boxes()
                .into_iter()
                .find(|item| {
                    styles
                        .get(item.node_id)
                        .and_then(|style| style.get("overflow"))
                        == Some(overflow)
                })
                .expect("overflow wrapper should have a layout box")
        };

        let hidden = find_wrapper("hidden");
        let clipped = find_wrapper("clip");
        let visible = find_wrapper("visible");

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let frame = renderer
            .render_with_styles(&layout, &styles, RenderOptions::new(180, 100))
            .unwrap();

        for container in [hidden, clipped] {
            let x = container.border_box.x.floor() as u32;
            let y = container.border_box.y.floor() as u32;

            assert_eq!(
                frame.pixel_at(x + 1, y + 1),
                Some(Rgb::WHITE.packed()),
                "descendant background must respect the rounded overflow corner"
            );
            assert_eq!(
                frame.pixel_at(x + 60, y + 12),
                Some(Rgb::WHITE.packed()),
                "descendant background must not escape the horizontal clip edge"
            );
            assert_eq!(
                frame.pixel_at(x + 20, y + 12),
                Some(Rgb::new(0, 0, 255).packed()),
                "descendant background should remain visible inside the clip"
            );
        }

        let visible_x = visible.border_box.x.floor() as u32;
        let visible_y = visible.border_box.y.floor() as u32;

        assert_eq!(
            frame.pixel_at(visible_x + 1, visible_y + 1),
            Some(Rgb::new(0, 0, 255).packed()),
            "overflow: visible must not apply rounded descendant clipping"
        );
        assert_eq!(
            frame.pixel_at(visible_x + 60, visible_y + 12),
            Some(Rgb::new(0, 0, 255).packed()),
            "overflow: visible must allow descendants beyond the box"
        );
    }

    #[test]
    fn overflow_hidden_clips_text_glyphs_but_visible_does_not() {
        let Some(font_bytes) = system_test_font() else {
            eprintln!("No installed test font; skipping text overflow test.");
            return;
        };

        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  #hidden, #visible {
                    width: 24px;
                    height: 24px;
                    margin: 0;
                    padding: 0;
                    white-space: nowrap;
                    color: #000000;
                  }
                  #hidden { overflow: hidden; }
                  #visible { overflow: visible; }
                </style>
              </head>
              <body>
                <div id="hidden">WWWWWWWWWWWWWWWW</div>
                <div id="visible">WWWWWWWWWWWWWWWW</div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let hidden_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| {
                fragment.text.contains("WWWW")
                    && layout
                        .ancestor_boxes(fragment.node_id)
                        .iter()
                        .any(|ancestor| {
                            styles
                                .get(ancestor.node_id)
                                .and_then(|style| style.get("overflow"))
                                == Some("hidden")
                        })
            })
            .expect("hidden text fragment should exist");

        let visible_fragment = layout
            .fragments()
            .iter()
            .find(|fragment| {
                fragment.text.contains("WWWW")
                    && layout
                        .ancestor_boxes(fragment.node_id)
                        .iter()
                        .any(|ancestor| {
                            styles
                                .get(ancestor.node_id)
                                .and_then(|style| style.get("overflow"))
                                == Some("visible")
                        })
            })
            .expect("visible text fragment should exist");

        let hidden_owner = layout
            .ancestor_boxes(hidden_fragment.node_id)
            .into_iter()
            .find(|ancestor| {
                styles
                    .get(ancestor.node_id)
                    .and_then(|style| style.get("overflow"))
                    == Some("hidden")
            })
            .unwrap();

        let visible_owner = layout
            .ancestor_boxes(visible_fragment.node_id)
            .into_iter()
            .find(|ancestor| {
                styles
                    .get(ancestor.node_id)
                    .and_then(|style| style.get("overflow"))
                    == Some("visible")
            })
            .unwrap();

        assert!(
            hidden_fragment.rect.right() > hidden_owner.padding_box.right() + 30.0,
            "hidden test text must extend beyond its container"
        );
        assert!(
            visible_fragment.rect.right() > visible_owner.padding_box.right() + 30.0,
            "visible test text must extend beyond its container"
        );

        let renderer = Renderer::from_font_bytes(font_bytes).unwrap();
        let frame = renderer
            .render_with_styles(&layout, &styles, RenderOptions::new(200, 100))
            .unwrap();

        let hidden_left = hidden_owner.padding_box.right().ceil() as u32;
        let hidden_top = hidden_fragment.rect.y.floor().max(0.0) as u32;
        let hidden_bottom = hidden_fragment
            .rect
            .bottom()
            .ceil()
            .min(frame.height() as f32) as u32;
        let hidden_right = (hidden_left + 40).min(frame.width());

        let mut hidden_leaks = 0;
        for y in hidden_top..hidden_bottom {
            for x in hidden_left..hidden_right {
                if frame.pixel_at(x, y) != Some(Rgb::WHITE.packed()) {
                    hidden_leaks += 1;
                }
            }
        }

        assert_eq!(
            hidden_leaks, 0,
            "no glyph pixels should appear outside the hidden container"
        );

        let visible_left = visible_owner.padding_box.right().ceil() as u32;
        let visible_top = visible_fragment.rect.y.floor().max(0.0) as u32;
        let visible_bottom = visible_fragment
            .rect
            .bottom()
            .ceil()
            .min(frame.height() as f32) as u32;
        let visible_right = (visible_left + 40).min(frame.width());

        let mut visible_overflow_pixels = 0;
        for y in visible_top..visible_bottom {
            for x in visible_left..visible_right {
                if frame.pixel_at(x, y) != Some(Rgb::WHITE.packed()) {
                    visible_overflow_pixels += 1;
                }
            }
        }

        assert!(
            visible_overflow_pixels > 0,
            "glyph pixels should remain visible beyond an overflow: visible container"
        );
    }

    #[test]
    fn nested_scroll_offset_moves_descendants_and_paints_scrollbar() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  #scroller {
                    width: 80px;
                    height: 30px;
                    margin: 0;
                    padding: 0;
                    overflow: auto;
                    background-color: #ffffff;
                  }
                  .item {
                    width: 80px;
                    height: 24px;
                    margin: 0;
                    padding: 0;
                  }
                  #first { background-color: #ff0000; }
                  #second { background-color: #0000ff; }
                </style>
              </head>
              <body>
                <div id="scroller">
                  <div id="first" class="item"></div>
                  <div id="second" class="item"></div>
                </div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(160.0));

        let container = layout
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.max_scroll_y > 0.0)
            .expect("fixed-height auto-overflow element should be scrollable");

        assert!(
            container.content_height > container.scrollport.height,
            "scroll content should be taller than its scrollport"
        );

        let renderer = Renderer::from_font_bytes(
            system_test_font().expect("system test font should be installed"),
        )
        .unwrap();

        let options = RenderOptions::new(160, 100);
        let unscrolled = renderer
            .render_with_styles(&layout, &styles, options)
            .unwrap();

        let offsets = HashMap::from([(container.node_index, container.max_scroll_y)]);
        let scrolled = renderer
            .render_with_styles_and_scroll_offsets(&layout, &styles, options, &offsets)
            .unwrap();

        let sample_x = container.scrollport.x.floor() as u32 + 10;
        let sample_y = container.scrollport.y.floor() as u32 + 12;

        assert_eq!(
            unscrolled.pixel_at(sample_x, sample_y),
            Some(Rgb::new(255, 0, 0).packed()),
            "the first child should be visible before scrolling"
        );
        assert_eq!(
            scrolled.pixel_at(sample_x, sample_y),
            Some(Rgb::new(0, 0, 255).packed()),
            "the second child should move into view after scrolling"
        );

        let scrollbar_x = container.scrollport.right().floor() as u32 - 5;
        let scrollbar_y = container.scrollport.y.floor() as u32 + 2;
        let mut expected_track = Rgb::new(255, 0, 0).packed();
        blend_pixel(&mut expected_track, Rgb::new(226, 232, 240), 230);
        assert_eq!(
            scrolled.pixel_at(scrollbar_x, scrollbar_y),
            Some(expected_track),
            "translucent scrollbar track should blend over the content"
        );
    }

    #[test]
    fn horizontal_scroll_offset_moves_descendant_background() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  #scroller {
                    width: 40px;
                    height: 40px;
                    margin: 0;
                    padding: 0;
                    overflow-x: auto;
                    overflow-y: hidden;
                    background: white;
                  }
                  #wide {
                    width: 40px;
                    height: 20px;
                    margin-left: 60px;
                    padding: 0;
                    background-color: #0000ff;
                  }
                </style>
              </head>
              <body>
                <div id="scroller"><div id="wide"></div></div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(160.0));
        let container = layout
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.max_scroll_x > 0.0)
            .expect("horizontal overflow should create a scroll range");

        assert!(container.max_scroll_x >= 50.0);

        let renderer = Renderer::from_font_bytes(
            system_test_font().expect("system test font should be installed"),
        )
        .unwrap();

        let options = RenderOptions::new(160, 100);
        let unscrolled = renderer
            .render_with_styles(&layout, &styles, options)
            .unwrap();

        let offsets = HashMap::from([(
            container.node_index,
            ScrollOffset {
                x: container.max_scroll_x,
                y: 0.0,
            },
        )]);
        let scrolled = renderer
            .render_with_styles_and_two_axis_scroll_offsets(&layout, &styles, options, &offsets)
            .unwrap();

        let sample_x = container.scrollport.x.floor() as u32 + 5;
        let sample_y = container.scrollport.y.floor() as u32 + 10;

        assert_eq!(
            unscrolled.pixel_at(sample_x, sample_y),
            Some(Rgb::WHITE.packed()),
            "the child should initially be outside the sample point",
        );
        assert_eq!(
            scrolled.pixel_at(sample_x, sample_y),
            Some(Rgb::new(0, 0, 255).packed()),
            "horizontal scrolling should move the blue child into view",
        );

        let track_x = container.scrollport.x.floor() as u32 + 5;
        let track_y = container.scrollport.bottom().floor() as u32 - 5;
        let mut expected_track = Rgb::WHITE.packed();
        blend_pixel(&mut expected_track, Rgb::new(226, 232, 240), 230);

        assert_eq!(
            scrolled.pixel_at(track_x, track_y),
            Some(expected_track),
            "horizontal scrollbar track should be painted",
        );
    }

    #[test]
    fn single_axis_overflow_clip_preserves_other_axis() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; }
                  #clipper {
                    width: 40px;
                    height: 40px;
                    margin: 0;
                    padding: 0;
                    overflow-x: clip;
                    overflow-y: visible;
                    background-color: #ffffff;
                  }
                  #wide {
                    width: 60px;
                    height: 60px;
                    margin: 0;
                    padding: 0;
                    background-color: #0000ff;
                  }
                </style>
              </head>
              <body>
                <div id="clipper"><div id="wide"></div></div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(120.0));

        let clipper = layout
            .boxes()
            .into_iter()
            .find(|layout_box| {
                styles
                    .get(layout_box.node_id)
                    .is_some_and(|style| style.get("overflow-x") == Some("clip"))
            })
            .expect("one-axis clip container should have a layout box");

        let scrollport = clipper.padding_box;

        let renderer = Renderer::from_font_bytes(
            system_test_font().expect("system test font should be installed"),
        )
        .unwrap();

        let frame = renderer
            .render_with_styles(&layout, &styles, RenderOptions::new(120, 120))
            .unwrap();

        let clipped_x = scrollport.x.floor() as u32 + 50;
        let visible_x = scrollport.x.floor() as u32 + 20;
        let inside_y = scrollport.y.floor() as u32 + 20;
        let overflowing_y = scrollport.y.floor() as u32 + 50;

        assert_eq!(
            frame.pixel_at(clipped_x, inside_y),
            Some(Rgb::WHITE.packed()),
            "overflow-x: clip should prevent horizontal painting outside the clip edge",
        );

        assert_eq!(
            frame.pixel_at(visible_x, overflowing_y),
            Some(Rgb::new(0, 0, 255).packed()),
            "overflow-y: visible should allow vertical painting outside the clip edge",
        );
    }
}
