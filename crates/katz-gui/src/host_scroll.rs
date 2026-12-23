use std::collections::{HashMap, HashSet};

use katz_css::ComputedStyles;
use katz_dom::NodeId;
use katz_layout::{LayoutBox, LayoutTree, Rect};
use katz_render::ScrollOffset;

#[derive(Clone, Copy)]
pub(super) struct ScrollbarThumb {
    pub(super) y: f32,
    pub(super) height: f32,
    pub(super) travel: f32,
}

pub(super) fn scrollbar_thumb_geometry(
    track_y: f32,
    track_height: f32,
    content_height: f32,
    current: f32,
    max_scroll: f32,
) -> Option<ScrollbarThumb> {
    if ![track_y, track_height, content_height, current, max_scroll]
        .iter()
        .all(|v| v.is_finite())
        || track_height <= 0.0
        || content_height <= 0.0
        || max_scroll <= 0.0
    {
        return None;
    }
    let height = (track_height * track_height / content_height)
        .max(track_height.min(18.0))
        .min(track_height);
    let travel = (track_height - height).max(0.0);
    let fraction = (current.clamp(0.0, max_scroll) / max_scroll).clamp(0.0, 1.0);
    Some(ScrollbarThumb {
        y: track_y + travel * fraction,
        height,
        travel,
    })
}

pub(super) fn scrollbar_track_click_offset(
    pointer_y: f32,
    track_y: f32,
    thumb_height: f32,
    thumb_travel: f32,
    max_scroll: f32,
) -> Option<f32> {
    if ![pointer_y, track_y, thumb_height, thumb_travel, max_scroll]
        .iter()
        .all(|v| v.is_finite())
        || thumb_travel <= 0.0
        || max_scroll <= 0.0
    {
        return None;
    }
    let fraction = ((pointer_y - track_y - thumb_height / 2.0) / thumb_travel).clamp(0.0, 1.0);
    Some(fraction * max_scroll)
}

pub(super) fn scrollbar_drag_offset(
    initial: f32,
    pointer_delta: f32,
    max_scroll: f32,
    thumb_travel: f32,
) -> Option<f32> {
    if ![initial, pointer_delta, max_scroll, thumb_travel]
        .iter()
        .all(|v| v.is_finite())
        || max_scroll < 0.0
        || thumb_travel <= 0.0
    {
        return None;
    }
    Some((initial + pointer_delta * max_scroll / thumb_travel).clamp(0.0, max_scroll))
}

#[derive(Clone, Copy)]
pub(super) enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy)]
pub(super) struct ScrollbarDrag {
    pub(super) node_index: usize,
    pub(super) axis: ScrollbarAxis,
    pub(super) pointer_start: f64,
    pub(super) initial_offset: f32,
    pub(super) max_scroll: f32,
    pub(super) thumb_travel: f32,
}

pub(super) fn scrollbar_pointer(axis: ScrollbarAxis, x: f64, y: f64) -> f64 {
    match axis {
        ScrollbarAxis::Horizontal => x,
        ScrollbarAxis::Vertical => y,
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScrollCandidate {
    pub(super) depth: usize,
    pub(super) node_index: usize,
    pub(super) max_x: f32,
    pub(super) max_y: f32,
    pub(super) scrollport_height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ScrollRemainder {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) changed: bool,
}

pub(super) fn consume_nested_scroll_deltas(
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    mut candidates: Vec<ScrollCandidate>,
    amount_x: f32,
    amount_y: f32,
) -> ScrollRemainder {
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.depth));

    let mut remaining_x = if amount_x.is_finite() { amount_x } else { 0.0 };
    let mut remaining_y = if amount_y.is_finite() { amount_y } else { 0.0 };
    let mut changed = false;

    for candidate in candidates {
        let offset = scroll_offsets.entry(candidate.node_index).or_default();

        if remaining_x.abs() > 0.001 && candidate.max_x.is_finite() && candidate.max_x > 0.0 {
            let current = if offset.x.is_finite() {
                offset.x.clamp(0.0, candidate.max_x)
            } else {
                0.0
            };

            let next = (current + remaining_x).clamp(0.0, candidate.max_x);
            let consumed = next - current;

            if consumed.abs() > 0.001 {
                offset.x = next;
                remaining_x -= consumed;
                changed = true;
            }
        }

        if remaining_y.abs() > 0.001 && candidate.max_y.is_finite() && candidate.max_y > 0.0 {
            let current = if offset.y.is_finite() {
                offset.y.clamp(0.0, candidate.max_y)
            } else {
                0.0
            };

            let next = (current + remaining_y).clamp(0.0, candidate.max_y);
            let consumed = next - current;

            if consumed.abs() > 0.001 {
                offset.y = next;
                remaining_y -= consumed;
                changed = true;
            }
        }
    }

    ScrollRemainder {
        x: remaining_x,
        y: remaining_y,
        changed,
    }
}

#[derive(Clone, Copy)]
pub(super) struct ScrollbarDragHit {
    pub(super) depth: usize,
    pub(super) drag: ScrollbarDrag,
    pub(super) target: f32,
}

pub(super) fn keyboard_page_step(candidates: &[ScrollCandidate], page_height: f32) -> f32 {
    let target_height = candidates
        .iter()
        .filter(|candidate| {
            candidate.max_y.is_finite()
                && candidate.max_y > 0.0
                && candidate.scrollport_height.is_finite()
                && candidate.scrollport_height > 0.0
        })
        .max_by_key(|candidate| candidate.depth)
        .map(|candidate| candidate.scrollport_height)
        .unwrap_or(page_height);

    if target_height.is_finite() && target_height > 0.0 {
        (target_height * 0.8).max(48.0)
    } else {
        48.0
    }
}

/// Move the deepest vertical scroll container to its start or end.
/// Returns None when no vertical container is under the pointer,
/// Some(false) when a container was found but was already at the edge,
/// and Some(true) when its offset changed.
pub(super) fn set_nested_scroll_edge(
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    candidates: Vec<ScrollCandidate>,
    to_end: bool,
) -> Option<bool> {
    let candidate = candidates
        .into_iter()
        .filter(|candidate| candidate.max_y.is_finite() && candidate.max_y > 0.0)
        .max_by_key(|candidate| candidate.depth)?;

    let offset = scroll_offsets.entry(candidate.node_index).or_default();
    let current = if offset.y.is_finite() {
        offset.y.clamp(0.0, candidate.max_y)
    } else {
        0.0
    };
    let target = if to_end { candidate.max_y } else { 0.0 };
    let changed = (current - target).abs() > 0.001;

    offset.y = target;
    Some(changed)
}

pub(super) fn scrollbar_drag_hit_at(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    x: f64,
    y: f64,
) -> Option<ScrollbarDragHit> {
    if !x.is_finite() || !y.is_finite() || !page_scroll_y.is_finite() {
        return None;
    }

    let mut candidates = Vec::new();

    for container in layout.scroll_containers(styles) {
        let vertical = container.max_scroll_y > 0.0;
        let horizontal = container.max_scroll_x > 0.0;

        if !vertical && !horizontal {
            continue;
        }

        let Some(layout_box) = layout
            .boxes()
            .into_iter()
            .find(|item| item.node_id.index() == container.node_index)
        else {
            continue;
        };

        let ancestors = layout.ancestor_boxes(layout_box.node_id);
        let mut parent_scroll = ScrollOffset::default();

        for ancestor in &ancestors {
            if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
                if offset.x.is_finite() {
                    parent_scroll.x += offset.x.max(0.0);
                }
                if offset.y.is_finite() {
                    parent_scroll.y += offset.y.max(0.0);
                }
            }
        }

        let current = scroll_offsets
            .get(&container.node_index)
            .copied()
            .unwrap_or_default();

        if vertical && container.scrollport.width >= 12.0 {
            let track_x = container.scrollport.right() - 8.0 - parent_scroll.x;
            let track_y = container.scrollport.y - page_scroll_y - parent_scroll.y;
            let track_height =
                (container.scrollport.height - if horizontal { 8.0 } else { 0.0 }).max(0.0);

            let current_y = if current.y.is_finite() {
                current.y.clamp(0.0, container.max_scroll_y)
            } else {
                0.0
            };

            if track_height > 0.0
                && x >= track_x as f64
                && x < (track_x + 6.0) as f64
                && y >= track_y as f64
                && y < (track_y + track_height) as f64
            {
                if let Some(thumb) = scrollbar_thumb_geometry(
                    track_y,
                    track_height,
                    container.content_height,
                    current_y,
                    container.max_scroll_y,
                ) {
                    let on_thumb = y >= thumb.y as f64 && y < (thumb.y + thumb.height) as f64;

                    let target = if on_thumb {
                        current_y
                    } else {
                        scrollbar_track_click_offset(
                            y as f32,
                            track_y,
                            thumb.height,
                            thumb.travel,
                            container.max_scroll_y,
                        )
                        .unwrap_or(current_y)
                    };

                    candidates.push(ScrollbarDragHit {
                        depth: ancestors.len(),
                        drag: ScrollbarDrag {
                            node_index: container.node_index,
                            axis: ScrollbarAxis::Vertical,
                            pointer_start: y,
                            initial_offset: target,
                            max_scroll: container.max_scroll_y,
                            thumb_travel: thumb.travel,
                        },
                        target,
                    });
                }
            }
        }

        if horizontal && container.scrollport.height >= 12.0 {
            let track_x = container.scrollport.x - parent_scroll.x;
            let track_y = container.scrollport.bottom() - page_scroll_y - parent_scroll.y - 8.0;
            let track_width =
                (container.scrollport.width - if vertical { 8.0 } else { 0.0 }).max(0.0);

            let current_x = if current.x.is_finite() {
                current.x.clamp(0.0, container.max_scroll_x)
            } else {
                0.0
            };

            if track_width > 0.0
                && x >= track_x as f64
                && x < (track_x + track_width) as f64
                && y >= track_y as f64
                && y < (track_y + 6.0) as f64
            {
                if let Some(thumb) = scrollbar_thumb_geometry(
                    track_x,
                    track_width,
                    container.content_width,
                    current_x,
                    container.max_scroll_x,
                ) {
                    let on_thumb = x >= thumb.y as f64 && x < (thumb.y + thumb.height) as f64;

                    let target = if on_thumb {
                        current_x
                    } else {
                        scrollbar_track_click_offset(
                            x as f32,
                            track_x,
                            thumb.height,
                            thumb.travel,
                            container.max_scroll_x,
                        )
                        .unwrap_or(current_x)
                    };

                    candidates.push(ScrollbarDragHit {
                        depth: ancestors.len(),
                        drag: ScrollbarDrag {
                            node_index: container.node_index,
                            axis: ScrollbarAxis::Horizontal,
                            pointer_start: x,
                            initial_offset: target,
                            max_scroll: container.max_scroll_x,
                            thumb_travel: thumb.travel,
                        },
                        target,
                    });
                }
            }
        }
    }

    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.depth));
    candidates.into_iter().next()
}

pub(super) fn effective_gui_scroll<'a>(
    ancestors: impl IntoIterator<Item = &'a LayoutBox>,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
) -> ScrollOffset {
    let mut total = ScrollOffset {
        x: 0.0,
        y: if page_scroll_y.is_finite() {
            page_scroll_y.max(0.0)
        } else {
            0.0
        },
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

pub(super) fn reveal_axis_delta(
    target_start: f32,
    target_end: f32,
    port_start: f32,
    port_end: f32,
) -> f32 {
    if ![target_start, target_end, port_start, port_end]
        .iter()
        .all(|value| value.is_finite())
        || target_end <= target_start
        || port_end <= port_start
    {
        return 0.0;
    }

    if target_start < port_start {
        target_start - port_start
    } else if target_end > port_end {
        target_end - port_end
    } else {
        0.0
    }
}

pub(super) fn reveal_rect_delta(target: Rect, port: Rect) -> ScrollOffset {
    ScrollOffset {
        x: reveal_axis_delta(target.x, target.right(), port.x, port.right()),
        y: reveal_axis_delta(target.y, target.bottom(), port.y, port.bottom()),
    }
}

/// Reveal a focused layout box inside its nearest scroll containers first,
/// then its outer scroll containers, and finally the page viewport.
pub(super) fn reveal_focused_element(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    target: NodeId,
    page_scroll_y: &mut f32,
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    viewport_width: f32,
    viewport_height: f32,
) -> bool {
    let Some(target_box) = layout.get(target) else {
        return false;
    };

    let target_rect = target_box.border_box;

    if ![
        target_rect.x,
        target_rect.y,
        target_rect.width,
        target_rect.height,
        viewport_width,
        viewport_height,
    ]
    .iter()
    .all(|value| value.is_finite())
        || target_rect.width <= 0.0
        || target_rect.height <= 0.0
        || viewport_width <= 0.0
        || viewport_height <= 0.0
    {
        return false;
    }

    let initial_scroll = effective_gui_scroll(
        layout.ancestor_boxes(target),
        *page_scroll_y,
        scroll_offsets,
    );

    let mut target_screen = Rect {
        x: target_rect.x - initial_scroll.x,
        y: target_rect.y - initial_scroll.y,
        ..target_rect
    };

    let containers = layout.scroll_containers(styles);
    let mut changed = false;

    // LayoutTree returns ancestors nearest-first, which is the order needed
    // to reveal the target through nested scrollports.
    for ancestor in layout.ancestor_boxes(target) {
        let Some(container) = containers
            .iter()
            .find(|container| container.node_index == ancestor.node_id.index())
        else {
            continue;
        };

        if container.max_scroll_x <= 0.0 && container.max_scroll_y <= 0.0 {
            continue;
        }

        // A scrollport moves with its parents, but not with its own offset.
        let parent_scroll = effective_gui_scroll(
            layout.ancestor_boxes(ancestor.node_id),
            *page_scroll_y,
            scroll_offsets,
        );

        let screen_port = Rect {
            x: container.scrollport.x - parent_scroll.x,
            y: container.scrollport.y - parent_scroll.y,
            ..container.scrollport
        };

        let delta = reveal_rect_delta(target_screen, screen_port);
        let offset = scroll_offsets.entry(container.node_index).or_default();

        if container.max_scroll_x.is_finite() && container.max_scroll_x > 0.0 {
            let current = if offset.x.is_finite() {
                offset.x.clamp(0.0, container.max_scroll_x)
            } else {
                0.0
            };
            let next = (current + delta.x).clamp(0.0, container.max_scroll_x);
            let applied = next - current;

            if applied.abs() > 0.001 {
                offset.x = next;
                target_screen.x -= applied;
                changed = true;
            } else if !offset.x.is_finite() {
                offset.x = current;
            }
        }

        if container.max_scroll_y.is_finite() && container.max_scroll_y > 0.0 {
            let current = if offset.y.is_finite() {
                offset.y.clamp(0.0, container.max_scroll_y)
            } else {
                0.0
            };
            let next = (current + delta.y).clamp(0.0, container.max_scroll_y);
            let applied = next - current;

            if applied.abs() > 0.001 {
                offset.y = next;
                target_screen.y -= applied;
                changed = true;
            } else if !offset.y.is_finite() {
                offset.y = current;
            }
        }
    }

    // CSS page scrolling is currently vertical-only in Katz Browser.
    let viewport = Rect {
        x: 0.0,
        y: 0.0,
        width: viewport_width,
        height: viewport_height,
    };
    let page_delta = reveal_rect_delta(target_screen, viewport).y;
    let max_page_scroll = (layout.document_height - viewport_height).max(0.0);
    let current_page_scroll = if page_scroll_y.is_finite() {
        page_scroll_y.clamp(0.0, max_page_scroll)
    } else {
        0.0
    };
    let next_page_scroll = (current_page_scroll + page_delta).clamp(0.0, max_page_scroll);
    let applied_page_scroll = next_page_scroll - current_page_scroll;

    if applied_page_scroll.abs() > 0.001 {
        *page_scroll_y = next_page_scroll;
        changed = true;
    } else if !page_scroll_y.is_finite() {
        *page_scroll_y = current_page_scroll;
    }

    changed
}

pub(super) fn begin_scrollbar_drag_at(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    x: f64,
    y: f64,
) -> Option<ScrollbarDrag> {
    let hit = scrollbar_drag_hit_at(layout, styles, scroll_offsets, page_scroll_y, x, y)?;

    let offset = scroll_offsets.entry(hit.drag.node_index).or_default();

    match hit.drag.axis {
        ScrollbarAxis::Horizontal => offset.x = hit.target,
        ScrollbarAxis::Vertical => offset.y = hit.target,
    }

    Some(hit.drag)
}

pub(super) fn update_scrollbar_drag_at(
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    drag: ScrollbarDrag,
    x: f64,
    y: f64,
) -> bool {
    let pointer = scrollbar_pointer(drag.axis, x, y);

    if !pointer.is_finite() || drag.thumb_travel <= 0.0 {
        return false;
    }

    let movement = (pointer - drag.pointer_start) as f32;

    let Some(value) = scrollbar_drag_offset(
        drag.initial_offset,
        movement,
        drag.max_scroll,
        drag.thumb_travel,
    ) else {
        return false;
    };

    let offset = scroll_offsets.entry(drag.node_index).or_default();

    match drag.axis {
        ScrollbarAxis::Horizontal => offset.x = value,
        ScrollbarAxis::Vertical => offset.y = value,
    }

    true
}

pub(super) fn scroll_candidates_at_cursor(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    cursor_x: f64,
    cursor_y: f64,
) -> Vec<ScrollCandidate> {
    if !cursor_x.is_finite() || !cursor_y.is_finite() || !page_scroll_y.is_finite() {
        return Vec::new();
    }

    let mut candidates = Vec::new();

    for container in layout.scroll_containers(styles) {
        if container.max_scroll_x <= 0.0 && container.max_scroll_y <= 0.0 {
            continue;
        }

        let Some(layout_box) = layout
            .boxes()
            .into_iter()
            .find(|item| item.node_id.index() == container.node_index)
        else {
            continue;
        };

        let ancestors = layout.ancestor_boxes(layout_box.node_id);
        let mut parent_scroll = ScrollOffset::default();

        for ancestor in &ancestors {
            if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
                if offset.x.is_finite() {
                    parent_scroll.x += offset.x.max(0.0);
                }
                if offset.y.is_finite() {
                    parent_scroll.y += offset.y.max(0.0);
                }
            }
        }

        let left = container.scrollport.x - parent_scroll.x;
        let right = container.scrollport.right() - parent_scroll.x;
        let top = container.scrollport.y - page_scroll_y - parent_scroll.y;
        let bottom = top + container.scrollport.height;

        if cursor_x < left as f64
            || cursor_x >= right as f64
            || cursor_y < top as f64
            || cursor_y >= bottom as f64
        {
            continue;
        }

        candidates.push(ScrollCandidate {
            depth: ancestors.len(),
            node_index: container.node_index,
            max_x: container.max_scroll_x,
            max_y: container.max_scroll_y,
            scrollport_height: container.scrollport.height,
        });
    }

    candidates
}

const TOUCH_DRAG_THRESHOLD_PX: f64 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TouchGesture {
    pub(super) finger_id: u64,
    pub(super) start_x: f64,
    pub(super) start_y: f64,
    pub(super) last_x: f64,
    pub(super) last_y: f64,
    pub(super) dragging: bool,
}

impl TouchGesture {
    pub(super) fn new(finger_id: u64, x: f64, y: f64) -> Self {
        Self {
            finger_id,
            start_x: x,
            start_y: y,
            last_x: x,
            last_y: y,
            dragging: false,
        }
    }

    /// Returns content-scroll deltas after the drag threshold is crossed.
    /// The first delta includes the full movement from the initial touch.
    pub(super) fn move_to(&mut self, x: f64, y: f64) -> Option<(f64, f64)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }

        let delta = if self.dragging {
            Some((self.last_x - x, self.last_y - y))
        } else {
            let dx = self.start_x - x;
            let dy = self.start_y - y;

            if dx * dx + dy * dy >= TOUCH_DRAG_THRESHOLD_PX.powi(2) {
                self.dragging = true;
                Some((dx, dy))
            } else {
                None
            }
        };

        self.last_x = x;
        self.last_y = y;
        delta
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum TouchStartOutcome {
    Ignored,
    Suppressed,
    Started,
    CancelPress { cancel_x: f64, cancel_y: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum TouchEndOutcome {
    Ignored,
    Suppressed,
    Completed(TouchGesture),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TouchMovement {
    pub(super) start_y: f64,
    pub(super) delta: Option<(f64, f64)>,
}

/// Owns active-finger bookkeeping and the compatibility touch gesture.
#[derive(Default)]
pub(super) struct TouchInputState {
    active_fingers: HashSet<u64>,
    gesture: Option<TouchGesture>,
    suppressed: bool,
}

impl TouchInputState {
    pub(super) fn start(&mut self, finger_id: u64, x: f64, y: f64) -> TouchStartOutcome {
        if !self.active_fingers.insert(finger_id) {
            return TouchStartOutcome::Ignored;
        }

        if self.suppressed {
            return TouchStartOutcome::Suppressed;
        }

        if self.active_fingers.len() > 1 {
            self.suppressed = true;

            let (cancel_x, cancel_y) = self
                .gesture
                .map(|gesture| (gesture.last_x, gesture.last_y))
                .unwrap_or((x, y));

            self.gesture = None;

            return TouchStartOutcome::CancelPress { cancel_x, cancel_y };
        }

        self.gesture = Some(TouchGesture::new(finger_id, x, y));
        TouchStartOutcome::Started
    }

    pub(super) fn move_to(&mut self, finger_id: u64, x: f64, y: f64) -> Option<TouchMovement> {
        if self.suppressed {
            return None;
        }

        let gesture = self.gesture.as_mut()?;
        if gesture.finger_id != finger_id {
            return None;
        }

        let start_y = gesture.start_y;
        let delta = gesture.move_to(x, y);

        Some(TouchMovement { start_y, delta })
    }

    pub(super) fn end(&mut self, finger_id: u64) -> TouchEndOutcome {
        self.active_fingers.remove(&finger_id);

        if self.suppressed {
            if self.active_fingers.is_empty() {
                self.suppressed = false;
            }
            return TouchEndOutcome::Suppressed;
        }

        let Some(gesture) = self.gesture.take() else {
            return TouchEndOutcome::Ignored;
        };

        if gesture.finger_id != finger_id {
            self.gesture = Some(gesture);
            return TouchEndOutcome::Ignored;
        }

        TouchEndOutcome::Completed(gesture)
    }

    pub(super) fn cancel(&mut self, finger_id: u64) -> Option<(f64, f64)> {
        self.active_fingers.remove(&finger_id);

        let cancellation_position = self
            .gesture
            .filter(|gesture| gesture.finger_id == finger_id)
            .map(|gesture| (gesture.last_x, gesture.last_y));

        if cancellation_position.is_some() {
            self.gesture = None;
        }

        if self.active_fingers.is_empty() {
            self.suppressed = false;
        }

        cancellation_position
    }

    pub(super) fn has_gesture(&self) -> bool {
        self.gesture.is_some()
    }

    pub(super) fn clear_gesture(&mut self) {
        self.gesture = None;
    }

    pub(super) fn reset(&mut self) {
        self.active_fingers.clear();
        self.gesture = None;
        self.suppressed = false;
    }
}

#[cfg(test)]
mod touch_input_state_tests {
    use super::*;

    #[test]
    fn second_finger_cancels_and_suppresses_until_all_fingers_lift() {
        let mut state = TouchInputState::default();

        assert_eq!(state.start(1, 100.0, 100.0), TouchStartOutcome::Started);
        state.move_to(1, 105.0, 103.0).unwrap();

        assert_eq!(
            state.start(2, 200.0, 200.0),
            TouchStartOutcome::CancelPress {
                cancel_x: 105.0,
                cancel_y: 103.0,
            }
        );
        assert!(!state.has_gesture());

        assert_eq!(state.move_to(1, 120.0, 120.0), None);
        assert_eq!(state.move_to(2, 200.0, 200.0), None);
        assert_eq!(state.start(3, 300.0, 300.0), TouchStartOutcome::Suppressed);

        assert_eq!(state.end(1), TouchEndOutcome::Suppressed);
        assert_eq!(state.end(2), TouchEndOutcome::Suppressed);
        assert_eq!(state.end(3), TouchEndOutcome::Suppressed);

        assert_eq!(state.start(4, 50.0, 60.0), TouchStartOutcome::Started);
    }

    #[test]
    fn content_drag_reports_initial_and_subsequent_scroll_deltas() {
        let mut state = TouchInputState::default();

        assert_eq!(state.start(7, 100.0, 100.0), TouchStartOutcome::Started);

        assert_eq!(state.move_to(7, 104.0, 103.0).unwrap().delta, None);
        assert_eq!(
            state.move_to(7, 106.0, 108.0).unwrap().delta,
            Some((-6.0, -8.0))
        );
        assert_eq!(
            state.move_to(7, 110.0, 105.0).unwrap().delta,
            Some((-4.0, 3.0))
        );

        match state.end(7) {
            TouchEndOutcome::Completed(gesture) => {
                assert!(gesture.dragging);
                assert_eq!(gesture.last_x, 110.0);
                assert_eq!(gesture.last_y, 105.0);
            }
            other => panic!("expected completed drag, got {other:?}"),
        }
    }

    #[test]
    fn operating_system_cancellation_returns_last_position() {
        let mut state = TouchInputState::default();

        assert_eq!(state.start(9, 20.0, 30.0), TouchStartOutcome::Started);
        state.move_to(9, 24.0, 32.0).unwrap();

        assert_eq!(state.cancel(9), Some((24.0, 32.0)));
        assert!(!state.has_gesture());
        assert_eq!(state.end(9), TouchEndOutcome::Ignored);
        assert_eq!(state.move_to(9, 25.0, 33.0), None);

        assert_eq!(state.start(10, 40.0, 50.0), TouchStartOutcome::Started);
    }

    #[test]
    fn duplicate_finger_and_unrelated_end_do_not_replace_gesture() {
        let mut state = TouchInputState::default();

        assert_eq!(state.start(11, 80.0, 90.0), TouchStartOutcome::Started);
        assert_eq!(state.start(11, 800.0, 900.0), TouchStartOutcome::Ignored);
        assert_eq!(state.end(99), TouchEndOutcome::Ignored);
        assert!(state.has_gesture());

        let movement = state.move_to(11, 82.0, 92.0).unwrap();
        assert_eq!(movement.start_y, 90.0);
        assert_eq!(movement.delta, None);
    }

    #[test]
    fn reset_clears_gesture_and_multitouch_suppression() {
        let mut state = TouchInputState::default();

        assert_eq!(state.start(12, 10.0, 20.0), TouchStartOutcome::Started);
        assert!(matches!(
            state.start(13, 30.0, 40.0),
            TouchStartOutcome::CancelPress { .. }
        ));

        state.reset();

        assert!(!state.has_gesture());
        assert_eq!(state.start(14, 50.0, 60.0), TouchStartOutcome::Started);
    }
}
