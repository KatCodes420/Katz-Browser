use std::collections::HashMap;

use katz_css::{ComputedStyle, ComputedStyles};
use katz_layout::{Edges, LayoutBox, LayoutFragment, LayoutTree, Rect};

use super::{RenderedFrame, Rgb, ScrollOffset, blend_pixel};

pub(super) fn text_color(style: &ComputedStyle) -> Option<Rgb> {
    style
        .get("color")
        .and_then(parse_css_color)
        .map(|(color, _)| color)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ClipRegion {
    rect: Rect,
    radii: [f32; 4],
    clip_x: bool,
    clip_y: bool,
}

pub(super) fn overflow_clips_for_box(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    layout_box: &LayoutBox,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> Vec<ClipRegion> {
    overflow_clips_for_ancestors(
        layout,
        layout.ancestor_boxes(layout_box.node_id),
        styles,
        page_scroll_y,
        scroll_offsets,
    )
}

pub(super) fn overflow_clips_for_fragment(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    fragment: &LayoutFragment,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> Vec<ClipRegion> {
    overflow_clips_for_ancestors(
        layout,
        layout.ancestor_boxes(fragment.node_id),
        styles,
        page_scroll_y,
        scroll_offsets,
    )
}

fn screen_scroll_for_box(
    layout: &LayoutTree,
    layout_box: &LayoutBox,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> ScrollOffset {
    let mut total = ScrollOffset {
        x: 0.0,
        y: page_scroll_y,
    };

    for ancestor in layout.ancestor_boxes(layout_box.node_id) {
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

fn overflow_clips_for_ancestors<'a>(
    layout: &LayoutTree,
    ancestors: impl IntoIterator<Item = &'a LayoutBox>,
    styles: &ComputedStyles,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> Vec<ClipRegion> {
    let mut clips = Vec::new();

    for ancestor in ancestors {
        let Some(style) = styles.get(ancestor.node_id) else {
            continue;
        };

        let (overflow_x, overflow_y) = style.overflow_axes();
        let clips_overflow =
            |value: &str| matches!(value, "hidden" | "clip" | "auto" | "scroll" | "overlay");

        let clip_x = clips_overflow(&overflow_x);
        let clip_y = clips_overflow(&overflow_y);

        if !clip_x && !clip_y {
            continue;
        }

        if ancestor.display.eq_ignore_ascii_case("inline") {
            continue;
        }

        let outer_radii = border_radii(style, ancestor.border_box);
        let radii = [
            (outer_radii[0] - ancestor.border.left.max(ancestor.border.top)).max(0.0),
            (outer_radii[1] - ancestor.border.right.max(ancestor.border.top)).max(0.0),
            (outer_radii[2] - ancestor.border.right.max(ancestor.border.bottom)).max(0.0),
            (outer_radii[3] - ancestor.border.left.max(ancestor.border.bottom)).max(0.0),
        ];

        let clip_scroll = screen_scroll_for_box(layout, ancestor, page_scroll_y, scroll_offsets);

        let rect = Rect {
            x: ancestor.padding_box.x - clip_scroll.x,
            y: ancestor.padding_box.y - clip_scroll.y,
            ..ancestor.padding_box
        };

        clips.push(ClipRegion {
            rect,
            radii,
            clip_x,
            clip_y,
        });
    }

    clips
}

pub(super) fn paint_scrollbars(
    frame: &mut RenderedFrame,
    layout: &LayoutTree,
    styles: &ComputedStyles,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) {
    for container in layout.scroll_containers(styles) {
        let vertical = container.max_scroll_y > 0.0;
        let horizontal = container.max_scroll_x > 0.0;

        if (!vertical && !horizontal)
            || container.scrollport.width <= 0.0
            || container.scrollport.height <= 0.0
        {
            continue;
        }

        let Some(layout_box) = layout
            .boxes()
            .into_iter()
            .find(|item| item.node_id.index() == container.node_index)
        else {
            continue;
        };
        let Some(style) = styles.get(layout_box.node_id) else {
            continue;
        };

        let screen_scroll =
            screen_scroll_for_box(layout, layout_box, page_scroll_y, scroll_offsets);
        let scrollport = Rect {
            x: container.scrollport.x - screen_scroll.x,
            y: container.scrollport.y - screen_scroll.y,
            ..container.scrollport
        };

        let mut clips =
            overflow_clips_for_box(layout, styles, layout_box, page_scroll_y, scroll_offsets);

        let outer_radii = border_radii(style, layout_box.border_box);
        let own_radii = [
            (outer_radii[0] - layout_box.border.left.max(layout_box.border.top)).max(0.0),
            (outer_radii[1] - layout_box.border.right.max(layout_box.border.top)).max(0.0),
            (outer_radii[2] - layout_box.border.right.max(layout_box.border.bottom)).max(0.0),
            (outer_radii[3] - layout_box.border.left.max(layout_box.border.bottom)).max(0.0),
        ];
        clips.push(ClipRegion {
            rect: scrollport,
            radii: own_radii,
            clip_x: true,
            clip_y: true,
        });

        let current = scroll_offsets
            .get(&container.node_index)
            .copied()
            .unwrap_or_default();

        if vertical && scrollport.width >= 12.0 && container.content_height.is_finite() {
            let track = Rect {
                x: scrollport.right() - 8.0,
                y: scrollport.y,
                width: 6.0,
                height: (scrollport.height - if horizontal { 8.0 } else { 0.0 }).max(0.0),
            };

            if track.height > 0.0 && container.content_height > 0.0 {
                let thumb_height = (track.height * track.height / container.content_height)
                    .max(track.height.min(18.0))
                    .min(track.height);
                let travel = (track.height - thumb_height).max(0.0);
                let offset = if current.y.is_finite() {
                    current.y.clamp(0.0, container.max_scroll_y)
                } else {
                    0.0
                };
                let position = (offset / container.max_scroll_y).clamp(0.0, 1.0);
                let thumb = Rect {
                    y: track.y + travel * position,
                    height: thumb_height,
                    ..track
                };

                fill_rounded_rect(frame, track, [3.0; 4], Rgb::new(226, 232, 240), 230, &clips);
                fill_rounded_rect(frame, thumb, [3.0; 4], Rgb::new(100, 116, 139), 245, &clips);
            }
        }

        if horizontal && scrollport.height >= 12.0 && container.content_width.is_finite() {
            let track = Rect {
                x: scrollport.x,
                y: scrollport.bottom() - 8.0,
                width: (scrollport.width - if vertical { 8.0 } else { 0.0 }).max(0.0),
                height: 6.0,
            };

            if track.width > 0.0 && container.content_width > 0.0 {
                let thumb_width = (track.width * track.width / container.content_width)
                    .max(track.width.min(18.0))
                    .min(track.width);
                let travel = (track.width - thumb_width).max(0.0);
                let offset = if current.x.is_finite() {
                    current.x.clamp(0.0, container.max_scroll_x)
                } else {
                    0.0
                };
                let position = (offset / container.max_scroll_x).clamp(0.0, 1.0);
                let thumb = Rect {
                    x: track.x + travel * position,
                    width: thumb_width,
                    ..track
                };

                fill_rounded_rect(frame, track, [3.0; 4], Rgb::new(226, 232, 240), 230, &clips);
                fill_rounded_rect(frame, thumb, [3.0; 4], Rgb::new(100, 116, 139), 245, &clips);
            }
        }
    }
}

pub(super) fn point_passes_clips(clips: &[ClipRegion], x: f32, y: f32) -> bool {
    clips.iter().all(|clip| {
        let inside_x = !clip.clip_x || (x >= clip.rect.x && x < clip.rect.right());
        let inside_y = !clip.clip_y || (y >= clip.rect.y && y < clip.rect.bottom());

        let inside_rounded_edge =
            !(clip.clip_x && clip.clip_y) || rounded_contains(x, y, clip.rect, clip.radii);

        inside_x && inside_y && inside_rounded_edge
    })
}

pub(super) fn paint_layout_box(
    frame: &mut RenderedFrame,
    layout_box: &LayoutBox,
    style: &ComputedStyle,
    scroll_offset: ScrollOffset,
    clips: &[ClipRegion],
) {
    if !layout_box.visible {
        return;
    }

    let current_color = text_color(style).unwrap_or(Rgb::BLACK);
    let background = style
        .get("background-color")
        .and_then(|value| parse_color_or_current(value, current_color))
        .or_else(|| style.get("background").and_then(extract_color));

    let mut fragments = layout_box.fragments.clone();
    if fragments.is_empty() {
        fragments.push(layout_box.border_box);
    }

    for (index, rect) in fragments.iter().copied().enumerate() {
        let screen = Rect {
            x: rect.x - scroll_offset.x,
            y: rect.y - scroll_offset.y,
            ..rect
        };
        let radii = border_radii(style, rect);

        if let Some((color, alpha)) = background {
            fill_rounded_rect(frame, screen, radii, color, alpha, clips);
        }

        let mut widths = layout_box.border;
        if layout_box.display.eq_ignore_ascii_case("inline") {
            if index > 0 {
                widths.left = 0.0;
            }
            if index + 1 < fragments.len() {
                widths.right = 0.0;
            }
        }

        let sides = [
            border_stroke(style, "top", 0, widths.top, current_color),
            border_stroke(style, "right", 1, widths.right, current_color),
            border_stroke(style, "bottom", 2, widths.bottom, current_color),
            border_stroke(style, "left", 3, widths.left, current_color),
        ];

        if sides.iter().any(Option::is_some) {
            draw_rounded_border(frame, screen, radii, widths, sides, clips);
        }
    }
}

#[derive(Clone, Copy)]
struct BorderStroke {
    color: Rgb,
    alpha: u8,
}

fn border_stroke(
    style: &ComputedStyle,
    side: &str,
    index: usize,
    width: f32,
    current_color: Rgb,
) -> Option<BorderStroke> {
    if !width.is_finite() || width <= 0.0 {
        return None;
    }

    let style_value = side_border_style(style, side, index)?;
    if !style_value.eq_ignore_ascii_case("solid") {
        return None;
    }

    let side_color = format!("border-{side}-color");
    let side_shorthand = format!("border-{side}");

    let color = style
        .get(&side_color)
        .and_then(|value| parse_color_or_current(value, current_color))
        .or_else(|| {
            style
                .get("border-color")
                .and_then(|value| quad_token(value, index))
                .and_then(|value| parse_color_or_current(value, current_color))
        })
        .or_else(|| style.get(&side_shorthand).and_then(extract_color))
        .or_else(|| style.get("border").and_then(extract_color))
        .unwrap_or((current_color, 255));

    Some(BorderStroke {
        color: color.0,
        alpha: color.1,
    })
}

fn side_border_style(style: &ComputedStyle, side: &str, index: usize) -> Option<String> {
    let side_property = format!("border-{side}-style");
    if let Some(value) = style.get(&side_property) {
        return Some(value.trim().to_ascii_lowercase());
    }

    if let Some(value) = style.get("border-style") {
        return quad_token(value, index).map(str::to_ascii_lowercase);
    }

    let side_shorthand = format!("border-{side}");
    if let Some(value) = style.get(&side_shorthand) {
        if let Some(token) = find_border_style_token(value) {
            return Some(token.to_ascii_lowercase());
        }
    }

    style
        .get("border")
        .and_then(find_border_style_token)
        .map(str::to_ascii_lowercase)
}

fn find_border_style_token(value: &str) -> Option<&str> {
    value.split_ascii_whitespace().find(|token| {
        matches!(
            token.to_ascii_lowercase().as_str(),
            "none"
                | "hidden"
                | "solid"
                | "dashed"
                | "dotted"
                | "double"
                | "groove"
                | "ridge"
                | "inset"
                | "outset"
        )
    })
}

fn quad_token(value: &str, index: usize) -> Option<&str> {
    let values = value.split_ascii_whitespace().collect::<Vec<_>>();
    match values.as_slice() {
        [] => None,
        [one] => Some(*one),
        [top_bottom, right_left] => Some(if index % 2 == 0 {
            *top_bottom
        } else {
            *right_left
        }),
        [top, right_left, bottom] => Some(match index {
            0 => *top,
            1 | 3 => *right_left,
            _ => *bottom,
        }),
        [top, right, bottom, left, ..] => Some(match index {
            0 => *top,
            1 => *right,
            2 => *bottom,
            _ => *left,
        }),
    }
}

fn border_radii(style: &ComputedStyle, rect: Rect) -> [f32; 4] {
    let reference = rect.width.min(rect.height).max(0.0);
    let shorthand = style
        .get("border-radius")
        .unwrap_or("")
        .split('/')
        .next()
        .unwrap_or("");

    let values = shorthand
        .split_ascii_whitespace()
        .filter_map(|value| parse_radius(value, reference))
        .collect::<Vec<_>>();

    let mut radii = match values.as_slice() {
        [] => [0.0; 4],
        [one] => [*one; 4],
        [top_left_bottom_right, top_right_bottom_left] => [
            *top_left_bottom_right,
            *top_right_bottom_left,
            *top_left_bottom_right,
            *top_right_bottom_left,
        ],
        [top_left, top_right_bottom_left, bottom_right] => [
            *top_left,
            *top_right_bottom_left,
            *bottom_right,
            *top_right_bottom_left,
        ],
        [top_left, top_right, bottom_right, bottom_left, ..] => {
            [*top_left, *top_right, *bottom_right, *bottom_left]
        }
    };

    let properties = [
        "border-top-left-radius",
        "border-top-right-radius",
        "border-bottom-right-radius",
        "border-bottom-left-radius",
    ];

    for (index, property) in properties.iter().enumerate() {
        if let Some(value) = style.get(property) {
            if let Some(radius) = parse_radius(value, reference) {
                radii[index] = radius;
            }
        }
    }

    let maximum = reference * 0.5;
    for radius in &mut radii {
        *radius = radius.clamp(0.0, maximum);
    }
    radii
}

fn parse_radius(value: &str, reference: f32) -> Option<f32> {
    let token = value.split_ascii_whitespace().next()?;
    let token = token.trim().to_ascii_lowercase();

    let result = if let Some(number) = token.strip_suffix('%') {
        number.trim().parse::<f32>().ok()? * reference / 100.0
    } else if let Some(number) = token.strip_suffix("px") {
        number.trim().parse::<f32>().ok()?
    } else {
        token.parse::<f32>().ok()?
    };

    (result.is_finite() && result >= 0.0).then_some(result)
}

pub(super) fn paint_focus_outline(
    frame: &mut RenderedFrame,
    layout: &LayoutTree,
    styles: &ComputedStyles,
    node_index: usize,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) {
    let Some(layout_box) = layout
        .boxes()
        .into_iter()
        .find(|item| item.node_id.index() == node_index)
    else {
        return;
    };

    if !layout_box.visible {
        return;
    }

    let Some(style) = styles.get(layout_box.node_id) else {
        return;
    };

    let scroll = screen_scroll_for_box(layout, layout_box, page_scroll_y, scroll_offsets);
    let clips = overflow_clips_for_box(layout, styles, layout_box, page_scroll_y, scroll_offsets);

    let mut fragments = layout_box.fragments.clone();
    if fragments.is_empty() {
        fragments.push(layout_box.border_box);
    }

    let color = Rgb::new(37, 99, 235);

    for rect in fragments {
        if !rect.x.is_finite()
            || !rect.y.is_finite()
            || !rect.width.is_finite()
            || !rect.height.is_finite()
            || rect.width <= 0.0
            || rect.height <= 0.0
        {
            continue;
        }

        let screen = Rect {
            x: rect.x - scroll.x,
            y: rect.y - scroll.y,
            ..rect
        };

        // A 2px blue ring with a 2px gap around the focused element.
        let outer = Rect {
            x: screen.x - 4.0,
            y: screen.y - 4.0,
            width: screen.width + 8.0,
            height: screen.height + 8.0,
        };

        let inner = Rect {
            x: screen.x - 2.0,
            y: screen.y - 2.0,
            width: screen.width + 4.0,
            height: screen.height + 4.0,
        };

        let radii = border_radii(style, rect);
        let outer_radii = radii.map(|radius| radius + 4.0);
        let inner_radii = radii.map(|radius| radius + 2.0);

        draw_focus_ring(frame, outer, inner, outer_radii, inner_radii, color, &clips);
    }
}

fn draw_focus_ring(
    frame: &mut RenderedFrame,
    outer: Rect,
    inner: Rect,
    outer_radii: [f32; 4],
    inner_radii: [f32; 4],
    color: Rgb,
    clips: &[ClipRegion],
) {
    let Some((left, top, right, bottom)) = clipped_bounds(frame, outer) else {
        return;
    };

    for y in top..bottom {
        for x in left..right {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            if !rounded_contains(px, py, outer, outer_radii)
                || rounded_contains(px, py, inner, inner_radii)
                || !point_passes_clips(clips, px, py)
            {
                continue;
            }

            let index = y as usize * frame.width as usize + x as usize;
            blend_pixel(&mut frame.pixels[index], color, 255);
        }
    }
}

fn fill_rounded_rect(
    frame: &mut RenderedFrame,
    rect: Rect,
    radii: [f32; 4],
    color: Rgb,
    alpha: u8,
    clips: &[ClipRegion],
) {
    if alpha == 0 {
        return;
    }

    let Some((left, top, right, bottom)) = clipped_bounds(frame, rect) else {
        return;
    };

    for y in top..bottom {
        for x in left..right {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            if rounded_contains(px, py, rect, radii) && point_passes_clips(clips, px, py) {
                let index = y as usize * frame.width as usize + x as usize;
                blend_pixel(&mut frame.pixels[index], color, alpha);
            }
        }
    }
}

fn draw_rounded_border(
    frame: &mut RenderedFrame,
    rect: Rect,
    radii: [f32; 4],
    widths: Edges,
    sides: [Option<BorderStroke>; 4],
    clips: &[ClipRegion],
) {
    let inner = Rect {
        x: rect.x + widths.left,
        y: rect.y + widths.top,
        width: (rect.width - widths.left - widths.right).max(0.0),
        height: (rect.height - widths.top - widths.bottom).max(0.0),
    };

    let inner_radii = [
        (radii[0] - widths.left.max(widths.top)).max(0.0),
        (radii[1] - widths.right.max(widths.top)).max(0.0),
        (radii[2] - widths.right.max(widths.bottom)).max(0.0),
        (radii[3] - widths.left.max(widths.bottom)).max(0.0),
    ];

    let Some((left, top, right, bottom)) = clipped_bounds(frame, rect) else {
        return;
    };

    for y in top..bottom {
        for x in left..right {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            if !rounded_contains(px, py, rect, radii)
                || rounded_contains(px, py, inner, inner_radii)
                || !point_passes_clips(clips, px, py)
            {
                continue;
            }

            let distances = [
                py - rect.y,
                rect.right() - px,
                rect.bottom() - py,
                px - rect.x,
            ];
            let side = distances
                .iter()
                .enumerate()
                .min_by(|left, right| left.1.total_cmp(right.1))
                .map(|(index, _)| index);

            let Some(stroke) = side.and_then(|index| sides[index]) else {
                continue;
            };

            let index = y as usize * frame.width as usize + x as usize;
            blend_pixel(&mut frame.pixels[index], stroke.color, stroke.alpha);
        }
    }
}

fn clipped_bounds(frame: &RenderedFrame, rect: Rect) -> Option<(u32, u32, u32, u32)> {
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
        || rect.width <= 0.0
        || rect.height <= 0.0
    {
        return None;
    }

    let left = rect.x.floor().max(0.0).min(frame.width as f32) as u32;
    let top = rect.y.floor().max(0.0).min(frame.height as f32) as u32;
    let right = rect.right().ceil().max(0.0).min(frame.width as f32) as u32;
    let bottom = rect.bottom().ceil().max(0.0).min(frame.height as f32) as u32;

    (left < right && top < bottom).then_some((left, top, right, bottom))
}

fn rounded_contains(x: f32, y: f32, rect: Rect, radii: [f32; 4]) -> bool {
    if rect.width <= 0.0
        || rect.height <= 0.0
        || x < rect.x
        || y < rect.y
        || x >= rect.right()
        || y >= rect.bottom()
    {
        return false;
    }

    let right = rect.right();
    let bottom = rect.bottom();

    let corner = if radii[0] > 0.0 && x < rect.x + radii[0] && y < rect.y + radii[0] {
        Some((rect.x + radii[0], rect.y + radii[0], radii[0]))
    } else if radii[1] > 0.0 && x > right - radii[1] && y < rect.y + radii[1] {
        Some((right - radii[1], rect.y + radii[1], radii[1]))
    } else if radii[2] > 0.0 && x > right - radii[2] && y > bottom - radii[2] {
        Some((right - radii[2], bottom - radii[2], radii[2]))
    } else if radii[3] > 0.0 && x < rect.x + radii[3] && y > bottom - radii[3] {
        Some((rect.x + radii[3], bottom - radii[3], radii[3]))
    } else {
        None
    };

    let Some((center_x, center_y, radius)) = corner else {
        return true;
    };

    let dx = x - center_x;
    let dy = y - center_y;
    dx * dx + dy * dy <= radius * radius
}

fn parse_color_or_current(value: &str, current: Rgb) -> Option<(Rgb, u8)> {
    if value.trim().eq_ignore_ascii_case("currentcolor") {
        Some((current, 255))
    } else {
        extract_color(value)
    }
}

fn extract_color(value: &str) -> Option<(Rgb, u8)> {
    if let Some(color) = parse_css_color(value) {
        return Some(color);
    }

    let lower = value.to_ascii_lowercase();
    for function in ["rgba(", "rgb("] {
        if let Some(start) = lower.find(function) {
            if let Some(relative_end) = lower[start..].find(')') {
                let end = start + relative_end + 1;
                if let Some(color) = parse_css_color(&value[start..end]) {
                    return Some(color);
                }
            }
        }
    }

    value.split_ascii_whitespace().find_map(parse_css_color)
}

fn parse_css_color(value: &str) -> Option<(Rgb, u8)> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();

    if lower == "transparent" {
        return Some((Rgb::BLACK, 0));
    }

    if let Some(hex) = lower.strip_prefix('#') {
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |pair: &str| u8::from_str_radix(pair, 16).ok();

        return match hex.len() {
            3 => Some((
                Rgb::new(
                    u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?,
                    u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?,
                    u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?,
                ),
                255,
            )),
            4 => Some((
                Rgb::new(
                    u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?,
                    u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?,
                    u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?,
                ),
                u8::from_str_radix(&hex[3..4].repeat(2), 16).ok()?,
            )),
            6 => Some((
                Rgb::new(
                    channel(&hex[0..2])?,
                    channel(&hex[2..4])?,
                    channel(&hex[4..6])?,
                ),
                255,
            )),
            8 => Some((
                Rgb::new(
                    channel(&hex[0..2])?,
                    channel(&hex[2..4])?,
                    channel(&hex[4..6])?,
                ),
                channel(&hex[6..8])?,
            )),
            _ => None,
        };
    }

    if lower.starts_with("rgb(") || lower.starts_with("rgba(") {
        let open = lower.find('(')?;
        let close = lower.rfind(')')?;
        let normalized = lower[open + 1..close].replace([',', '/'], " ");
        let components = normalized.split_ascii_whitespace().collect::<Vec<_>>();
        if components.len() < 3 {
            return None;
        }

        let channel = |component: &str| -> Option<u8> {
            let number = if let Some(percent) = component.strip_suffix('%') {
                percent.parse::<f32>().ok()? * 2.55
            } else {
                component.parse::<f32>().ok()?
            };
            number
                .is_finite()
                .then_some(number.round().clamp(0.0, 255.0) as u8)
        };

        let alpha = if let Some(component) = components.get(3) {
            let number = if let Some(percent) = component.strip_suffix('%') {
                percent.parse::<f32>().ok()? * 2.55
            } else {
                let value = component.parse::<f32>().ok()?;
                if value <= 1.0 { value * 255.0 } else { value }
            };
            if !number.is_finite() {
                return None;
            }
            number.round().clamp(0.0, 255.0) as u8
        } else {
            255
        };

        return Some((
            Rgb::new(
                channel(components[0])?,
                channel(components[1])?,
                channel(components[2])?,
            ),
            alpha,
        ));
    }

    let rgb = match lower.as_str() {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "green" => (0, 128, 0),
        "blue" => (0, 0, 255),
        "lime" => (0, 255, 0),
        "yellow" => (255, 255, 0),
        "orange" => (255, 165, 0),
        "purple" => (128, 0, 128),
        "rebeccapurple" => (102, 51, 153),
        "gray" | "grey" => (128, 128, 128),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "olive" => (128, 128, 0),
        "teal" => (0, 128, 128),
        "navy" => (0, 0, 128),
        "aqua" | "cyan" => (0, 255, 255),
        "fuchsia" | "magenta" => (255, 0, 255),
        "pink" => (255, 192, 203),
        "tomato" => (255, 99, 71),
        "coral" => (255, 127, 80),
        "gold" => (255, 215, 0),
        "whitesmoke" => (245, 245, 245),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "dimgray" | "dimgrey" => (105, 105, 105),
        _ => return None,
    };

    Some((Rgb::new(rgb.0, rgb.1, rgb.2), 255))
}
