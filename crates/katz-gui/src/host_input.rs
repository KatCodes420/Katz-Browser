use std::collections::HashMap;

use super::{element_attribute, has_attribute};
use crate::host_scroll::{effective_gui_scroll, reveal_focused_element};
use katz_browser::{KatzBrowserSession, KeyboardEventData, MouseEventData};
use katz_css::ComputedStyles;
use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};
use katz_layout::{LayoutTree, Rect};
use katz_render::ScrollOffset;
use winit::{
    event::MouseButton,
    keyboard::{Key, ModifiersState, NamedKey, PhysicalKey},
};

pub(super) struct TabStop {
    pub(super) node_id: NodeId,
    pub(super) tab_index: i32,
    pub(super) document_order: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum KeyboardActivationKey {
    Enter,
    Space,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PendingKeyboardActivation {
    pub(super) event_target: NodeId,
    pub(super) activation_target: Option<NodeId>,
    pub(super) keydown_allowed: bool,
}

pub(super) fn is_naturally_tabbable(
    document: &Document,
    id: NodeId,
    namespace: ElementNamespace,
    tag_name: &str,
) -> bool {
    if namespace != ElementNamespace::Html {
        return false;
    }

    match tag_name {
        "a" | "area" => has_attribute(document, id, "href"),
        "button" | "select" | "textarea" => true,
        "input" => !element_attribute(document, id, "type")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("hidden")),
        "iframe" | "object" | "embed" => true,
        "audio" | "video" => has_attribute(document, id, "controls"),
        _ => element_attribute(document, id, "contenteditable").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "true" | "plaintext-only"
            )
        }),
    }
}

pub(super) fn is_disabled_control(document: &Document, id: NodeId, tag_name: &str) -> bool {
    matches!(tag_name, "button" | "input" | "select" | "textarea")
        && has_attribute(document, id, "disabled")
}

pub(super) fn collect_tab_stops(
    document: &Document,
    styles: &ComputedStyles,
    layout: &LayoutTree,
) -> Vec<TabStop> {
    fn visit(
        document: &Document,
        styles: &ComputedStyles,
        layout: &LayoutTree,
        id: NodeId,
        next_order: &mut usize,
        stops: &mut Vec<TabStop>,
    ) {
        let Some(node) = document.get(id) else {
            return;
        };

        let order = *next_order;
        *next_order += 1;

        if let NodeKind::Element(element) = node.kind() {
            // Inert subtrees and display:none/hidden subtrees do not
            // participate in sequential keyboard focus navigation.
            if has_attribute(document, id, "inert") || !styles.is_displayed(document, id) {
                return;
            }

            let tag_name = element.tag_name.to_ascii_lowercase();
            let explicit_tab_index = element_attribute(document, id, "tabindex")
                .and_then(|value| value.trim().parse::<i32>().ok());

            let eligible_by_tabindex = explicit_tab_index.is_some_and(|value| value >= 0);
            let naturally_tabbable = explicit_tab_index.is_none()
                && is_naturally_tabbable(document, id, element.namespace, &tag_name);

            let tab_index = explicit_tab_index.unwrap_or(0);

            if (eligible_by_tabindex || naturally_tabbable)
                && !is_disabled_control(document, id, &tag_name)
                && styles.is_visible(document, id)
                && layout.get(id).is_some()
            {
                stops.push(TabStop {
                    node_id: id,
                    tab_index,
                    document_order: order,
                });
            }
        }

        // Do not prune visibility:hidden elements: a descendant can
        // explicitly restore visibility. Their own focusability is
        // filtered by is_visible above.
        let children = node.children().to_vec();
        for child in children {
            visit(document, styles, layout, child, next_order, stops);
        }
    }

    let mut stops = Vec::new();
    let mut next_order = 0;
    visit(
        document,
        styles,
        layout,
        document.root(),
        &mut next_order,
        &mut stops,
    );

    // Positive tabindex values come first in ascending order. Ties,
    // tabindex=0 and naturally tabbable elements retain DOM order.
    stops.sort_by_key(|stop| (stop.tab_index == 0, stop.tab_index, stop.document_order));

    stops
}

pub(super) fn next_tab_stop(
    stops: &[TabStop],
    active: Option<NodeId>,
    backwards: bool,
) -> Option<NodeId> {
    if stops.is_empty() {
        return None;
    }

    let current_index =
        active.and_then(|active_id| stops.iter().position(|stop| stop.node_id == active_id));

    let next_index = match current_index {
        Some(index) if backwards => (index + stops.len() - 1) % stops.len(),
        Some(index) => (index + 1) % stops.len(),
        None if backwards => stops.len() - 1,
        None => 0,
    };

    Some(stops[next_index].node_id)
}

pub(super) fn collect_mouse_focus_targets(
    document: &Document,
    styles: &ComputedStyles,
    layout: &LayoutTree,
) -> Vec<(NodeId, usize, usize)> {
    fn visit(
        document: &Document,
        styles: &ComputedStyles,
        layout: &LayoutTree,
        id: NodeId,
        order: &mut usize,
        targets: &mut Vec<(NodeId, usize, usize)>,
    ) {
        let Some(node) = document.get(id) else {
            return;
        };

        let document_order = *order;
        *order += 1;

        if let NodeKind::Element(element) = node.kind() {
            if has_attribute(document, id, "inert") || !styles.is_displayed(document, id) {
                return;
            }

            let tag_name = element.tag_name.to_ascii_lowercase();
            let explicit_tabindex = element_attribute(document, id, "tabindex")
                .and_then(|value| value.trim().parse::<i32>().ok())
                .is_some();

            let focusable = explicit_tabindex
                || is_naturally_tabbable(document, id, element.namespace, &tag_name);

            if focusable
                && !is_disabled_control(document, id, &tag_name)
                && styles.is_visible(document, id)
                && layout.get(id).is_some()
            {
                targets.push((id, layout.ancestor_boxes(id).len(), document_order));
            }
        }

        let children = node.children().to_vec();
        for child in children {
            visit(document, styles, layout, child, order, targets);
        }
    }

    let mut targets = Vec::new();
    let mut order = 0;

    visit(
        document,
        styles,
        layout,
        document.root(),
        &mut order,
        &mut targets,
    );

    targets
}

pub(super) fn point_inside_overflow_clips(
    layout: &LayoutTree,
    styles: &ComputedStyles,
    target: NodeId,
    page_scroll_y: f32,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    x: f32,
    y: f32,
) -> bool {
    for ancestor in layout.ancestor_boxes(target) {
        let Some(style) = styles.get(ancestor.node_id) else {
            continue;
        };

        let (overflow_x, overflow_y) = style.overflow_axes();
        let clips =
            |value: &str| matches!(value, "hidden" | "clip" | "auto" | "scroll" | "overlay");

        let clip_x = clips(&overflow_x);
        let clip_y = clips(&overflow_y);

        if !clip_x && !clip_y {
            continue;
        }

        let parent_scroll = effective_gui_scroll(
            layout.ancestor_boxes(ancestor.node_id),
            page_scroll_y,
            scroll_offsets,
        );

        let port = ancestor.padding_box;
        let screen_left = port.x - parent_scroll.x;
        let screen_right = port.right() - parent_scroll.x;
        let screen_top = port.y - parent_scroll.y;
        let screen_bottom = port.bottom() - parent_scroll.y;

        if clip_x && (x < screen_left || x >= screen_right) {
            return false;
        }

        if clip_y && (y < screen_top || y >= screen_bottom) {
            return false;
        }
    }

    true
}

pub(super) fn mouse_event_data(
    client_x: f64,
    client_y: f64,
    button: i16,
    buttons: u16,
    modifiers: ModifiersState,
) -> MouseEventData {
    MouseEventData {
        client_x,
        client_y,
        button,
        buttons,
        shift_key: modifiers.shift_key(),
        ctrl_key: modifiers.control_key(),
        alt_key: modifiers.alt_key(),
        meta_key: modifiers.super_key(),
    }
}

pub(super) fn mouse_button_mapping(button: MouseButton) -> Option<(i16, u16)> {
    match button {
        MouseButton::Left => Some((0, 1)),
        MouseButton::Middle => Some((1, 4)),
        MouseButton::Right => Some((2, 2)),
        MouseButton::Back => Some((3, 8)),
        MouseButton::Forward => Some((4, 16)),
        MouseButton::Other(_) => None,
    }
}

pub(super) fn update_mouse_button_mask(buttons: &mut u16, mask: u16, pressed: bool) {
    if pressed {
        *buttons |= mask;
    } else {
        *buttons &= !mask;
    }
}

pub(super) fn default_mouse_event_data(event_type: &str) -> MouseEventData {
    let (button, buttons) = match event_type {
        "mousedown" => (0, 1),
        "mouseup" | "click" => (0, 0),
        "mousemove" => (-1, 0),
        _ => (-1, 0),
    };

    MouseEventData {
        client_x: 0.0,
        client_y: 0.0,
        button,
        buttons,
        shift_key: false,
        ctrl_key: false,
        alt_key: false,
        meta_key: false,
    }
}

pub(super) fn dispatch_host_mouse_event_with_data(
    session: &mut KatzBrowserSession,
    target: NodeId,
    event_type: &str,
    mouse: MouseEventData,
) -> Result<bool, String> {
    let runtime = session
        .runtime_mut()
        .ok_or_else(|| "No active document runtime".to_owned())?;

    runtime
        .dispatch_mouse_event(target, event_type, mouse)
        .map_err(|error| format!("{error:?}"))
}

// Retained for headless tests that do not need explicit pointer coordinates.
pub(super) fn dispatch_host_mouse_event(
    session: &mut KatzBrowserSession,
    target: NodeId,
    event_type: &str,
) -> Result<bool, String> {
    dispatch_host_mouse_event_with_data(
        session,
        target,
        event_type,
        default_mouse_event_data(event_type),
    )
}

pub(super) fn focused_element(session: &KatzBrowserSession) -> Option<NodeId> {
    session
        .runtime()
        .and_then(|runtime| runtime.document().active_element())
}

pub(super) fn page_text_control_value(
    session: &KatzBrowserSession,
    target: NodeId,
) -> Option<(String, bool)> {
    let runtime = session.runtime()?;
    let document = runtime.document();
    let element = document.get(target)?.element()?;

    if element.namespace != ElementNamespace::Html {
        return None;
    }

    if document
        .get_attribute(target, "disabled")
        .ok()
        .flatten()
        .is_some()
        || document
            .get_attribute(target, "readonly")
            .ok()
            .flatten()
            .is_some()
    {
        return None;
    }

    if element.tag_name.eq_ignore_ascii_case("textarea") {
        let mut value = String::new();
        if let Some(node) = document.get(target) {
            for child in node.children() {
                if let Some(NodeKind::Text(text)) = document.get(*child).map(|node| node.kind()) {
                    value.push_str(text);
                }
            }
        }
        return Some((value, true));
    }

    if !element.tag_name.eq_ignore_ascii_case("input") {
        return None;
    }

    let input_type = document
        .get_attribute(target, "type")
        .ok()
        .flatten()
        .unwrap_or("text")
        .trim()
        .to_ascii_lowercase();

    if !matches!(
        input_type.as_str(),
        "text" | "search" | "email" | "url" | "tel" | "password" | "number"
    ) {
        return None;
    }

    let value = document
        .get_attribute(target, "value")
        .ok()
        .flatten()
        .unwrap_or_default()
        .to_owned();

    Some((value, false))
}

pub(super) fn keyboard_event_data(
    logical_key: &Key,
    physical_key: &PhysicalKey,
    repeat: bool,
    modifiers: ModifiersState,
) -> KeyboardEventData {
    let key = match logical_key {
        Key::Character(value) => value.to_string(),
        Key::Named(NamedKey::Space) => " ".to_owned(),
        Key::Named(named) => format!("{named:?}"),
        Key::Dead(_) => "Dead".to_owned(),
        Key::Unidentified(_) => "Unidentified".to_owned(),
    };

    let code = match physical_key {
        PhysicalKey::Code(code) => format!("{code:?}"),
        PhysicalKey::Unidentified(_) => "Unidentified".to_owned(),
    };

    KeyboardEventData {
        key,
        code,
        repeat,
        shift_key: modifiers.shift_key(),
        ctrl_key: modifiers.control_key(),
        alt_key: modifiers.alt_key(),
        meta_key: modifiers.super_key(),
    }
}

pub(super) fn keyboard_event_target(session: &KatzBrowserSession) -> Option<NodeId> {
    let runtime = session.runtime()?;
    let document = runtime.document();

    Some(document.active_element().unwrap_or_else(|| document.root()))
}

pub(super) fn dispatch_host_keyboard_event(
    session: &mut KatzBrowserSession,
    target: NodeId,
    event_type: &str,
    keyboard: KeyboardEventData,
) -> Result<bool, String> {
    let runtime = session
        .runtime_mut()
        .ok_or_else(|| "No active document runtime".to_owned())?;

    runtime
        .dispatch_keyboard_event(target, event_type, keyboard)
        .map_err(|error| format!("{error:?}"))
}

pub(super) fn dispatch_keyboard_event_for_current_target(
    session: &mut KatzBrowserSession,
    event_type: &str,
    keyboard: KeyboardEventData,
) -> Result<bool, String> {
    let Some(target) = keyboard_event_target(session) else {
        return Ok(true);
    };

    dispatch_host_keyboard_event(session, target, event_type, keyboard)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum KeyboardDefaultAction {
    FocusNext { backwards: bool },
    ScrollBy { x: f32, y: f32 },
    PageScroll { direction: f32 },
    ScrollToVerticalEdge { to_end: bool },
}

#[cfg(test)]
pub(super) fn keyboard_default_action(key: &Key, shift: bool) -> Option<KeyboardDefaultAction> {
    match key {
        Key::Named(NamedKey::Tab) => Some(KeyboardDefaultAction::FocusNext { backwards: shift }),
        Key::Named(NamedKey::ArrowLeft) => {
            Some(KeyboardDefaultAction::ScrollBy { x: -48.0, y: 0.0 })
        }
        Key::Named(NamedKey::ArrowRight) => {
            Some(KeyboardDefaultAction::ScrollBy { x: 48.0, y: 0.0 })
        }
        Key::Named(NamedKey::ArrowDown) => {
            Some(KeyboardDefaultAction::ScrollBy { x: 0.0, y: 48.0 })
        }
        Key::Named(NamedKey::ArrowUp) => Some(KeyboardDefaultAction::ScrollBy { x: 0.0, y: -48.0 }),
        Key::Named(NamedKey::PageDown) => {
            Some(KeyboardDefaultAction::PageScroll { direction: 1.0 })
        }
        Key::Named(NamedKey::PageUp) => Some(KeyboardDefaultAction::PageScroll { direction: -1.0 }),
        Key::Named(NamedKey::Home) => {
            Some(KeyboardDefaultAction::ScrollToVerticalEdge { to_end: false })
        }
        Key::Named(NamedKey::End) => {
            Some(KeyboardDefaultAction::ScrollToVerticalEdge { to_end: true })
        }
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn dispatch_keydown_with_default_action(
    session: &mut KatzBrowserSession,
    key: &Key,
    shift: bool,
    keyboard: KeyboardEventData,
) -> Result<Option<KeyboardDefaultAction>, String> {
    let allowed = dispatch_keyboard_event_for_current_target(session, "keydown", keyboard)?;

    if !allowed {
        return Ok(None);
    }

    Ok(keyboard_default_action(key, shift))
}

#[cfg(test)]
pub(super) fn default_keyboard_event_data(key: KeyboardActivationKey) -> KeyboardEventData {
    let (key_value, code) = match key {
        KeyboardActivationKey::Enter => ("Enter", "Enter"),
        KeyboardActivationKey::Space => (" ", "Space"),
    };

    KeyboardEventData {
        key: key_value.to_owned(),
        code: code.to_owned(),
        repeat: false,
        shift_key: false,
        ctrl_key: false,
        alt_key: false,
        meta_key: false,
    }
}

pub(super) fn keyboard_activation_target(
    session: &KatzBrowserSession,
    target: NodeId,
    key: KeyboardActivationKey,
) -> Option<NodeId> {
    let runtime = session.runtime()?;
    let document = runtime.document();
    let node = document.get(target)?;
    let NodeKind::Element(element) = node.kind() else {
        return None;
    };

    if element.namespace != ElementNamespace::Html {
        return None;
    }

    let tag_name = element.tag_name.to_ascii_lowercase();

    if is_disabled_control(&document, target, &tag_name) {
        return None;
    }

    let input_type = element_attribute(&document, target, "type")
        .unwrap_or_else(|| "text".to_owned())
        .trim()
        .to_ascii_lowercase();

    let activatable = match key {
        KeyboardActivationKey::Enter => {
            (matches!(tag_name.as_str(), "a" | "area") && has_attribute(&document, target, "href"))
                || tag_name == "button"
                || (tag_name == "input"
                    && matches!(input_type.as_str(), "button" | "submit" | "reset" | "image"))
        }
        KeyboardActivationKey::Space => {
            tag_name == "button"
                || (tag_name == "input"
                    && matches!(input_type.as_str(), "button" | "submit" | "reset"))
        }
    };

    activatable.then_some(target)
}

pub(super) fn dispatch_keyboard_activation_click(
    session: &mut KatzBrowserSession,
    target: NodeId,
) -> Result<Option<String>, String> {
    let not_cancelled = dispatch_host_mouse_event(session, target, "click")?;

    if not_cancelled {
        Ok(session.link_destination(target))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
pub(super) fn dispatch_keyboard_activation_key_down(
    session: &mut KatzBrowserSession,
    key: KeyboardActivationKey,
    pending: &mut HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
) -> Result<Option<String>, String> {
    dispatch_keyboard_activation_key_down_with_data(
        session,
        key,
        pending,
        default_keyboard_event_data(key),
    )
}

pub(super) fn dispatch_keyboard_activation_key_down_with_data(
    session: &mut KatzBrowserSession,
    key: KeyboardActivationKey,
    pending: &mut HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
    keyboard: KeyboardEventData,
) -> Result<Option<String>, String> {
    let Some(event_target) = keyboard_event_target(session) else {
        return Ok(None);
    };

    let focused_target = focused_element(session);
    let keydown_allowed = dispatch_host_keyboard_event(session, event_target, "keydown", keyboard)?;

    if let Some(state) = pending.get_mut(&key) {
        // Repeated keydown events must not activate the control repeatedly.
        // A canceled repeat also suppresses a pending Space activation.
        state.keydown_allowed &= keydown_allowed;
        return Ok(None);
    }

    let activation_target = if keydown_allowed {
        focused_target.and_then(|target| keyboard_activation_target(session, target, key))
    } else {
        None
    };

    pending.insert(
        key,
        PendingKeyboardActivation {
            event_target,
            activation_target,
            keydown_allowed,
        },
    );

    if key == KeyboardActivationKey::Enter
        && keydown_allowed
        && focused_target == Some(event_target)
        && focused_element(session) == Some(event_target)
    {
        if let Some(activation_target) = activation_target {
            return dispatch_keyboard_activation_click(session, activation_target);
        }
    }

    Ok(None)
}

#[cfg(test)]
pub(super) fn dispatch_keyboard_activation_key_up(
    session: &mut KatzBrowserSession,
    key: KeyboardActivationKey,
    pending: &mut HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
) -> Result<Option<String>, String> {
    dispatch_keyboard_activation_key_up_with_data(
        session,
        key,
        pending,
        default_keyboard_event_data(key),
    )
}

pub(super) fn dispatch_keyboard_activation_key_up_with_data(
    session: &mut KatzBrowserSession,
    key: KeyboardActivationKey,
    pending: &mut HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
    keyboard: KeyboardEventData,
) -> Result<Option<String>, String> {
    let keyup_target = keyboard_event_target(session);

    let keyup_allowed = if let Some(target) = keyup_target {
        dispatch_host_keyboard_event(session, target, "keyup", keyboard)?
    } else {
        false
    };

    let Some(state) = pending.remove(&key) else {
        return Ok(None);
    };

    if key == KeyboardActivationKey::Space
        && state.keydown_allowed
        && keyup_allowed
        && keyup_target == Some(state.event_target)
        && focused_element(session) == Some(state.event_target)
    {
        if let Some(activation_target) = state.activation_target {
            return dispatch_keyboard_activation_click(session, activation_target);
        }
    }

    Ok(None)
}

/// Dispatch mouseup and click using the same retargeting and cancellation
/// logic used by the GUI. Returns a navigation destination only when the
/// click was not cancelled and its target is an eligible same-window link.
#[cfg(test)]
pub(super) fn complete_mouse_click(
    session: &mut KatzBrowserSession,
    pressed_target: NodeId,
    released_target: NodeId,
) -> Result<Option<String>, String> {
    complete_mouse_click_with_data(
        session,
        pressed_target,
        released_target,
        default_mouse_event_data("mouseup"),
        default_mouse_event_data("click"),
    )
}

pub(super) fn complete_mouse_click_with_data(
    session: &mut KatzBrowserSession,
    pressed_target: NodeId,
    released_target: NodeId,
    mouseup: MouseEventData,
    click: MouseEventData,
) -> Result<Option<String>, String> {
    dispatch_host_mouse_event_with_data(session, released_target, "mouseup", mouseup)?;

    let click_target = {
        let runtime = session
            .runtime()
            .ok_or_else(|| "No active document runtime".to_owned())?;
        let document = runtime.document();

        common_inclusive_ancestor(&document, pressed_target, released_target)
    };

    let Some(click_target) = click_target else {
        return Ok(None);
    };

    let not_cancelled = dispatch_host_mouse_event_with_data(session, click_target, "click", click)?;

    if not_cancelled {
        Ok(session.link_destination(click_target))
    } else {
        Ok(None)
    }
}

pub(super) fn common_inclusive_ancestor(
    document: &Document,
    left: NodeId,
    right: NodeId,
) -> Option<NodeId> {
    if !document.is_connected(left) || !document.is_connected(right) {
        return None;
    }

    let mut left_ancestors = Vec::new();
    let mut current = Some(left);

    while let Some(id) = current {
        left_ancestors.push(id);
        current = document.get(id)?.parent();
    }

    let mut current = Some(right);

    while let Some(id) = current {
        if left_ancestors.contains(&id) {
            return Some(id);
        }
        current = document.get(id)?.parent();
    }

    None
}

/// Hit-test the rendered layout for the topmost element under the pointer,
/// accounting for page scrolling, nested scrolling, and overflow clipping.
pub(super) fn event_target_at_point(
    document: &Document,
    styles: &ComputedStyles,
    layout: &LayoutTree,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    x: f64,
    y: f64,
) -> Option<NodeId> {
    if !x.is_finite() || !y.is_finite() || !page_scroll_y.is_finite() {
        return None;
    }

    let x = x as f32;
    let y = y as f32;

    if !x.is_finite() || !y.is_finite() {
        return None;
    }

    let mut best: Option<(usize, NodeId)> = None;

    // Layout boxes are painted in ascending node order by the renderer.
    // Later matching boxes therefore represent the topmost hit candidate.
    for layout_box in layout.boxes() {
        let node_id = layout_box.node_id;

        let Some(node) = document.get(node_id) else {
            continue;
        };

        if !matches!(node.kind(), NodeKind::Element(_))
            || !layout_box.visible
            || !styles.is_displayed(document, node_id)
            || !styles.is_visible(document, node_id)
        {
            continue;
        }

        if !point_inside_overflow_clips(
            layout,
            styles,
            node_id,
            page_scroll_y,
            scroll_offsets,
            x,
            y,
        ) {
            continue;
        }

        let scroll = effective_gui_scroll(
            layout.ancestor_boxes(node_id),
            page_scroll_y,
            scroll_offsets,
        );

        let rects = if layout_box.display == "inline" && !layout_box.fragments.is_empty() {
            layout_box.fragments.clone()
        } else {
            vec![layout_box.border_box]
        };

        let hit = rects.into_iter().any(|rect| {
            let left = rect.x - scroll.x;
            let right = rect.right() - scroll.x;
            let top = rect.y - scroll.y;
            let bottom = rect.bottom() - scroll.y;

            [left, right, top, bottom]
                .iter()
                .all(|value| value.is_finite())
                && right > left
                && bottom > top
                && x >= left
                && x < right
                && y >= top
                && y < bottom
        });

        if hit && best.is_none_or(|(best_order, _)| node_id.index() >= best_order) {
            best = Some((node_id.index(), node_id));
        }
    }

    best.map(|(_, node_id)| node_id)
}

/// Find the focusable target at a pointer location, walking through
/// ancestors when the directly hit element is not focusable.
pub(super) fn focus_target_at_point(
    document: &Document,
    styles: &ComputedStyles,
    layout: &LayoutTree,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    x: f64,
    y: f64,
) -> Option<NodeId> {
    if !x.is_finite() || !y.is_finite() || !page_scroll_y.is_finite() {
        return None;
    }

    let x = x as f32;
    let y = y as f32;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }

    let targets = collect_mouse_focus_targets(document, styles, layout);
    let mut best: Option<(usize, usize, NodeId)> = None;

    for (node_id, depth, document_order) in targets {
        let Some(layout_box) = layout.get(node_id) else {
            continue;
        };

        if !point_inside_overflow_clips(
            layout,
            styles,
            node_id,
            page_scroll_y,
            scroll_offsets,
            x,
            y,
        ) {
            continue;
        }

        let scroll = effective_gui_scroll(
            layout.ancestor_boxes(node_id),
            page_scroll_y,
            scroll_offsets,
        );

        let mut fragments = layout_box.fragments.clone();
        if fragments.is_empty() {
            fragments.push(layout_box.border_box);
        }

        let hit = fragments.into_iter().any(|rect| {
            let left = rect.x - scroll.x;
            let right = rect.right() - scroll.x;
            let top = rect.y - scroll.y;
            let bottom = rect.bottom() - scroll.y;

            [left, right, top, bottom]
                .iter()
                .all(|value| value.is_finite())
                && x >= left
                && x < right
                && y >= top
                && y < bottom
        });

        if hit {
            let candidate = (depth, document_order, node_id);

            if best.is_none_or(|current| (candidate.0, candidate.1) >= (current.0, current.1)) {
                best = Some(candidate);
            }
        }
    }

    best.map(|(_, _, node_id)| node_id)
}

pub(super) fn focus_next_element(
    session: &mut KatzBrowserSession,
    styles: &ComputedStyles,
    layout: &LayoutTree,
    backwards: bool,
    page_scroll_y: &mut f32,
    scroll_offsets: &mut HashMap<usize, ScrollOffset>,
    viewport: Rect,
) -> Result<Option<bool>, String> {
    let target = {
        let Some(runtime) = session.runtime() else {
            return Ok(None);
        };

        let document = runtime.document();
        let stops = collect_tab_stops(&document, styles, layout);
        next_tab_stop(&stops, document.active_element(), backwards)
    };

    let Some(target) = target else {
        return Ok(None);
    };

    session
        .runtime_mut()
        .ok_or_else(|| "browser runtime is unavailable".to_owned())?
        .focus_element(target)
        .map_err(|error| format!("{error:?}"))?;

    Ok(Some(reveal_focused_element(
        layout,
        styles,
        target,
        page_scroll_y,
        scroll_offsets,
        viewport.width,
        viewport.height,
    )))
}
