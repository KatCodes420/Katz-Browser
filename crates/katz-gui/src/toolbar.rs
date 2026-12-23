use fontdue::Font as UiFont;

pub(super) const TOOLBAR_HEIGHT: f32 = 84.0;
pub(super) const TOOLBAR_HEIGHT_PX: u32 = 84;

pub(super) const TOOLBAR_BACKGROUND: u32 = 0x0018202b;
pub(super) const TOOLBAR_BUTTON: u32 = 0x00303d4d;
pub(super) const TOOLBAR_BUTTON_DISABLED: u32 = 0x00232c37;
pub(super) const TOOLBAR_INPUT: u32 = 0x000e151e;
pub(super) const TOOLBAR_TEXT: u32 = 0x00e7edf5;
pub(super) const TOOLBAR_MUTED: u32 = 0x009eacbd;
pub(super) const TOOLBAR_BORDER: u32 = 0x00465365;
pub(super) const TOOLBAR_ACCENT: u32 = 0x004b9cff;

#[derive(Clone, Copy, Debug)]
pub(super) struct UiRect {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl UiRect {
    pub(super) fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x as f64
            && y >= self.y as f64
            && x < self.x.saturating_add(self.width) as f64
            && y < self.y.saturating_add(self.height) as f64
    }
}

pub(super) struct ToolbarGeometry {
    pub(super) back: UiRect,
    pub(super) forward: UiRect,
    pub(super) reload: UiRect,
    pub(super) address: UiRect,
    pub(super) go: UiRect,
}

pub(super) fn toolbar_geometry(width: u32) -> ToolbarGeometry {
    let button_y = 8;
    let button_width = 34;
    let button_height = 36;
    let gap = 6;
    let margin = 8;

    let back = UiRect {
        x: margin,
        y: button_y,
        width: button_width,
        height: button_height,
    };

    let forward = UiRect {
        x: margin + button_width + gap,
        ..back
    };

    let reload = UiRect {
        x: margin + (button_width + gap) * 2,
        ..back
    };

    let go_width = 42;
    let go_x = width.saturating_sub(margin + go_width);
    let address_x = margin + (button_width + gap) * 3;

    let address = UiRect {
        x: address_x,
        y: button_y,
        width: go_x.saturating_sub(address_x + gap),
        height: button_height,
    };

    let go = UiRect {
        x: go_x,
        y: button_y,
        width: go_width,
        height: button_height,
    };

    ToolbarGeometry {
        back,
        forward,
        reload,
        address,
        go,
    }
}

pub(super) struct BrowserToolbar {
    pub(super) address: String,
    pub(super) page_title: String,
    pub(super) address_focused: bool,
    pub(super) select_all: bool,
    pub(super) cursor: usize,
}

impl BrowserToolbar {
    pub(super) fn new(address: String, page_title: String) -> Self {
        let cursor = address.len();

        Self {
            address,
            page_title,
            address_focused: false,
            select_all: false,
            cursor,
        }
    }
}

pub(super) fn fill_ui_rect(pixels: &mut [u32], width: u32, height: u32, rect: UiRect, color: u32) {
    if width == 0 || height == 0 || rect.width == 0 || rect.height == 0 {
        return;
    }

    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);

    for y in top..bottom {
        let start = y as usize * width as usize + left as usize;
        let end = y as usize * width as usize + right as usize;

        if start <= end && end <= pixels.len() {
            pixels[start..end].fill(color);
        }
    }
}

pub(super) fn blend_ui_rect(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    rect: UiRect,
    color: u32,
    alpha: u8,
) {
    if width == 0 || height == 0 || rect.width == 0 || rect.height == 0 {
        return;
    }

    let left = rect.x.min(width);
    let right = rect.x.saturating_add(rect.width).min(width);
    let top = rect.y.min(height);
    let bottom = rect.y.saturating_add(rect.height).min(height);

    for y in top..bottom {
        for x in left..right {
            let index = y as usize * width as usize + x as usize;
            if let Some(pixel) = pixels.get_mut(index) {
                blend_ui_pixel(pixel, color, alpha);
            }
        }
    }
}

pub(super) fn stroke_ui_rect(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    rect: UiRect,
    color: u32,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }

    fill_ui_rect(pixels, width, height, UiRect { height: 1, ..rect }, color);
    fill_ui_rect(
        pixels,
        width,
        height,
        UiRect {
            y: rect.y.saturating_add(rect.height).saturating_sub(1),
            height: 1,
            ..rect
        },
        color,
    );
    fill_ui_rect(pixels, width, height, UiRect { width: 1, ..rect }, color);
    fill_ui_rect(
        pixels,
        width,
        height,
        UiRect {
            x: rect.x.saturating_add(rect.width).saturating_sub(1),
            width: 1,
            ..rect
        },
        color,
    );
}

pub(super) fn blend_ui_pixel(destination: &mut u32, color: u32, alpha: u8) {
    let alpha = u32::from(alpha);
    let inverse = 255 - alpha;
    let old = *destination;

    let red = ((((color >> 16) & 0xff) * alpha + ((old >> 16) & 0xff) * inverse) / 255) & 0xff;

    let green = ((((color >> 8) & 0xff) * alpha + ((old >> 8) & 0xff) * inverse) / 255) & 0xff;

    let blue = (((color & 0xff) * alpha + (old & 0xff) * inverse) / 255) & 0xff;

    *destination = (red << 16) | (green << 8) | blue;
}

// This raster helper keeps its font, pixel buffer, dimensions and text style explicit.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_ui_text(
    font: &UiFont,
    pixels: &mut [u32],
    width: u32,
    height: u32,
    text: &str,
    x: f32,
    baseline: f32,
    font_size: f32,
    max_width: f32,
    color: u32,
) -> f32 {
    let start_x = x;
    let limit_x = x + max_width;
    let mut cursor_x = x;

    for character in text.chars() {
        let (metrics, bitmap) = font.rasterize(character, font_size);

        if cursor_x >= limit_x {
            break;
        }

        let origin_x = cursor_x.round() as i32 + metrics.xmin;
        let origin_y = baseline.round() as i32 - metrics.ymin - metrics.height as i32;

        for glyph_y in 0..metrics.height {
            let target_y = origin_y + glyph_y as i32;

            if target_y < 0 || target_y >= height as i32 {
                continue;
            }

            for glyph_x in 0..metrics.width {
                let target_x = origin_x + glyph_x as i32;

                if target_x < start_x.floor() as i32
                    || target_x >= limit_x.ceil() as i32
                    || target_x < 0
                    || target_x >= width as i32
                {
                    continue;
                }

                let alpha = bitmap[glyph_y * metrics.width + glyph_x];

                if alpha == 0 {
                    continue;
                }

                let index = target_y as usize * width as usize + target_x as usize;

                if let Some(pixel) = pixels.get_mut(index) {
                    blend_ui_pixel(pixel, color, alpha);
                }
            }
        }

        cursor_x += metrics.advance_width;
    }

    cursor_x
}

pub(super) fn measure_ui_text(font: &UiFont, text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|character| font.rasterize(character, font_size).0.advance_width)
        .sum()
}

pub(super) fn draw_toolbar(
    font: &UiFont,
    toolbar: &BrowserToolbar,
    pixels: &mut [u32],
    width: u32,
    height: u32,
    can_go_back: bool,
    can_go_forward: bool,
) {
    fill_ui_rect(
        pixels,
        width,
        height,
        UiRect {
            x: 0,
            y: 0,
            width,
            height: TOOLBAR_HEIGHT_PX,
        },
        TOOLBAR_BACKGROUND,
    );

    let geometry = toolbar_geometry(width);

    for (rect, enabled, label) in [
        (geometry.back, can_go_back, "<"),
        (geometry.forward, can_go_forward, ">"),
        (geometry.reload, true, "R"),
    ] {
        let background = if enabled {
            TOOLBAR_BUTTON
        } else {
            TOOLBAR_BUTTON_DISABLED
        };

        fill_ui_rect(pixels, width, height, rect, background);
        stroke_ui_rect(pixels, width, height, rect, TOOLBAR_BORDER);

        let text_width = measure_ui_text(font, label, 17.0);
        let text_x = rect.x as f32 + (rect.width as f32 - text_width) / 2.0;

        draw_ui_text(
            font,
            pixels,
            width,
            height,
            label,
            text_x,
            32.0,
            17.0,
            rect.width as f32,
            TOOLBAR_TEXT,
        );
    }

    fill_ui_rect(pixels, width, height, geometry.address, TOOLBAR_INPUT);

    stroke_ui_rect(
        pixels,
        width,
        height,
        geometry.address,
        if toolbar.address_focused {
            TOOLBAR_ACCENT
        } else {
            TOOLBAR_BORDER
        },
    );

    let text_x = geometry.address.x as f32 + 9.0;
    let text_limit = geometry.address.width.saturating_sub(18) as f32;

    draw_ui_text(
        font,
        pixels,
        width,
        height,
        &toolbar.address,
        text_x,
        31.0,
        14.0,
        text_limit,
        TOOLBAR_TEXT,
    );

    if toolbar.address_focused && !toolbar.select_all {
        let cursor = toolbar.cursor.min(toolbar.address.len());
        let prefix = toolbar.address.get(..cursor).unwrap_or("");
        let cursor_x = (text_x + measure_ui_text(font, prefix, 14.0))
            .round()
            .max(geometry.address.x as f32 + 3.0) as u32;

        fill_ui_rect(
            pixels,
            width,
            height,
            UiRect {
                x: cursor_x,
                y: geometry.address.y + 9,
                width: 1,
                height: 18,
            },
            TOOLBAR_TEXT,
        );
    }

    fill_ui_rect(pixels, width, height, geometry.go, TOOLBAR_BUTTON);
    stroke_ui_rect(pixels, width, height, geometry.go, TOOLBAR_BORDER);

    draw_ui_text(
        font,
        pixels,
        width,
        height,
        "Go",
        geometry.go.x as f32 + 10.0,
        31.0,
        13.0,
        geometry.go.width as f32,
        TOOLBAR_TEXT,
    );

    fill_ui_rect(
        pixels,
        width,
        height,
        UiRect {
            x: 0,
            y: TOOLBAR_HEIGHT_PX - 1,
            width,
            height: 1,
        },
        TOOLBAR_BORDER,
    );

    let page_label = if toolbar.page_title.is_empty() {
        "New page"
    } else {
        &toolbar.page_title
    };

    draw_ui_text(
        font,
        pixels,
        width,
        height,
        page_label,
        12.0,
        72.0,
        12.0,
        width.saturating_sub(24) as f32,
        TOOLBAR_MUTED,
    );
}
