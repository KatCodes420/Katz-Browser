// Pure pixel composition for frames received from the isolated renderer.

use super::{
    BrowserToolbar, TOOLBAR_BACKGROUND, TOOLBAR_HEIGHT_PX, TOOLBAR_MUTED, TOOLBAR_TEXT, UiRect,
    draw_toolbar, draw_ui_text, fill_ui_rect, scale_pixels_bilinear,
};
use fontdue::Font as UiFont;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RendererPageCompositionError {
    FrameDimensionsOverflow,
    PageDimensionsOverflow,
    PageScalingFailed,
}

pub(super) fn compose_isolated_page_pixels(
    frame_pixels: &[u32],
    frame_width: u32,
    frame_height: u32,
    render_width: u32,
    render_height: u32,
) -> Result<Vec<u32>, RendererPageCompositionError> {
    let Some(pixel_count) = (render_width as usize).checked_mul(render_height as usize) else {
        return Err(RendererPageCompositionError::FrameDimensionsOverflow);
    };

    let page_height = render_height.saturating_sub(TOOLBAR_HEIGHT_PX).max(1);
    let Some(page_count) = (render_width as usize).checked_mul(page_height as usize) else {
        return Err(RendererPageCompositionError::PageDimensionsOverflow);
    };

    let mut page_pixels = vec![0u32; page_count];
    if !scale_pixels_bilinear(
        frame_pixels,
        frame_width,
        frame_height,
        &mut page_pixels,
        render_width,
        page_height,
    ) {
        return Err(RendererPageCompositionError::PageScalingFailed);
    }

    let mut composed = vec![TOOLBAR_BACKGROUND; pixel_count];
    let row_width = render_width as usize;
    let toolbar_offset = TOOLBAR_HEIGHT_PX.min(render_height) as usize;

    for (row, page_row) in page_pixels.chunks_exact(row_width).enumerate() {
        let y = toolbar_offset + row;
        if y >= render_height as usize {
            break;
        }

        let start = y * row_width;
        let end = start + page_row.len();
        if end <= composed.len() {
            composed[start..end].copy_from_slice(page_row);
        }
    }

    Ok(composed)
}

pub(super) fn compose_renderer_failure_pixels(
    font: &UiFont,
    toolbar: &BrowserToolbar,
    width: u32,
    height: u32,
    can_go_back: bool,
    can_go_forward: bool,
) -> Option<Vec<u32>> {
    let pixel_count = (width as usize).checked_mul(height as usize)?;

    let mut composed = vec![0x00F5_F6F8; pixel_count];
    let page_top = TOOLBAR_HEIGHT_PX.min(height);
    let page_height = height.saturating_sub(page_top);

    fill_ui_rect(
        &mut composed,
        width,
        height,
        UiRect {
            x: 0,
            y: page_top,
            width,
            height: page_height,
        },
        0x00F5_F6F8,
    );

    let text_width = width.saturating_sub(56) as f32;
    draw_ui_text(
        font,
        &mut composed,
        width,
        height,
        "The isolated renderer stopped unexpectedly.",
        28.0,
        (page_top + 54) as f32,
        20.0,
        text_width,
        TOOLBAR_TEXT,
    );
    draw_ui_text(
        font,
        &mut composed,
        width,
        height,
        "Use Reload to restart this page, or enter another address.",
        28.0,
        (page_top + 92) as f32,
        14.0,
        text_width,
        TOOLBAR_MUTED,
    );

    draw_toolbar(
        font,
        toolbar,
        &mut composed,
        width,
        height,
        can_go_back,
        can_go_forward,
    );

    Some(composed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fontdue::FontSettings;

    #[test]
    fn places_renderer_pixels_below_the_toolbar() {
        let source = vec![0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0x00ff_ffff];

        let composed =
            compose_isolated_page_pixels(&source, 2, 2, 2, TOOLBAR_HEIGHT_PX + 2).unwrap();

        let toolbar_pixels = (2 * TOOLBAR_HEIGHT_PX) as usize;
        assert!(
            composed[..toolbar_pixels]
                .iter()
                .all(|pixel| *pixel == TOOLBAR_BACKGROUND)
        );
        assert_eq!(&composed[toolbar_pixels..], source.as_slice());
    }

    #[test]
    fn composes_renderer_failure_page_and_toolbar() {
        let font = UiFont::from_bytes(
            &include_bytes!("../../katz-image/assets/DejaVuSans.ttf")[..],
            FontSettings::default(),
        )
        .expect("test font should load");

        let toolbar = BrowserToolbar {
            address: "https://example.com".to_owned(),
            page_title: "Renderer stopped".to_owned(),
            address_focused: false,
            select_all: false,
            cursor: 0,
        };

        let width = 160;
        let height = 240;
        let pixels = compose_renderer_failure_pixels(&font, &toolbar, width, height, true, false)
            .expect("valid failure-page dimensions should compose");

        assert_eq!(pixels.len(), width as usize * height as usize);
        assert_eq!(
            pixels[(height as usize - 1) * width as usize + width as usize - 1],
            0x00F5_F6F8
        );
    }

    #[test]
    fn rejects_invalid_renderer_frame_buffer() {
        let result = compose_isolated_page_pixels(
            &[0x0011_2233, 0x0044_5566, 0x0077_8899],
            2,
            2,
            2,
            TOOLBAR_HEIGHT_PX + 2,
        );

        assert_eq!(result, Err(RendererPageCompositionError::PageScalingFailed));
    }
}
