pub mod renderer_host;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};

use fontdue::{Font as UiFont, FontSettings};

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fs,
    num::NonZeroU32,
    rc::Rc,
    time::{Duration, Instant},
};

use katz_browser::{KatzBrowserSession, KeyboardEventData, MouseEventData};
use katz_css::{ComputedStyles, MediaContext, MediaType};
use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};
use katz_layout::{LayoutBox, LayoutOptions, LayoutTree, Rect};
use katz_media::{AudioFrame, MediaError, VideoFrame, WebmOpusDecoder, WebmVp9Decoder};
use katz_render::{RenderOptions, Renderer, ScrollOffset};
use softbuffer::{Context, Surface};
use winit::{
    application::ApplicationHandler,
    event::{ElementState, Ime, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    keyboard::{Key, ModifiersState, NamedKey, PhysicalKey},
    window::{Window, WindowId},
};

type WindowRef = Rc<Window>;
type WindowSurface = Surface<OwnedDisplayHandle, WindowRef>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabStop {
    node_id: NodeId,
    tab_index: i32,
    document_order: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum KeyboardActivationKey {
    Enter,
    Space,
}

#[derive(Clone, Copy, Debug)]
struct PendingKeyboardActivation {
    event_target: NodeId,
    activation_target: Option<NodeId>,
    keydown_allowed: bool,
}

mod renderer_input;
pub use renderer_input::RendererInputDispatcher;
fn has_attribute(document: &Document, id: NodeId, name: &str) -> bool {
    document.get_attribute(id, name).ok().flatten().is_some()
}

fn element_attribute(document: &Document, id: NodeId, name: &str) -> Option<String> {
    document
        .get_attribute(id, name)
        .ok()
        .flatten()
        .map(str::to_owned)
}

fn is_naturally_tabbable(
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

fn is_disabled_control(document: &Document, id: NodeId, tag_name: &str) -> bool {
    matches!(tag_name, "button" | "input" | "select" | "textarea")
        && has_attribute(document, id, "disabled")
}

fn collect_tab_stops(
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

fn next_tab_stop(stops: &[TabStop], active: Option<NodeId>, backwards: bool) -> Option<NodeId> {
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

fn collect_mouse_focus_targets(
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

fn point_inside_overflow_clips(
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

fn mouse_event_data(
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

fn mouse_button_mapping(button: MouseButton) -> Option<(i16, u16)> {
    match button {
        MouseButton::Left => Some((0, 1)),
        MouseButton::Middle => Some((1, 4)),
        MouseButton::Right => Some((2, 2)),
        MouseButton::Back => Some((3, 8)),
        MouseButton::Forward => Some((4, 16)),
        MouseButton::Other(_) => None,
    }
}

fn update_mouse_button_mask(buttons: &mut u16, mask: u16, pressed: bool) {
    if pressed {
        *buttons |= mask;
    } else {
        *buttons &= !mask;
    }
}

fn default_mouse_event_data(event_type: &str) -> MouseEventData {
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

fn dispatch_host_mouse_event_with_data(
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
fn dispatch_host_mouse_event(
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

fn focused_element(session: &KatzBrowserSession) -> Option<NodeId> {
    session
        .runtime()
        .and_then(|runtime| runtime.document().active_element())
}

fn page_text_control_value(session: &KatzBrowserSession, target: NodeId) -> Option<(String, bool)> {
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

fn keyboard_event_data(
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

fn keyboard_event_target(session: &KatzBrowserSession) -> Option<NodeId> {
    let runtime = session.runtime()?;
    let document = runtime.document();

    Some(document.active_element().unwrap_or_else(|| document.root()))
}

fn dispatch_host_keyboard_event(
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

fn dispatch_keyboard_event_for_current_target(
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
enum KeyboardDefaultAction {
    FocusNext { backwards: bool },
    ScrollBy { x: f32, y: f32 },
    PageScroll { direction: f32 },
    ScrollToVerticalEdge { to_end: bool },
}

fn keyboard_default_action(key: &Key, shift: bool) -> Option<KeyboardDefaultAction> {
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

fn dispatch_keydown_with_default_action(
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
fn default_keyboard_event_data(key: KeyboardActivationKey) -> KeyboardEventData {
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

fn keyboard_activation_target(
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

fn dispatch_keyboard_activation_click(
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
fn dispatch_keyboard_activation_key_down(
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

fn dispatch_keyboard_activation_key_down_with_data(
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
fn dispatch_keyboard_activation_key_up(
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

fn dispatch_keyboard_activation_key_up_with_data(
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
fn complete_mouse_click(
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

fn complete_mouse_click_with_data(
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

fn common_inclusive_ancestor(document: &Document, left: NodeId, right: NodeId) -> Option<NodeId> {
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
fn event_target_at_point(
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
fn focus_target_at_point(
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

#[derive(Clone, Copy)]
struct ScrollbarThumb {
    y: f32,
    height: f32,
    travel: f32,
}

fn scrollbar_thumb_geometry(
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

fn scrollbar_track_click_offset(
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

fn scrollbar_drag_offset(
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
enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy)]
struct ScrollbarDrag {
    node_index: usize,
    axis: ScrollbarAxis,
    pointer_start: f64,
    initial_offset: f32,
    max_scroll: f32,
    thumb_travel: f32,
}

fn scrollbar_pointer(axis: ScrollbarAxis, x: f64, y: f64) -> f64 {
    match axis {
        ScrollbarAxis::Horizontal => x,
        ScrollbarAxis::Vertical => y,
    }
}

#[derive(Clone, Copy)]
struct ScrollCandidate {
    depth: usize,
    node_index: usize,
    max_x: f32,
    max_y: f32,
    scrollport_height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ScrollRemainder {
    x: f32,
    y: f32,
    changed: bool,
}

fn consume_nested_scroll_deltas(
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
struct ScrollbarDragHit {
    depth: usize,
    drag: ScrollbarDrag,
    target: f32,
}

fn keyboard_page_step(candidates: &[ScrollCandidate], page_height: f32) -> f32 {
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
fn set_nested_scroll_edge(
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

fn scrollbar_drag_hit_at(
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

fn effective_gui_scroll<'a>(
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

fn reveal_axis_delta(target_start: f32, target_end: f32, port_start: f32, port_end: f32) -> f32 {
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

fn reveal_rect_delta(target: Rect, port: Rect) -> ScrollOffset {
    ScrollOffset {
        x: reveal_axis_delta(target.x, target.right(), port.x, port.right()),
        y: reveal_axis_delta(target.y, target.bottom(), port.y, port.bottom()),
    }
}

/// Reveal a focused layout box inside its nearest scroll containers first,
/// then its outer scroll containers, and finally the page viewport.
fn reveal_focused_element(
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

fn focus_next_element(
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

fn begin_scrollbar_drag_at(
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

fn update_scrollbar_drag_at(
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

fn scroll_candidates_at_cursor(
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

fn normalized_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn logical_viewport_size(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
) -> (f32, f32) {
    let scale_factor = normalized_scale_factor(scale_factor);

    (
        (physical_width as f64 / scale_factor) as f32,
        (physical_height as f64 / scale_factor) as f32,
    )
}

fn logical_frame_dimensions(
    physical_width: u32,
    physical_height: u32,
    scale_factor: f64,
) -> (u32, u32) {
    let (width, height) = logical_viewport_size(physical_width, physical_height, scale_factor);

    (
        width.ceil().clamp(1.0, u32::MAX as f32) as u32,
        height.ceil().clamp(1.0, u32::MAX as f32) as u32,
    )
}

fn physical_to_logical_position(
    physical_x: f64,
    physical_y: f64,
    scale_factor: f64,
) -> Option<(f64, f64)> {
    if !physical_x.is_finite() || !physical_y.is_finite() {
        return None;
    }

    let scale_factor = normalized_scale_factor(scale_factor);
    Some((physical_x / scale_factor, physical_y / scale_factor))
}

fn physical_to_logical_delta(
    physical_x: f64,
    physical_y: f64,
    scale_factor: f64,
) -> Option<(f64, f64)> {
    physical_to_logical_position(physical_x, physical_y, scale_factor)
}

fn scale_pixels_bilinear(
    source: &[u32],
    source_width: u32,
    source_height: u32,
    destination: &mut [u32],
    destination_width: u32,
    destination_height: u32,
) -> bool {
    if source_width == 0 || source_height == 0 || destination_width == 0 || destination_height == 0
    {
        return false;
    }

    let Some(source_len) = (source_width as usize).checked_mul(source_height as usize) else {
        return false;
    };
    let Some(destination_len) =
        (destination_width as usize).checked_mul(destination_height as usize)
    else {
        return false;
    };

    if source.len() != source_len || destination.len() != destination_len {
        return false;
    }

    if source_width == destination_width && source_height == destination_height {
        destination.copy_from_slice(source);
        return true;
    }

    let source_width_max = (source_width - 1) as f64;
    let source_height_max = (source_height - 1) as f64;

    for destination_y in 0..destination_height {
        let source_y = (((destination_y as f64 + 0.5) * source_height as f64
            / destination_height as f64)
            - 0.5)
            .clamp(0.0, source_height_max);

        let y0 = source_y.floor() as u32;
        let y1 = (y0 + 1).min(source_height - 1);
        let ty = source_y - y0 as f64;

        for destination_x in 0..destination_width {
            let source_x = (((destination_x as f64 + 0.5) * source_width as f64
                / destination_width as f64)
                - 0.5)
                .clamp(0.0, source_width_max);

            let x0 = source_x.floor() as u32;
            let x1 = (x0 + 1).min(source_width - 1);
            let tx = source_x - x0 as f64;

            let top_left = source[(y0 * source_width + x0) as usize];
            let top_right = source[(y0 * source_width + x1) as usize];
            let bottom_left = source[(y1 * source_width + x0) as usize];
            let bottom_right = source[(y1 * source_width + x1) as usize];

            let interpolate = |shift: u32| -> u32 {
                let top_left = ((top_left >> shift) & 0xff) as f64;
                let top_right = ((top_right >> shift) & 0xff) as f64;
                let bottom_left = ((bottom_left >> shift) & 0xff) as f64;
                let bottom_right = ((bottom_right >> shift) & 0xff) as f64;

                let top = top_left + (top_right - top_left) * tx;
                let bottom = bottom_left + (bottom_right - bottom_left) * tx;

                (top + (bottom - top) * ty).round().clamp(0.0, 255.0) as u32
            };

            let pixel = (interpolate(16) << 16) | (interpolate(8) << 8) | interpolate(0);

            destination[(destination_y * destination_width + destination_x) as usize] = pixel;
        }
    }

    true
}

const TOUCH_DRAG_THRESHOLD_PX: f64 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct TouchGesture {
    finger_id: u64,
    start_x: f64,
    start_y: f64,
    last_x: f64,
    last_y: f64,
    dragging: bool,
}

impl TouchGesture {
    fn new(finger_id: u64, x: f64, y: f64) -> Self {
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
    fn move_to(&mut self, x: f64, y: f64) -> Option<(f64, f64)> {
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

const TOOLBAR_HEIGHT: f32 = 84.0;
const TOOLBAR_HEIGHT_PX: u32 = 84;

const TOOLBAR_BACKGROUND: u32 = 0x0018202b;
const TOOLBAR_BUTTON: u32 = 0x00303d4d;
const TOOLBAR_BUTTON_DISABLED: u32 = 0x00232c37;
const TOOLBAR_INPUT: u32 = 0x000e151e;
const TOOLBAR_TEXT: u32 = 0x00e7edf5;
const TOOLBAR_MUTED: u32 = 0x009eacbd;
const TOOLBAR_BORDER: u32 = 0x00465365;
const TOOLBAR_ACCENT: u32 = 0x004b9cff;

#[derive(Clone, Copy, Debug)]
struct UiRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl UiRect {
    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.x as f64
            && y >= self.y as f64
            && x < self.x.saturating_add(self.width) as f64
            && y < self.y.saturating_add(self.height) as f64
    }
}

struct ToolbarGeometry {
    back: UiRect,
    forward: UiRect,
    reload: UiRect,
    address: UiRect,
    go: UiRect,
}

fn toolbar_geometry(width: u32) -> ToolbarGeometry {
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

struct BrowserToolbar {
    address: String,
    page_title: String,
    address_focused: bool,
    select_all: bool,
    cursor: usize,
}

impl BrowserToolbar {
    fn new(address: String, page_title: String) -> Self {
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

fn fill_ui_rect(pixels: &mut [u32], width: u32, height: u32, rect: UiRect, color: u32) {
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

fn blend_ui_rect(pixels: &mut [u32], width: u32, height: u32, rect: UiRect, color: u32, alpha: u8) {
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

fn stroke_ui_rect(pixels: &mut [u32], width: u32, height: u32, rect: UiRect, color: u32) {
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

fn blend_ui_pixel(destination: &mut u32, color: u32, alpha: u8) {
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
fn draw_ui_text(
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

fn measure_ui_text(font: &UiFont, text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|character| font.rasterize(character, font_size).0.advance_width)
        .sum()
}

// This drawing helper needs several independent renderer inputs.
#[allow(clippy::too_many_arguments)]
fn draw_page_input_feedback(
    font: &UiFont,
    layout: &LayoutTree,
    session: &KatzBrowserSession,
    edit: PageInputEdit,
    scroll_offsets: &HashMap<usize, ScrollOffset>,
    page_scroll_y: f32,
    pixels: &mut [u32],
    width: u32,
    height: u32,
    toolbar_height: u32,
) {
    let Some((value, _)) = page_text_control_value(session, edit.node_id) else {
        return;
    };

    let Some(control) = layout.get(edit.node_id) else {
        return;
    };

    let text_fragment = layout
        .fragments()
        .iter()
        .find(|fragment| fragment.node_id == edit.node_id && !fragment.text.is_empty());

    let displayed_text = text_fragment
        .map(|fragment| fragment.text.as_str())
        .unwrap_or("");

    // Layout may clip long input text to the available control width.
    let displayed_char_count = displayed_text.chars().count();

    let byte_to_char = |offset: usize| {
        let safe_offset = offset.min(value.len());
        value
            .get(..safe_offset)
            .map(|prefix| prefix.chars().count())
            .unwrap_or_else(|| value.chars().count())
            .min(displayed_char_count)
    };

    let cursor_char = byte_to_char(edit.cursor);

    let (selection_start, selection_end) = edit
        .selection
        .map(|(start, end)| {
            let start = byte_to_char(start);
            let end = byte_to_char(end);
            (start.min(end), start.max(end))
        })
        .unwrap_or((cursor_char, cursor_char));

    // Add page and ancestor scroll offsets so feedback follows the control.
    let mut scroll_x = 0.0_f32;
    let mut scroll_y = page_scroll_y.max(0.0);

    for ancestor in layout.ancestor_boxes(edit.node_id) {
        if let Some(offset) = scroll_offsets.get(&ancestor.node_id.index()) {
            if offset.x.is_finite() {
                scroll_x += offset.x.max(0.0);
            }
            if offset.y.is_finite() {
                scroll_y += offset.y.max(0.0);
            }
        }
    }

    let font_size = 16.0_f32;
    let text_x = text_fragment
        .map(|fragment| fragment.rect.x)
        .unwrap_or(control.content_box.x + 4.0);

    let text_y = text_fragment
        .map(|fragment| fragment.rect.y)
        .unwrap_or_else(|| {
            control.content_box.y + ((control.content_box.height - font_size) * 0.5).max(0.0)
        });

    let text_height = text_fragment
        .map(|fragment| fragment.rect.height)
        .unwrap_or(font_size)
        .max(1.0);

    let prefix_for = |character_count: usize| -> String {
        displayed_text.chars().take(character_count).collect()
    };

    let position_for = |character_count: usize| {
        text_x + measure_ui_text(font, &prefix_for(character_count), font_size)
    };

    let frame_x = |x: f32| (x - scroll_x).round();
    let frame_y = (text_y - scroll_y + toolbar_height as f32).round();

    // Draw selection first, leaving the glyphs legible through the blue tint.
    if selection_end > selection_start {
        let start_x = frame_x(position_for(selection_start));
        let end_x = frame_x(position_for(selection_end));

        let left = start_x.min(end_x).max(0.0) as u32;
        let right = end_x.max(start_x).max(0.0) as u32;
        let top = frame_y.max(0.0) as u32;
        let bottom = (frame_y + text_height).max(0.0) as u32;

        if right > left && bottom > top {
            blend_ui_rect(
                pixels,
                width,
                height,
                UiRect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                },
                0x003b82f6,
                115,
            );
        }
    }

    // Draw a clearly visible caret. It remains at the selection end.
    let caret_x = frame_x(position_for(cursor_char));
    let content_left = frame_x(control.content_box.x + 1.0);
    let content_right = frame_x(control.content_box.right() - 1.0);
    let caret_x = caret_x.clamp(content_left, content_right.max(content_left));

    let caret_y = frame_y.max(0.0);
    let caret_height = text_height.round().clamp(2.0, 40.0) as u32;

    fill_ui_rect(
        pixels,
        width,
        height,
        UiRect {
            x: caret_x.max(0.0) as u32,
            y: caret_y as u32,
            width: 2,
            height: caret_height,
        },
        0x002563eb,
    );
}

fn draw_toolbar(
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

fn document_page_title(session: &KatzBrowserSession) -> Option<String> {
    fn find_title(document: &Document, id: NodeId) -> Option<NodeId> {
        let node = document.get(id)?;

        if let NodeKind::Element(element) = node.kind() {
            if element.tag_name.eq_ignore_ascii_case("title") {
                return Some(id);
            }
        }

        for child in node.children() {
            if let Some(title) = find_title(document, *child) {
                return Some(title);
            }
        }

        None
    }

    fn collect_text(document: &Document, id: NodeId, output: &mut String) {
        let Some(node) = document.get(id) else {
            return;
        };

        match node.kind() {
            NodeKind::Text(value) => output.push_str(value),
            _ => {
                for child in node.children() {
                    collect_text(document, *child, output);
                }
            }
        }
    }

    let document = session.runtime()?.document();
    let title_id = find_title(&document, document.root())?;

    let mut title = String::new();
    collect_text(&document, title_id, &mut title);

    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

fn normalize_address(input: &str) -> Result<String, String> {
    let address = input.trim();

    if address.is_empty() {
        return Err("Enter a website address.".to_owned());
    }

    if address.chars().any(char::is_whitespace) {
        return Err(
            "Website addresses cannot contain spaces. Search is not available yet.".to_owned(),
        );
    }

    if address.starts_with("//") {
        return Ok(format!("https:{address}"));
    }

    if address.contains("://") {
        return Ok(address.to_owned());
    }

    Ok(format!("https://{address}"))
}

fn previous_char_boundary(text: &str, cursor: usize) -> usize {
    text.get(..cursor)
        .and_then(|prefix| prefix.char_indices().last())
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn next_char_boundary(text: &str, cursor: usize) -> usize {
    text.get(cursor..)
        .and_then(|suffix| suffix.char_indices().next())
        .map(|(index, character)| cursor + index + character.len_utf8())
        .unwrap_or(text.len())
}

fn key_matches_character(key: &Key, expected: &str) -> bool {
    matches!(
        key,
        Key::Character(character)
            if character.as_str().eq_ignore_ascii_case(expected)
    )
}

#[derive(Clone, Copy, Debug)]
struct PageInputEdit {
    node_id: NodeId,
    cursor: usize,
    selection: Option<(usize, usize)>,
}

// Prebuffer 2.5 seconds to cover WSLg's large PulseAudio callbacks.
const AUDIO_STARTUP_BUFFER_MS: u64 = 2_500;
const AUDIO_RING_BUFFER_SECONDS: usize = 4;

/// Counts audio output starvation without blocking the real-time callback.
#[derive(Default)]
struct AudioUnderrunStats {
    silent_frames: AtomicU64,
    callbacks: AtomicU64,
    output_callbacks: AtomicU64,
    output_frames: Arc<AtomicU64>,
    max_callback_frames: AtomicU64,
}

impl AudioUnderrunStats {
    fn record_output_callback(&self, output_samples: usize, channels: usize) {
        if channels == 0 {
            return;
        }

        let frames = output_samples.div_ceil(channels) as u64;
        self.output_callbacks.fetch_add(1, Ordering::Relaxed);
        self.output_frames.fetch_add(frames, Ordering::Relaxed);
        self.max_callback_frames
            .fetch_max(frames, Ordering::Relaxed);
    }

    fn callback_snapshot(&self) -> (u64, u64, u64) {
        (
            self.output_callbacks.load(Ordering::Relaxed),
            self.output_frames.load(Ordering::Relaxed),
            self.max_callback_frames.load(Ordering::Relaxed),
        )
    }

    fn record_underrun(&self, missing_samples: usize, channels: usize) {
        if missing_samples == 0 || channels == 0 {
            return;
        }

        let missing_frames = missing_samples.div_ceil(channels);
        self.silent_frames
            .fetch_add(missing_frames as u64, Ordering::Relaxed);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> (u64, u64) {
        (
            self.silent_frames.load(Ordering::Relaxed),
            self.callbacks.load(Ordering::Relaxed),
        )
    }
}

/// Media clock driven by frames submitted to the audio output device.
#[derive(Clone)]
struct AudioPlaybackClock {
    output_frames: Arc<AtomicU64>,
    sample_rate: u32,
}

impl AudioPlaybackClock {
    fn new(output_frames: Arc<AtomicU64>, sample_rate: u32) -> Self {
        Self {
            output_frames,
            sample_rate,
        }
    }

    fn media_time_seconds(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }

        self.output_frames.load(Ordering::Relaxed) as f64 / f64::from(self.sample_rate)
    }
}

/// Keeps the audio output stream alive for the lifetime of video playback.
struct LocalAudioPlayback {
    _stream: cpal::Stream,
    _worker_thread: thread::JoinHandle<()>,
    underrun_stats: Arc<AudioUnderrunStats>,
    output_rate: u32,
    clock: AudioPlaybackClock,
}

impl LocalAudioPlayback {
    fn spawn(path: &Path) -> Result<Option<Self>, Box<dyn Error>> {
        // Video-only WebM files remain valid playback inputs.
        let decoder = match WebmOpusDecoder::open(path) {
            Ok(decoder) => decoder,
            Err(MediaError::Unsupported(message)) => {
                eprintln!("Audio playback unavailable: {message}");
                return Ok(None);
            }
            Err(error) => return Err(Box::new(error)),
        };

        Self::spawn_decoder(decoder)
    }

    fn spawn_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Option<Self>, Box<dyn Error>> {
        let decoder = match WebmOpusDecoder::from_shared_bytes(bytes) {
            Ok(decoder) => decoder,
            Err(MediaError::Unsupported(message)) => {
                eprintln!("Remote audio unavailable: {message}");
                return Ok(None);
            }
            Err(error) => return Err(Box::new(error)),
        };

        Self::spawn_decoder(decoder)
    }

    fn spawn_decoder(decoder: WebmOpusDecoder) -> Result<Option<Self>, Box<dyn Error>> {
        // Use the platform's default native audio backend.
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| io::Error::other("No default audio output device found."))?;

        let supported_config = device.default_output_config()?;
        let sample_format = supported_config.sample_format();
        let config: cpal::StreamConfig = supported_config.into();

        let output_rate = config.sample_rate;
        let output_channels = usize::from(config.channels);

        if output_rate == 0 || output_channels == 0 || output_channels > 8 {
            return Err(io::Error::other("Unsupported audio output dimensions.").into());
        }

        // Allocate four seconds of interleaved samples before playback.
        let ring_capacity = usize::try_from(output_rate)
            .ok()
            .and_then(|rate| rate.checked_mul(output_channels))
            .and_then(|samples_per_second| {
                samples_per_second.checked_mul(AUDIO_RING_BUFFER_SECONDS)
            })
            .ok_or_else(|| io::Error::other("Audio ring buffer capacity overflow."))?;

        let (producer, consumer) = RingBuffer::<f32>::new(ring_capacity);
        let (ready_sender, ready_receiver) = sync_channel(1);

        let worker_thread = thread::Builder::new()
            .name("katz-opus-audio".to_owned())
            .spawn(move || {
                decode_audio_file(
                    decoder,
                    producer,
                    ready_sender,
                    output_rate,
                    output_channels,
                );
            })?;

        // Start the device only after the decoder has queued initial audio.
        ready_receiver
            .recv_timeout(Duration::from_secs(3))
            .map_err(|error| {
                io::Error::other(format!(
                    "Opus audio decoder did not prebuffer playback: {error}"
                ))
            })?;

        let underrun_stats = Arc::new(AudioUnderrunStats::default());
        let clock = AudioPlaybackClock::new(Arc::clone(&underrun_stats.output_frames), output_rate);

        let stream_result = match sample_format {
            cpal::SampleFormat::F32 => build_audio_stream::<f32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I16 => build_audio_stream::<i16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U16 => build_audio_stream::<u16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I32 => build_audio_stream::<i32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U32 => build_audio_stream::<u32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I8 => build_audio_stream::<i8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U8 => build_audio_stream::<u8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::F64 => build_audio_stream::<f64>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            format => {
                return Err(io::Error::other(format!(
                    "Unsupported audio output sample format: {format}"
                ))
                .into());
            }
        };

        let stream = stream_result?;

        stream.play()?;

        eprintln!(
            "Audio output started: {output_rate} Hz, {output_channels} channels, {sample_format}"
        );

        Ok(Some(Self {
            _stream: stream,
            _worker_thread: worker_thread,
            underrun_stats,
            output_rate,
            clock,
        }))
    }
}

impl Drop for LocalAudioPlayback {
    fn drop(&mut self) {
        let _ = self._stream.pause();

        let (silent_frames, underrun_callbacks) = self.underrun_stats.snapshot();
        let (output_callbacks, output_frames, max_callback_frames) =
            self.underrun_stats.callback_snapshot();

        let silent_ms = silent_frames as f64 * 1_000.0 / f64::from(self.output_rate);
        let max_callback_ms = max_callback_frames as f64 * 1_000.0 / f64::from(self.output_rate);

        let average_callback_frames = output_frames
            .checked_div(output_callbacks)
            .unwrap_or_default();
        let average_callback_ms =
            average_callback_frames as f64 * 1_000.0 / f64::from(self.output_rate);

        eprintln!(
            "Audio playback diagnostics: {underrun_callbacks} underrun callbacks, {silent_frames} silent frames ({silent_ms:.2} ms); {output_callbacks} total callbacks, average {average_callback_frames} frames ({average_callback_ms:.2} ms), maximum {max_callback_frames} frames ({max_callback_ms:.2} ms) per callback."
        );
    }
}

/// Creates a CPAL stream whose callback consumes samples from an SPSC ring.
fn build_audio_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    consumer: Consumer<f32>,
    underrun_stats: Arc<AudioUnderrunStats>,
    output_channels: usize,
) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let mut consumer = consumer;

    device.build_output_stream::<T, _, _>(
        config,
        move |output: &mut [T], _| {
            fill_audio_output(output, &mut consumer, &underrun_stats, output_channels);
        },
        |error| {
            eprintln!("Audio output stream error: {error}");
        },
        None,
    )
}

/// Reads from the ring without allocating or waiting for the producer.
fn fill_audio_output<T>(
    output: &mut [T],
    consumer: &mut Consumer<f32>,
    underrun_stats: &AudioUnderrunStats,
    output_channels: usize,
) where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    underrun_stats.record_output_callback(output.len(), output_channels);

    let mut written = 0_usize;

    while written < output.len() {
        match consumer.pop() {
            Ok(value) => {
                output[written] = T::from_sample(value.clamp(-1.0, 1.0));
                written += 1;
            }
            Err(_) => {
                if !consumer.is_abandoned() {
                    underrun_stats.record_underrun(output.len() - written, output_channels);
                }

                for sample in &mut output[written..] {
                    *sample = T::from_sample(0.0_f32);
                }
                return;
            }
        }
    }
}

/// Writes samples into the ring on the decoder worker thread.
fn push_audio_samples(producer: &mut Producer<f32>, mut samples: &[f32]) -> Result<(), String> {
    while !samples.is_empty() {
        if producer.is_abandoned() {
            return Err("Audio output consumer was closed.".to_owned());
        }

        let (written, remaining) = producer.push_partial_slice(samples);

        if written.is_empty() {
            // Only the background worker waits when the ring is full.
            thread::sleep(Duration::from_millis(1));
        } else {
            samples = remaining;
        }
    }

    Ok(())
}

/// Decodes Opus packets and writes interleaved samples to the SPSC ring.
fn decode_audio_file(
    mut decoder: WebmOpusDecoder,
    mut producer: Producer<f32>,
    ready_sender: SyncSender<()>,
    output_rate: u32,
    output_channels: usize,
) {
    let mut ready_sender = Some(ready_sender);
    let mut queued_frames = 0_u64;
    let startup_frames = u64::from(output_rate) * AUDIO_STARTUP_BUFFER_MS / 1_000;
    let mut pending_samples = Vec::new();

    let fade_samples = audio_fade_frames(output_rate).saturating_mul(output_channels);

    let result = (|| -> Result<(), String> {
        while let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            let samples = convert_audio_frame(frame, output_rate, output_channels)?;

            if samples.is_empty() {
                continue;
            }

            // Retain the final 80 ms for a smooth fade across packet boundaries.
            pending_samples.extend(samples);

            if pending_samples.len() > fade_samples {
                let send_sample_count = pending_samples.len() - fade_samples;
                let outgoing_samples: Vec<f32> =
                    pending_samples.drain(..send_sample_count).collect();
                let outgoing_frames = (outgoing_samples.len() / output_channels) as u64;

                push_audio_samples(&mut producer, &outgoing_samples)?;

                queued_frames = queued_frames.saturating_add(outgoing_frames);

                if queued_frames >= startup_frames {
                    if let Some(ready) = ready_sender.take() {
                        let _ = ready.send(());
                    }
                }
            }
        }

        Ok(())
    })();

    if !pending_samples.is_empty() {
        let final_frames = (pending_samples.len() / output_channels) as u64;
        fade_out_audio(&mut pending_samples, output_rate, output_channels);

        if let Err(error) = push_audio_samples(&mut producer, &pending_samples) {
            eprintln!("Opus audio worker stopped: {error}");
            return;
        }

        queued_frames = queued_frames.saturating_add(final_frames);

        if queued_frames >= startup_frames {
            if let Some(ready) = ready_sender.take() {
                let _ = ready.send(());
            }
        }
    }

    // Dropping the producer marks end-of-stream for the audio callback.
    drop(producer);

    if let Some(ready) = ready_sender.take() {
        let _ = ready.send(());
    }

    if let Err(error) = result {
        eprintln!("Opus audio worker stopped: {error}");
    }
}

/// Returns the number of frames in an 80 ms audio fade.
fn audio_fade_frames(sample_rate: u32) -> usize {
    (sample_rate as usize * 80 / 1_000).max(1)
}

/// Smoothly fades the end of interleaved audio over 80 ms.
fn fade_out_audio(samples: &mut [f32], sample_rate: u32, channels: usize) {
    if channels == 0 {
        return;
    }

    let total_frames = samples.len() / channels;
    let fade_frames = audio_fade_frames(sample_rate).min(total_frames);

    if fade_frames == 0 {
        return;
    }

    let fade_start = total_frames - fade_frames;

    for frame in 0..fade_frames {
        let progress = (frame + 1) as f32 / fade_frames as f32;
        let gain = 0.5 * (1.0 + (std::f32::consts::PI * progress).cos());

        for channel in 0..channels {
            samples[(fade_start + frame) * channels + channel] *= gain;
        }
    }
}

/// Resamples an interleaved Opus packet and maps it to the output channel layout.
fn convert_audio_frame(
    frame: AudioFrame,
    output_rate: u32,
    output_channels: usize,
) -> Result<Vec<f32>, String> {
    if frame.sample_rate == 0
        || frame.channels == 0
        || frame.channels > 8
        || output_rate == 0
        || output_channels == 0
        || output_channels > 8
        || frame.samples.len() % frame.channels != 0
    {
        return Err("Invalid decoded audio dimensions.".to_owned());
    }

    let source_frames = frame.samples.len() / frame.channels;

    if source_frames == 0 {
        return Ok(Vec::new());
    }

    let output_frames = ((source_frames as u64 * u64::from(output_rate)
        + u64::from(frame.sample_rate) / 2)
        / u64::from(frame.sample_rate)) as usize;

    let output_len = output_frames
        .checked_mul(output_channels)
        .ok_or_else(|| "Resampled audio buffer size overflow.".to_owned())?;

    let mut output = Vec::with_capacity(output_len);

    for output_frame in 0..output_frames {
        let source_position =
            output_frame as f64 * f64::from(frame.sample_rate) / f64::from(output_rate);

        let first = (source_position.floor() as usize).min(source_frames - 1);
        let second = (first + 1).min(source_frames - 1);
        let fraction = (source_position - first as f64) as f32;

        let mut interpolated = [0.0_f32; 8];

        for (channel, sample) in interpolated.iter_mut().enumerate().take(frame.channels) {
            let a = frame.samples[first * frame.channels + channel];
            let b = frame.samples[second * frame.channels + channel];
            let value = a + (b - a) * fraction;

            if !value.is_finite() {
                return Err("Decoded audio contains a non-finite sample.".to_owned());
            }

            *sample = value.clamp(-1.0, 1.0);
        }

        if output_channels == 1 {
            let mono = interpolated[..frame.channels].iter().sum::<f32>() / frame.channels as f32;

            output.push(mono);
        } else {
            for channel in 0..output_channels {
                let source_channel = if frame.channels == 1 {
                    0
                } else {
                    channel.min(frame.channels - 1)
                };

                output.push(interpolated[source_channel]);
            }
        }
    }

    Ok(output)
}

enum VideoWorkerMessage {
    Frame(GuiVideoFrame),
    Finished,
    Failed(String),
}

/// Decodes WebM frames away from the GUI event loop.
/// The bounded channel limits queued decoded-frame memory.
struct LocalVideoPlayback {
    receiver: Receiver<VideoWorkerMessage>,
    current_frame: Option<GuiVideoFrame>,
    next_frame: Option<GuiVideoFrame>,
    started_at: Option<Instant>,
    media_start_seconds: Option<f64>,
    audio_clock: Option<AudioPlaybackClock>,
    finished: bool,
}

impl LocalVideoPlayback {
    fn spawn(path: &Path) -> Result<Self, Box<dyn Error>> {
        let path = path.to_path_buf();
        let (sender, receiver) = sync_channel(2);

        let _worker_thread = thread::Builder::new()
            .name("katz-vp9-decoder".to_owned())
            .spawn(move || decode_video_file(path, sender))?;

        Ok(Self {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            media_start_seconds: None,
            audio_clock: None,
            finished: false,
        })
    }

    fn spawn_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Self, Box<dyn Error>> {
        let (sender, receiver) = sync_channel(2);

        let _worker_thread = thread::Builder::new()
            .name("katz-vp9-network-decoder".to_owned())
            .spawn(move || decode_video_shared_bytes(bytes, sender))?;

        Ok(Self {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            media_start_seconds: None,
            audio_clock: None,
            finished: false,
        })
    }

    fn frame(&self) -> Option<&GuiVideoFrame> {
        self.current_frame.as_ref()
    }

    fn receive_next_frame(&mut self) -> Result<(), String> {
        if self.next_frame.is_some() || self.finished {
            return Ok(());
        }

        match self.receiver.try_recv() {
            Ok(VideoWorkerMessage::Frame(frame)) => {
                self.next_frame = Some(frame);
            }
            Ok(VideoWorkerMessage::Finished) => {
                self.finished = true;
            }
            Ok(VideoWorkerMessage::Failed(error)) => {
                self.finished = true;
                return Err(error);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.finished = true;
            }
        }

        Ok(())
    }

    fn frame_media_offset(&self, frame: &GuiVideoFrame) -> f64 {
        let timestamp = frame
            .timestamp_seconds
            .filter(|seconds| seconds.is_finite())
            .or(self.media_start_seconds)
            .unwrap_or(0.0);

        let media_start = self.media_start_seconds.unwrap_or(timestamp);
        (timestamp - media_start).clamp(0.0, 86_400.0)
    }

    fn frame_deadline(&self, frame: &GuiVideoFrame) -> Instant {
        let delay = Duration::from_secs_f64(self.frame_media_offset(frame));

        self.started_at
            .and_then(|start| start.checked_add(delay))
            .unwrap_or_else(Instant::now)
    }

    fn frame_is_due(&self, frame: &GuiVideoFrame, now: Instant) -> bool {
        if let Some(clock) = &self.audio_clock {
            self.frame_media_offset(frame) <= clock.media_time_seconds()
        } else {
            self.frame_deadline(frame) <= now
        }
    }

    fn next_frame_deadline(&self, now: Instant) -> Option<Instant> {
        let frame = self.next_frame.as_ref()?;

        if let Some(clock) = &self.audio_clock {
            let remaining = (self.frame_media_offset(frame) - clock.media_time_seconds()).max(0.0);

            Some(
                now.checked_add(Duration::from_secs_f64(remaining))
                    .unwrap_or(now),
            )
        } else {
            Some(self.frame_deadline(frame))
        }
    }

    /// Presents the newest frame whose timestamp is due.
    /// Frames that are already late are skipped instead of shown in a burst.
    fn advance(&mut self, now: Instant) -> Result<bool, String> {
        let mut changed = false;

        if self.current_frame.is_none() {
            self.receive_next_frame()?;

            let Some(frame) = self.next_frame.take() else {
                return Ok(false);
            };

            self.media_start_seconds = Some(
                frame
                    .timestamp_seconds
                    .filter(|seconds| seconds.is_finite())
                    .unwrap_or(0.0),
            );
            self.started_at = Some(now);
            self.current_frame = Some(frame);
            changed = true;
        }

        while {
            self.receive_next_frame()?;
            self.next_frame
                .as_ref()
                .is_some_and(|frame| self.frame_is_due(frame, now))
        } {
            self.current_frame = self.next_frame.take();
            changed = true;
        }

        Ok(changed)
    }
}

/// Demuxes and decodes the video on the worker thread.
/// GUI-ready video frame using the renderer's packed 0x00RRGGBB format.
struct GuiVideoFrame {
    width: u32,
    height: u32,
    timestamp_seconds: Option<f64>,
    pixels: Vec<u32>,
}

/// Convert decoder RGBA bytes to packed RGB pixels.
/// This work happens on the decoder worker, not during window drawing.
fn prepare_video_frame(frame: VideoFrame) -> Result<GuiVideoFrame, String> {
    if frame.width == 0 || frame.height == 0 {
        return Err("Decoded video frame has zero dimensions.".to_owned());
    }

    let pixel_count = (frame.width as usize)
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "Decoded frame pixel count overflow.".to_owned())?;

    let expected_bytes = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "Decoded RGBA buffer size overflow.".to_owned())?;

    if frame.rgba.len() != expected_bytes {
        return Err(format!(
            "Decoded RGBA buffer has {} bytes; expected {expected_bytes}.",
            frame.rgba.len()
        ));
    }

    let mut pixels = Vec::with_capacity(pixel_count);

    for rgba in frame.rgba.chunks_exact(4) {
        pixels.push((u32::from(rgba[0]) << 16) | (u32::from(rgba[1]) << 8) | u32::from(rgba[2]));
    }

    Ok(GuiVideoFrame {
        width: frame.width,
        height: frame.height,
        timestamp_seconds: frame.timestamp_seconds(),
        pixels,
    })
}

/// Demuxes, decodes and prepares video frames on the worker thread.
fn decode_video_file(path: PathBuf, sender: SyncSender<VideoWorkerMessage>) {
    let result = (|| -> Result<(), String> {
        let mut decoder = WebmVp9Decoder::open(&path).map_err(|error| error.to_string())?;

        while let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            let frame = prepare_video_frame(frame)?;

            sender
                .send(VideoWorkerMessage::Frame(frame))
                .map_err(|_| "Video playback receiver was closed.".to_owned())?;
        }

        Ok(())
    })();

    let message = match result {
        Ok(()) => VideoWorkerMessage::Finished,
        Err(error) => VideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(message);
}

/// Decodes a shared network response away from the GUI event loop.
fn decode_video_shared_bytes(bytes: Arc<Vec<u8>>, sender: SyncSender<VideoWorkerMessage>) {
    let result = (|| -> Result<(), String> {
        let mut decoder =
            WebmVp9Decoder::from_shared_bytes(bytes).map_err(|error| error.to_string())?;

        while let Some(frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            let frame = prepare_video_frame(frame)?;

            sender
                .send(VideoWorkerMessage::Frame(frame))
                .map_err(|_| "Video playback receiver was closed.".to_owned())?;
        }

        Ok(())
    })();

    let message = match result {
        Ok(()) => VideoWorkerMessage::Finished,
        Err(error) => VideoWorkerMessage::Failed(error),
    };

    let _ = sender.send(message);
}

/// Draw a video frame over the page area, preserving its aspect ratio.
/// The browser toolbar remains untouched.
fn draw_video_frame(
    frame: &GuiVideoFrame,
    destination: &mut [u32],
    width: u32,
    height: u32,
    toolbar_height: u32,
) -> bool {
    if width == 0 || height == 0 || frame.width == 0 || frame.height == 0 {
        return false;
    }

    let width_usize = width as usize;
    let height_usize = height as usize;

    let Some(destination_len) = width_usize.checked_mul(height_usize) else {
        return false;
    };
    if destination.len() != destination_len {
        return false;
    }

    let Some(source_len) = (frame.width as usize).checked_mul(frame.height as usize) else {
        return false;
    };
    if frame.pixels.len() != source_len {
        return false;
    }

    let top = toolbar_height.min(height);
    let content_height = height - top;
    if content_height == 0 {
        return false;
    }

    // Clear the video viewport and letterbox areas.
    for row in destination.chunks_exact_mut(width_usize).skip(top as usize) {
        row.fill(0);
    }

    let scale_x = f64::from(width) / f64::from(frame.width);
    let scale_y = f64::from(content_height) / f64::from(frame.height);
    let scale = scale_x.min(scale_y);

    let display_width = (f64::from(frame.width) * scale)
        .round()
        .clamp(1.0, f64::from(width)) as u32;
    let display_height = (f64::from(frame.height) * scale)
        .round()
        .clamp(1.0, f64::from(content_height)) as u32;

    let x_offset = (width - display_width) / 2;
    let y_offset = top + (content_height - display_height) / 2;

    let source_width = frame.width as usize;
    let source_height = frame.height as usize;
    let display_width_usize = display_width as usize;

    let source_width_max = (frame.width - 1) as f64;
    let source_height_max = (frame.height - 1) as f64;

    for destination_y in 0..display_height {
        let source_y = (((f64::from(destination_y) + 0.5) * f64::from(frame.height)
            / f64::from(display_height))
            - 0.5)
            .clamp(0.0, source_height_max);

        let y0 = source_y.floor() as usize;
        let y1 = (y0 + 1).min(source_height - 1);
        let ty = source_y - y0 as f64;

        let destination_start =
            (y_offset as usize + destination_y as usize) * width_usize + x_offset as usize;

        for destination_x in 0..display_width {
            let source_x = (((f64::from(destination_x) + 0.5) * f64::from(frame.width)
                / f64::from(display_width))
                - 0.5)
                .clamp(0.0, source_width_max);

            let x0 = source_x.floor() as usize;
            let x1 = (x0 + 1).min(source_width - 1);
            let tx = source_x - x0 as f64;

            let top_left = frame.pixels[y0 * source_width + x0];
            let top_right = frame.pixels[y0 * source_width + x1];
            let bottom_left = frame.pixels[y1 * source_width + x0];
            let bottom_right = frame.pixels[y1 * source_width + x1];

            let interpolate = |shift: u32| -> u32 {
                let tl = f64::from((top_left >> shift) & 0xff);
                let tr = f64::from((top_right >> shift) & 0xff);
                let bl = f64::from((bottom_left >> shift) & 0xff);
                let br = f64::from((bottom_right >> shift) & 0xff);

                let upper = tl + (tr - tl) * tx;
                let lower = bl + (br - bl) * tx;

                (upper + (lower - upper) * ty).round().clamp(0.0, 255.0) as u32
            };

            let pixel = (interpolate(16) << 16) | (interpolate(8) << 8) | interpolate(0);

            let index = destination_start + destination_x as usize;
            if let Some(slot) = destination.get_mut(index) {
                *slot = pixel;
            } else {
                return false;
            }
        }

        // Defensive check for the end of the destination row.
        if destination_start + display_width_usize > destination.len() {
            return false;
        }
    }

    true
}

struct KatzGui {
    context: Context<OwnedDisplayHandle>,
    window: Option<WindowRef>,
    surface: Option<WindowSurface>,
    session: KatzBrowserSession,
    renderer: Renderer,
    video: Option<LocalVideoPlayback>,
    _audio: Option<LocalAudioPlayback>,
    pending_remote_audio: Option<Receiver<Result<Option<LocalAudioPlayback>, String>>>,
    ui_font: UiFont,
    toolbar: BrowserToolbar,
    page_input: Option<PageInputEdit>,
    history: Vec<String>,
    history_index: usize,
    layout: Option<LayoutTree>,
    styles: Option<ComputedStyles>,
    scroll_y: f32,
    scroll_offsets: HashMap<usize, ScrollOffset>,
    dragging_scrollbar: Option<ScrollbarDrag>,
    cursor_position: Option<(f64, f64)>,
    mouse_buttons: u16,
    active_touches: HashSet<u64>,
    touch_gesture: Option<TouchGesture>,
    touch_suppressed: bool,
    mouse_down_target: Option<NodeId>,
    keyboard_activations: HashMap<KeyboardActivationKey, PendingKeyboardActivation>,
    modifiers: ModifiersState,
    title: String,
}

impl KatzGui {
    fn new(
        context: Context<OwnedDisplayHandle>,
        address: &str,
        video_path: Option<&Path>,
        media_url: Option<&str>,
    ) -> Result<Self, Box<dyn Error>> {
        let mut session = KatzBrowserSession::new()?;
        let navigation = session.navigate(address)?;
        let final_url = navigation.final_url.clone();

        eprintln!("Loaded {final_url}");

        if let Some(media_url) = media_url {
            let request_id = session
                .request_media_resource(media_url)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

            eprintln!("Scheduled remote media request {request_id}: {media_url}");
        }

        let font_bytes = load_system_font()?;
        let ui_font = UiFont::from_bytes(font_bytes.clone(), FontSettings::default())
            .map_err(|error| io::Error::other(format!("Could not load toolbar font: {error:?}")))?;
        let renderer = Renderer::from_font_bytes(font_bytes)?;
        let page_title = document_page_title(&session).unwrap_or_else(|| final_url.clone());
        let mut video = video_path.map(LocalVideoPlayback::spawn).transpose()?;
        let audio = video_path
            .map(LocalAudioPlayback::spawn)
            .transpose()?
            .flatten();

        if let (Some(video), Some(audio)) = (video.as_mut(), audio.as_ref()) {
            video.audio_clock = Some(audio.clock.clone());
        }

        Ok(Self {
            context,
            window: None,
            surface: None,
            session,
            renderer,
            video,
            _audio: audio,
            pending_remote_audio: None,
            ui_font,
            toolbar: BrowserToolbar::new(final_url.clone(), page_title.clone()),
            page_input: None,
            history: vec![final_url.clone()],
            history_index: 0,
            layout: None,
            styles: None,
            scroll_y: 0.0,
            scroll_offsets: HashMap::new(),
            dragging_scrollbar: None,
            cursor_position: None,
            mouse_buttons: 0,
            active_touches: HashSet::new(),
            touch_gesture: None,
            touch_suppressed: false,
            mouse_down_target: None,
            keyboard_activations: HashMap::new(),
            modifiers: ModifiersState::empty(),
            title: format!("Katz Browser — {page_title}"),
        })
    }

    fn relayout(&mut self) {
        let Some((size, scale_factor)) = self
            .window
            .as_ref()
            .map(|window| (window.inner_size(), window.scale_factor()))
        else {
            return;
        };

        if size.width == 0 || size.height == 0 {
            return;
        }

        let (logical_width, logical_height) =
            logical_viewport_size(size.width, size.height, scale_factor);

        let media_width = logical_width.round().clamp(1.0, u32::MAX as f32) as u32;
        let content_height = (logical_height - TOOLBAR_HEIGHT).max(1.0);

        let options = LayoutOptions::new(logical_width).with_viewport_height(content_height);

        let media = MediaContext {
            media_type: MediaType::Screen,
            viewport_width_px: Some(media_width),
        };

        match self.session.layout_for_media_with_styles(options, media) {
            Ok(styled) => {
                self.layout = Some(styled.layout);
                self.styles = Some(styled.styles);
                self.clamp_scroll();
                self.clamp_nested_scroll();
            }
            Err(error) => {
                eprintln!("Could not lay out the page: {error}");
            }
        }
    }

    fn draw(&mut self) {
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

        let options = RenderOptions::new(render_width, content_height).with_scroll(self.scroll_y);

        let images = self.session.images_for_render();
        let frame = match self
            .renderer
            .render_with_images_and_styles_and_two_axis_scroll_offsets_and_focus(
                layout,
                styles,
                options,
                &self.scroll_offsets,
                focused_node_index,
                &images,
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

        if let (Some(edit), Some(layout)) = (self.page_input, self.layout.as_ref()) {
            draw_page_input_feedback(
                &self.ui_font,
                layout,
                &self.session,
                edit,
                &self.scroll_offsets,
                self.scroll_y,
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

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn viewport_width(&self) -> f32 {
        self.window
            .as_ref()
            .map(|window| {
                let size = window.inner_size();
                logical_viewport_size(size.width, size.height, window.scale_factor()).0
            })
            .unwrap_or(0.0)
    }

    fn viewport_height(&self) -> f32 {
        self.window
            .as_ref()
            .map(|window| {
                let size = window.inner_size();
                (logical_viewport_size(size.width, size.height, window.scale_factor()).1
                    - TOOLBAR_HEIGHT)
                    .max(1.0)
            })
            .unwrap_or(0.0)
    }

    fn max_scroll(&self) -> f32 {
        self.layout
            .as_ref()
            .map(|layout| (layout.document_height - self.viewport_height()).max(0.0))
            .unwrap_or(0.0)
    }

    fn clamp_scroll(&mut self) {
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll());
    }

    fn clamp_nested_scroll(&mut self) {
        let limits = match (self.layout.as_ref(), self.styles.as_ref()) {
            (Some(layout), Some(styles)) => layout
                .scroll_containers(styles)
                .into_iter()
                .map(|container| {
                    (
                        container.node_index,
                        (container.max_scroll_x, container.max_scroll_y),
                    )
                })
                .collect::<HashMap<_, _>>(),
            _ => {
                self.scroll_offsets.clear();
                return;
            }
        };

        self.scroll_offsets.retain(|node_index, offset| {
            let Some((max_x, max_y)) = limits.get(node_index) else {
                return false;
            };

            if !offset.x.is_finite() {
                offset.x = 0.0;
            } else {
                offset.x = offset.x.clamp(0.0, *max_x);
            }

            if !offset.y.is_finite() {
                offset.y = 0.0;
            } else {
                offset.y = offset.y.clamp(0.0, *max_y);
            }

            true
        });
    }

    fn event_target_at_pointer(&self, x: f64, y: f64) -> Option<NodeId> {
        if y < TOOLBAR_HEIGHT as f64 {
            return None;
        }

        let (Some(layout), Some(styles), Some(runtime)) = (
            self.layout.as_ref(),
            self.styles.as_ref(),
            self.session.runtime(),
        ) else {
            return None;
        };

        let document = runtime.document();

        event_target_at_point(
            &document,
            styles,
            layout,
            &self.scroll_offsets,
            self.scroll_y,
            x,
            y - TOOLBAR_HEIGHT as f64,
        )
    }

    fn dispatch_pointer_event(
        &mut self,
        target: NodeId,
        event_type: &str,
        mouse: MouseEventData,
    ) -> bool {
        match dispatch_host_mouse_event_with_data(&mut self.session, target, event_type, mouse) {
            Ok(not_canceled) => not_canceled,
            Err(error) => {
                eprintln!("Could not dispatch {event_type} event: {error}");
                false
            }
        }
    }

    fn handle_mouse_press(&mut self, x: f64, y: f64, mouse: MouseEventData) {
        self.mouse_down_target = None;

        if self.handle_toolbar_press(x, y) {
            return;
        }

        self.blur_address();

        if self.begin_scrollbar_drag(x, y) {
            return;
        }

        let Some(target) = self.event_target_at_pointer(x, y) else {
            return;
        };

        self.mouse_down_target = Some(target);

        if self.dispatch_pointer_event(target, "mousedown", mouse) {
            self.focus_at_pointer(x, y);
        }
    }

    fn handle_mouse_release(&mut self, x: f64, y: f64, mouse: MouseEventData) {
        // A scrollbar press/release is not a document click.
        if self.dragging_scrollbar.take().is_some() {
            self.mouse_down_target = None;
            return;
        }

        let Some(pressed_target) = self.mouse_down_target.take() else {
            return;
        };

        let Some(released_target) = self.event_target_at_pointer(x, y) else {
            return;
        };

        match complete_mouse_click_with_data(
            &mut self.session,
            pressed_target,
            released_target,
            mouse,
            mouse,
        ) {
            Ok(Some(destination)) => self.navigate_to(&destination),
            Ok(None) => {}
            Err(error) => eprintln!("Could not complete mouse click: {error}"),
        }
    }

    fn handle_touch_event(&mut self, finger_id: u64, phase: TouchPhase, x: f64, y: f64) {
        match phase {
            TouchPhase::Started => {
                if !self.active_touches.insert(finger_id) {
                    return;
                }

                // Multi-touch is deliberately not interpreted as multiple taps.
                // Cancel the active compatibility mouse press and suppress all
                // touch activation until every finger has lifted.
                if self.active_touches.len() > 1 {
                    self.touch_suppressed = true;
                    self.touch_gesture = None;
                    self.cursor_position = Some((x, y));
                    self.mouse_buttons &= !1;
                    self.dragging_scrollbar = None;

                    if let Some(target) = self.mouse_down_target.take() {
                        let mouse = mouse_event_data(
                            x,
                            y - TOOLBAR_HEIGHT as f64,
                            0,
                            self.mouse_buttons,
                            self.modifiers,
                        );
                        self.dispatch_pointer_event(target, "mouseup", mouse);
                    }

                    return;
                }

                if self.touch_suppressed {
                    return;
                }

                self.touch_gesture = Some(TouchGesture::new(finger_id, x, y));
                self.cursor_position = Some((x, y));
                self.mouse_buttons |= 1;

                let mouse = mouse_event_data(
                    x,
                    y - TOOLBAR_HEIGHT as f64,
                    0,
                    self.mouse_buttons,
                    self.modifiers,
                );

                // Reuse the normal press path for hit-testing, scrollbar
                // priority, mousedown dispatch, and focus behavior.
                self.handle_mouse_press(x, y, mouse);
            }

            TouchPhase::Moved => {
                if self.touch_suppressed {
                    return;
                }

                let delta = {
                    let Some(gesture) = self.touch_gesture.as_mut() else {
                        return;
                    };

                    if gesture.finger_id != finger_id {
                        return;
                    }

                    gesture.move_to(x, y)
                };

                self.cursor_position = Some((x, y));

                if self
                    .touch_gesture
                    .is_some_and(|gesture| gesture.start_y < TOOLBAR_HEIGHT as f64)
                {
                    return;
                }

                if let Some((delta_x, delta_y)) = delta {
                    if self.dragging_scrollbar.is_some() {
                        self.update_scrollbar_drag(x, y - TOOLBAR_HEIGHT as f64);
                    } else {
                        // A content drag must never activate the pressed link
                        // when the finger is eventually released.
                        self.mouse_down_target = None;
                        self.scroll_at_cursor(delta_x as f32, delta_y as f32);
                    }
                }
            }

            TouchPhase::Ended => {
                self.active_touches.remove(&finger_id);

                if self.touch_suppressed {
                    if self.active_touches.is_empty() {
                        self.touch_suppressed = false;
                    }
                    return;
                }

                let Some(gesture) = self.touch_gesture.take() else {
                    return;
                };

                if gesture.finger_id != finger_id {
                    self.touch_gesture = Some(gesture);
                    return;
                }

                self.cursor_position = Some((x, y));
                self.mouse_buttons &= !1;

                let mouse = mouse_event_data(
                    x,
                    y - TOOLBAR_HEIGHT as f64,
                    0,
                    self.mouse_buttons,
                    self.modifiers,
                );

                if gesture.dragging && self.dragging_scrollbar.is_none() {
                    // Dispatch mouseup for compatibility, but never click
                    // after a content drag.
                    self.mouse_down_target = None;

                    if let Some(target) = self.event_target_at_pointer(x, y) {
                        self.dispatch_pointer_event(target, "mouseup", mouse);
                    }
                } else {
                    // A non-drag touch follows the existing tap/click path.
                    // A scrollbar drag is also finalized by this path.
                    self.handle_mouse_release(x, y, mouse);
                }
            }

            TouchPhase::Cancelled => {
                self.active_touches.remove(&finger_id);

                if self
                    .touch_gesture
                    .is_some_and(|gesture| gesture.finger_id == finger_id)
                {
                    self.touch_gesture = None;
                    self.mouse_down_target = None;
                    self.dragging_scrollbar = None;
                    self.mouse_buttons &= !1;
                }

                if self.active_touches.is_empty() {
                    self.touch_suppressed = false;
                }
            }
        }
    }

    fn navigate_to(&mut self, address: &str) {
        let _ = self.navigate_url(address, true);
    }

    fn navigate_url(&mut self, address: &str, add_history: bool) -> bool {
        match self.session.navigate(address) {
            Ok(navigation) => {
                let final_url = navigation.final_url.clone();

                if add_history {
                    self.history.truncate(self.history_index.saturating_add(1));

                    if self.history.last().map(String::as_str) != Some(final_url.as_str()) {
                        self.history.push(final_url.clone());
                    }

                    if self.history.is_empty() {
                        self.history.push(final_url.clone());
                    }

                    if self.history.len() > 256 {
                        self.history.remove(0);
                    }

                    self.history_index = self.history.len().saturating_sub(1);
                }

                let page_title =
                    document_page_title(&self.session).unwrap_or_else(|| final_url.clone());

                self.toolbar.address = final_url.clone();
                self.toolbar.cursor = self.toolbar.address.len();
                self.toolbar.address_focused = false;
                self.toolbar.select_all = false;
                self.toolbar.page_title = page_title.clone();

                self.title = format!("Katz Browser — {page_title}");

                self.scroll_y = 0.0;
                self.scroll_offsets.clear();
                self.dragging_scrollbar = None;
                self.mouse_buttons = 0;
                self.active_touches.clear();
                self.touch_gesture = None;
                self.touch_suppressed = false;
                self.mouse_down_target = None;
                self.keyboard_activations.clear();
                self.page_input = None;
                self.layout = None;
                self.styles = None;

                if let Some(window) = self.window.as_ref() {
                    window.set_title(&self.title);
                    window.set_ime_allowed(false);
                }

                self.relayout();
                self.request_redraw();
                eprintln!("Loaded {final_url}");
                true
            }
            Err(error) => {
                eprintln!("Navigation failed for {address}: {error:?}");
                false
            }
        }
    }

    fn go_back(&mut self) {
        let Some(index) = self.history_index.checked_sub(1) else {
            return;
        };

        let Some(address) = self.history.get(index).cloned() else {
            return;
        };

        if self.navigate_url(&address, false) {
            self.history_index = index;
            self.request_redraw();
        }
    }

    fn go_forward(&mut self) {
        let index = self.history_index + 1;
        let Some(address) = self.history.get(index).cloned() else {
            return;
        };

        if self.navigate_url(&address, false) {
            self.history_index = index;
            self.request_redraw();
        }
    }

    fn reload_current(&mut self) {
        let Some(address) = self.session.current_url().map(str::to_owned) else {
            return;
        };

        let _ = self.navigate_url(&address, false);
    }

    fn submit_address(&mut self) {
        let address = match normalize_address(&self.toolbar.address) {
            Ok(address) => address,
            Err(error) => {
                eprintln!("Address bar: {error}");
                return;
            }
        };

        if self.navigate_url(&address, true) {
            self.blur_address();
        }
    }

    fn focus_address(&mut self) {
        self.page_input = None;
        self.toolbar.address_focused = true;
        self.toolbar.select_all = true;
        self.toolbar.cursor = self.toolbar.address.len();

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(true);
        }

        self.request_redraw();
    }

    fn blur_address(&mut self) {
        self.toolbar.address_focused = false;
        self.toolbar.select_all = false;

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(self.page_input.is_some());
        }

        self.request_redraw();
    }

    fn sync_page_input_focus(&mut self, target: Option<NodeId>) {
        self.page_input = target.and_then(|node_id| {
            page_text_control_value(&self.session, node_id).map(|(value, _)| PageInputEdit {
                node_id,
                cursor: value.len(),
                selection: None,
            })
        });

        if let Some(window) = self.window.as_ref() {
            window.set_ime_allowed(self.toolbar.address_focused || self.page_input.is_some());
        }
    }

    fn apply_page_input_value(&mut self, node_id: NodeId, is_textarea: bool, value: &str) {
        let result = match self.session.runtime_mut() {
            Some(runtime) => (|| -> Result<(), String> {
                {
                    let mut document = runtime.document_mut();

                    if is_textarea {
                        let children = document
                            .get(node_id)
                            .ok_or_else(|| "Textarea no longer exists".to_owned())?
                            .children()
                            .to_vec();

                        for child in children {
                            document
                                .remove_child(node_id, child)
                                .map_err(|error| format!("{error:?}"))?;
                        }

                        if !value.is_empty() {
                            let text_node = document.create_text(value.to_owned());
                            document
                                .insert_node_before(node_id, text_node, None)
                                .map_err(|error| format!("{error:?}"))?;
                        }
                    } else {
                        document
                            .set_attribute(node_id, "value", value.to_owned())
                            .map_err(|error| format!("{error:?}"))?;
                    }
                }

                runtime
                    .dispatch_event(node_id, "input", true, false)
                    .map_err(|error| format!("{error:?}"))?;

                Ok(())
            })(),
            None => Err("No active document runtime".to_owned()),
        };

        match result {
            Ok(()) => {
                self.relayout();
                self.request_redraw();
            }
            Err(error) => {
                eprintln!("Could not update page text control: {error}");
            }
        }
    }

    fn insert_page_input_text(&mut self, text: &str) {
        let Some(mut edit) = self.page_input else {
            return;
        };

        let Some((mut value, is_textarea)) = page_text_control_value(&self.session, edit.node_id)
        else {
            self.sync_page_input_focus(focused_element(&self.session));
            return;
        };

        let filtered = text
            .chars()
            .filter(|character| !character.is_control() || (is_textarea && *character == '\n'))
            .collect::<String>();

        if filtered.is_empty() {
            return;
        }

        let (start, end) = edit.selection.unwrap_or((edit.cursor, edit.cursor));
        let start = start.min(value.len());
        let end = end.min(value.len()).max(start);

        if !value.is_char_boundary(start) || !value.is_char_boundary(end) {
            edit.cursor = value.len();
            edit.selection = None;
            self.page_input = Some(edit);
            return;
        }

        value.replace_range(start..end, &filtered);
        edit.cursor = start + filtered.len();
        edit.selection = None;
        self.page_input = Some(edit);

        self.apply_page_input_value(edit.node_id, is_textarea, &value);
    }

    fn handle_page_input_key(&mut self, key: &Key) -> bool {
        let Some(mut edit) = self.page_input else {
            return false;
        };

        let Some((mut value, is_textarea)) = page_text_control_value(&self.session, edit.node_id)
        else {
            return false;
        };

        edit.cursor = edit.cursor.min(value.len());
        while !value.is_char_boundary(edit.cursor) {
            edit.cursor -= 1;
        }

        if self.modifiers.control_key() && key_matches_character(key, "a") {
            edit.cursor = value.len();
            edit.selection = Some((0, value.len()));
            self.page_input = Some(edit);
            self.request_redraw();
            return true;
        }

        if matches!(key, Key::Named(NamedKey::Enter)) && is_textarea {
            self.insert_page_input_text("\n");
            return true;
        }

        match key {
            Key::Named(NamedKey::Backspace) | Key::Named(NamedKey::Delete) => {
                let (mut start, mut end) = edit.selection.unwrap_or((edit.cursor, edit.cursor));

                if start == end {
                    if matches!(key, Key::Named(NamedKey::Backspace)) {
                        start = previous_char_boundary(&value, start);
                    } else {
                        end = next_char_boundary(&value, end);
                    }
                }

                if start != end {
                    value.replace_range(start..end, "");
                    edit.cursor = start;
                    edit.selection = None;
                    self.page_input = Some(edit);
                    self.apply_page_input_value(edit.node_id, is_textarea, &value);
                }

                true
            }
            Key::Named(NamedKey::ArrowLeft) => {
                edit.cursor = if let Some((start, end)) = edit.selection {
                    start.min(end)
                } else {
                    previous_char_boundary(&value, edit.cursor)
                };
                edit.selection = None;
                self.page_input = Some(edit);
                self.request_redraw();
                true
            }
            Key::Named(NamedKey::ArrowRight) => {
                edit.cursor = if let Some((start, end)) = edit.selection {
                    start.max(end)
                } else {
                    next_char_boundary(&value, edit.cursor)
                };
                edit.selection = None;
                self.page_input = Some(edit);
                self.request_redraw();
                true
            }
            Key::Named(NamedKey::Home) => {
                edit.cursor = 0;
                edit.selection = None;
                self.page_input = Some(edit);
                self.request_redraw();
                true
            }
            Key::Named(NamedKey::End) => {
                edit.cursor = value.len();
                edit.selection = None;
                self.page_input = Some(edit);
                self.request_redraw();
                true
            }
            _ => false,
        }
    }

    fn insert_address_text(&mut self, text: &str) {
        let filtered = text
            .chars()
            .filter(|character| !character.is_control())
            .collect::<String>();

        if filtered.is_empty() {
            return;
        }

        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        }

        let cursor = self.toolbar.cursor.min(self.toolbar.address.len());
        self.toolbar.address.insert_str(cursor, &filtered);
        self.toolbar.cursor = cursor + filtered.len();
        self.request_redraw();
    }

    fn delete_address_before_cursor(&mut self) {
        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        } else if self.toolbar.cursor > 0 {
            let previous = previous_char_boundary(&self.toolbar.address, self.toolbar.cursor);

            self.toolbar.address.drain(previous..self.toolbar.cursor);
            self.toolbar.cursor = previous;
        }

        self.request_redraw();
    }

    fn delete_address_at_cursor(&mut self) {
        if self.toolbar.select_all {
            self.toolbar.address.clear();
            self.toolbar.cursor = 0;
            self.toolbar.select_all = false;
        } else {
            let next = next_char_boundary(&self.toolbar.address, self.toolbar.cursor);

            if next > self.toolbar.cursor {
                self.toolbar.address.drain(self.toolbar.cursor..next);
            }
        }

        self.request_redraw();
    }

    fn handle_address_key(&mut self, key: &Key, text: Option<&str>, modifiers: ModifiersState) {
        if modifiers.control_key()
            && (key_matches_character(key, "a") || key_matches_character(key, "l"))
        {
            self.toolbar.select_all = true;
            self.toolbar.cursor = self.toolbar.address.len();
            self.request_redraw();
            return;
        }

        match key {
            Key::Named(NamedKey::Enter) => self.submit_address(),
            Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Tab) => {
                self.blur_address();
            }
            Key::Named(NamedKey::Backspace) => {
                self.delete_address_before_cursor();
            }
            Key::Named(NamedKey::Delete) => {
                self.delete_address_at_cursor();
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if self.toolbar.select_all {
                    self.toolbar.cursor = 0;
                    self.toolbar.select_all = false;
                } else {
                    self.toolbar.cursor =
                        previous_char_boundary(&self.toolbar.address, self.toolbar.cursor);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowRight) => {
                if self.toolbar.select_all {
                    self.toolbar.cursor = self.toolbar.address.len();
                    self.toolbar.select_all = false;
                } else {
                    self.toolbar.cursor =
                        next_char_boundary(&self.toolbar.address, self.toolbar.cursor);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::Home) => {
                self.toolbar.cursor = 0;
                self.toolbar.select_all = false;
                self.request_redraw();
            }
            Key::Named(NamedKey::End) => {
                self.toolbar.cursor = self.toolbar.address.len();
                self.toolbar.select_all = false;
                self.request_redraw();
            }
            _ => {
                if !modifiers.control_key() && !modifiers.super_key() {
                    if let Some(text) = text {
                        self.insert_address_text(text);
                    }
                }
            }
        }
    }

    fn handle_browser_shortcut(&mut self, key: &Key, modifiers: ModifiersState) -> bool {
        if modifiers.control_key() && key_matches_character(key, "l") {
            self.focus_address();
            return true;
        }

        if modifiers.control_key() && key_matches_character(key, "r") {
            self.reload_current();
            return true;
        }

        if modifiers.alt_key() {
            match key {
                Key::Named(NamedKey::ArrowLeft) => {
                    self.go_back();
                    return true;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.go_forward();
                    return true;
                }
                _ => {}
            }
        }

        false
    }

    fn handle_toolbar_press(&mut self, x: f64, y: f64) -> bool {
        if y >= TOOLBAR_HEIGHT as f64 {
            return false;
        }

        let geometry = toolbar_geometry(self.viewport_width().round().max(0.0) as u32);

        if geometry.back.contains(x, y) {
            self.blur_address();
            self.go_back();
        } else if geometry.forward.contains(x, y) {
            self.blur_address();
            self.go_forward();
        } else if geometry.reload.contains(x, y) {
            self.blur_address();
            self.reload_current();
        } else if geometry.address.contains(x, y) {
            self.focus_address();
        } else if geometry.go.contains(x, y) {
            self.submit_address();
        } else {
            self.blur_address();
        }

        self.request_redraw();
        true
    }

    fn focus_at_pointer(&mut self, x: f64, y: f64) {
        if y < TOOLBAR_HEIGHT as f64 {
            return;
        }

        let target = {
            let (Some(styles), Some(layout), Some(runtime)) = (
                self.styles.as_ref(),
                self.layout.as_ref(),
                self.session.runtime(),
            ) else {
                return;
            };

            let document = runtime.document();

            focus_target_at_point(
                &document,
                styles,
                layout,
                &self.scroll_offsets,
                self.scroll_y,
                x,
                y - TOOLBAR_HEIGHT as f64,
            )
        };

        let Some(target) = target else {
            self.sync_page_input_focus(None);
            return;
        };

        let result = self
            .session
            .runtime_mut()
            .map(|runtime| runtime.focus_element(target));

        match result {
            Some(Ok(())) => {
                self.sync_page_input_focus(Some(target));
                self.scroll_focused_element_into_view(target);
                self.request_redraw();
            }
            Some(Err(error)) => {
                eprintln!("Could not focus clicked element: {error:?}");
            }
            None => {}
        }
    }

    fn begin_scrollbar_drag(&mut self, x: f64, y: f64) -> bool {
        if y < TOOLBAR_HEIGHT as f64 {
            return false;
        }

        let Some((layout, styles)) = self.layout.as_ref().zip(self.styles.as_ref()) else {
            return false;
        };

        let Some(drag) = begin_scrollbar_drag_at(
            layout,
            styles,
            &mut self.scroll_offsets,
            self.scroll_y,
            x,
            y - TOOLBAR_HEIGHT as f64,
        ) else {
            return false;
        };

        self.dragging_scrollbar = Some(drag);
        self.request_redraw();
        true
    }

    fn update_scrollbar_drag(&mut self, x: f64, y: f64) {
        let Some(drag) = self.dragging_scrollbar else {
            return;
        };

        if update_scrollbar_drag_at(&mut self.scroll_offsets, drag, x, y) {
            self.request_redraw();
        }
    }

    fn set_scroll(&mut self, offset: f32) {
        if !offset.is_finite() {
            return;
        }

        self.scroll_y = offset.clamp(0.0, self.max_scroll());
        self.request_redraw();
    }

    fn scroll_by(&mut self, amount: f32) {
        self.set_scroll(self.scroll_y + amount);
    }

    fn scroll_candidates_at_pointer(&self) -> Vec<ScrollCandidate> {
        let Some((cursor_x, cursor_y)) = self.cursor_position else {
            return Vec::new();
        };

        if cursor_y < TOOLBAR_HEIGHT as f64 {
            return Vec::new();
        }

        match self.layout.as_ref().zip(self.styles.as_ref()) {
            Some((layout, styles)) => scroll_candidates_at_cursor(
                layout,
                styles,
                &self.scroll_offsets,
                self.scroll_y,
                cursor_x,
                cursor_y - TOOLBAR_HEIGHT as f64,
            ),
            None => Vec::new(),
        }
    }

    fn scroll_at_cursor(&mut self, amount_x: f32, amount_y: f32) {
        if (!amount_x.is_finite() || amount_x == 0.0) && (!amount_y.is_finite() || amount_y == 0.0)
        {
            return;
        }

        let Some((cursor_x, cursor_y)) = self.cursor_position else {
            if amount_y.is_finite() {
                self.scroll_by(amount_y);
            }
            return;
        };

        if !cursor_x.is_finite() || !cursor_y.is_finite() {
            if amount_y.is_finite() {
                self.scroll_by(amount_y);
            }
            return;
        }

        if cursor_y < TOOLBAR_HEIGHT as f64 {
            return;
        }

        let candidates = self.scroll_candidates_at_pointer();

        let remaining =
            consume_nested_scroll_deltas(&mut self.scroll_offsets, candidates, amount_x, amount_y);

        if remaining.y.abs() > 0.001 {
            self.scroll_by(remaining.y);
        } else if remaining.changed {
            self.request_redraw();
        }
    }

    fn scroll_to_vertical_edge(&mut self, to_end: bool) {
        let candidates = self.scroll_candidates_at_pointer();
        match set_nested_scroll_edge(&mut self.scroll_offsets, candidates, to_end) {
            Some(true) => self.request_redraw(),
            Some(false) => {}
            None => {
                let target = if to_end { self.max_scroll() } else { 0.0 };
                self.set_scroll(target);
            }
        }
    }

    fn scroll_focused_element_into_view(&mut self, target: NodeId) {
        let (Some(layout), Some(styles)) = (self.layout.as_ref(), self.styles.as_ref()) else {
            return;
        };

        let viewport_width = self.viewport_width();
        let viewport_height = self.viewport_height();

        let changed = reveal_focused_element(
            layout,
            styles,
            target,
            &mut self.scroll_y,
            &mut self.scroll_offsets,
            viewport_width,
            viewport_height,
        );

        if changed {
            self.clamp_scroll();
            self.clamp_nested_scroll();
        }
    }

    fn focus_next(&mut self, backwards: bool) {
        let (Some(styles), Some(layout)) = (self.styles.as_ref(), self.layout.as_ref()) else {
            return;
        };

        let viewport_width = self.viewport_width();
        let viewport_height = self.viewport_height();
        let viewport = Rect {
            x: 0.0,
            y: 0.0,
            width: viewport_width,
            height: viewport_height,
        };

        match focus_next_element(
            &mut self.session,
            styles,
            layout,
            backwards,
            &mut self.scroll_y,
            &mut self.scroll_offsets,
            viewport,
        ) {
            Ok(Some(changed)) => {
                if changed {
                    self.clamp_scroll();
                    self.clamp_nested_scroll();
                }
                self.request_redraw();
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("Could not focus the next tab stop: {error}");
            }
        }

        self.sync_page_input_focus(focused_element(&self.session));
    }

    fn handle_key(
        &mut self,
        key: &Key,
        keyboard: KeyboardEventData,
        shift: bool,
        text: Option<&str>,
    ) {
        let page_text_focused = self
            .page_input
            .is_some_and(|edit| focused_element(&self.session) == Some(edit.node_id));

        if page_text_focused {
            if matches!(key, Key::Named(NamedKey::Tab)) {
                match dispatch_keydown_with_default_action(&mut self.session, key, shift, keyboard)
                {
                    Ok(Some(KeyboardDefaultAction::FocusNext { backwards })) => {
                        self.focus_next(backwards);
                    }
                    Ok(_) => {}
                    Err(error) => eprintln!("Could not dispatch input Tab key: {error}"),
                }
                return;
            }

            match dispatch_keyboard_event_for_current_target(&mut self.session, "keydown", keyboard)
            {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    eprintln!("Could not dispatch input keydown: {error}");
                    return;
                }
            }

            if self.handle_page_input_key(key) {
                return;
            }

            if !self.modifiers.control_key()
                && !self.modifiers.alt_key()
                && !self.modifiers.super_key()
            {
                if let Some(text) = text {
                    self.insert_page_input_text(text);
                }
            }
            return;
        }

        match key {
            Key::Named(NamedKey::Enter) => {
                match dispatch_keyboard_activation_key_down_with_data(
                    &mut self.session,
                    KeyboardActivationKey::Enter,
                    &mut self.keyboard_activations,
                    keyboard,
                ) {
                    Ok(Some(destination)) => self.navigate_to(&destination),
                    Ok(None) => {}
                    Err(error) => eprintln!("Could not activate focused element: {error}"),
                }
                return;
            }
            Key::Named(NamedKey::Space) => {
                if let Err(error) = dispatch_keyboard_activation_key_down_with_data(
                    &mut self.session,
                    KeyboardActivationKey::Space,
                    &mut self.keyboard_activations,
                    keyboard,
                ) {
                    eprintln!("Could not dispatch Space keydown: {error}");
                }
                return;
            }
            _ => {}
        }

        let default_action =
            match dispatch_keydown_with_default_action(&mut self.session, key, shift, keyboard) {
                Ok(action) => action,
                Err(error) => {
                    eprintln!("Could not dispatch keyboard event: {error}");
                    return;
                }
            };

        match default_action {
            Some(KeyboardDefaultAction::FocusNext { backwards }) => {
                self.focus_next(backwards);
            }
            Some(KeyboardDefaultAction::ScrollBy { x, y }) => {
                self.scroll_at_cursor(x, y);
            }
            Some(KeyboardDefaultAction::PageScroll { direction }) => {
                let candidates = self.scroll_candidates_at_pointer();
                let step = keyboard_page_step(&candidates, self.viewport_height());
                self.scroll_at_cursor(0.0, step * direction);
            }
            Some(KeyboardDefaultAction::ScrollToVerticalEdge { to_end }) => {
                self.scroll_to_vertical_edge(to_end);
            }
            None => {}
        }
    }

    fn handle_key_release(&mut self, key: &Key, keyboard: KeyboardEventData) {
        let page_text_focused = self
            .page_input
            .is_some_and(|edit| focused_element(&self.session) == Some(edit.node_id));

        if page_text_focused {
            if let Err(error) =
                dispatch_keyboard_event_for_current_target(&mut self.session, "keyup", keyboard)
            {
                eprintln!("Could not dispatch input keyup: {error}");
            }
            return;
        }

        let activation_key = match key {
            Key::Named(NamedKey::Enter) => Some(KeyboardActivationKey::Enter),
            Key::Named(NamedKey::Space) => Some(KeyboardActivationKey::Space),
            _ => None,
        };

        let Some(activation_key) = activation_key else {
            if let Err(error) =
                dispatch_keyboard_event_for_current_target(&mut self.session, "keyup", keyboard)
            {
                eprintln!("Could not dispatch keyboard keyup: {error}");
            }
            return;
        };

        match dispatch_keyboard_activation_key_up_with_data(
            &mut self.session,
            activation_key,
            &mut self.keyboard_activations,
            keyboard,
        ) {
            Ok(Some(destination)) => self.navigate_to(&destination),
            Ok(None) => {}
            Err(error) => eprintln!("Could not complete keyboard activation: {error}"),
        }
    }
}

impl ApplicationHandler<()> for KatzGui {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes().with_title(self.title.clone());

        // Desktop windows get a convenient starting size. On iOS, leave
        // the size unset so Winit uses the device's full screen bounds.
        #[cfg(not(target_os = "ios"))]
        let attributes = attributes.with_inner_size(winit::dpi::LogicalSize::new(1024.0, 768.0));

        let window = match event_loop.create_window(attributes) {
            Ok(window) => Rc::new(window),
            Err(error) => {
                eprintln!("Could not create the browser window: {error}");
                event_loop.exit();
                return;
            }
        };

        let surface = match Surface::new(&self.context, window.clone()) {
            Ok(surface) => surface,
            Err(error) => {
                eprintln!("Could not create the window surface: {error}");
                event_loop.exit();
                return;
            }
        };

        self.window = Some(window);
        self.surface = Some(surface);
        self.relayout();
        self.request_redraw();
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        self.surface = None;
        self.window = None;
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.window.as_ref().map(|window| window.id()) != Some(window_id) {
            return;
        }

        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.relayout();
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.draw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let scale_factor = self
                    .window
                    .as_ref()
                    .map(|window| window.scale_factor())
                    .unwrap_or(1.0);

                let Some((x, y)) =
                    physical_to_logical_position(position.x, position.y, scale_factor)
                else {
                    return;
                };

                self.cursor_position = Some((x, y));
                self.update_scrollbar_drag(x, y - TOOLBAR_HEIGHT as f64);

                // Hit-testing and DOM coordinates use logical/CSS pixels.
                if self.dragging_scrollbar.is_none() {
                    if let Some(target) = self.event_target_at_pointer(x, y) {
                        let mouse = mouse_event_data(
                            x,
                            y - TOOLBAR_HEIGHT as f64,
                            -1,
                            self.mouse_buttons,
                            self.modifiers,
                        );
                        self.dispatch_pointer_event(target, "mousemove", mouse);
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_position = None;
            }
            WindowEvent::Touch(touch) => {
                let scale_factor = self
                    .window
                    .as_ref()
                    .map(|window| window.scale_factor())
                    .unwrap_or(1.0);

                if let Some((x, y)) =
                    physical_to_logical_position(touch.location.x, touch.location.y, scale_factor)
                {
                    self.handle_touch_event(touch.id, touch.phase, x, y);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some((dom_button, button_mask)) = mouse_button_mapping(button) {
                    let pressed = state == ElementState::Pressed;
                    update_mouse_button_mask(&mut self.mouse_buttons, button_mask, pressed);

                    if let Some((x, y)) = self.cursor_position {
                        let mouse = mouse_event_data(
                            x,
                            y - TOOLBAR_HEIGHT as f64,
                            dom_button,
                            self.mouse_buttons,
                            self.modifiers,
                        );

                        match (state, dom_button) {
                            (ElementState::Pressed, 0) => {
                                self.handle_mouse_press(x, y, mouse);
                            }
                            (ElementState::Released, 0) => {
                                self.handle_mouse_release(x, y, mouse);
                            }
                            (ElementState::Pressed, _) => {
                                if let Some(target) = self.event_target_at_pointer(x, y) {
                                    self.dispatch_pointer_event(target, "mousedown", mouse);
                                }
                            }
                            (ElementState::Released, _) => {
                                if let Some(target) = self.event_target_at_pointer(x, y) {
                                    self.dispatch_pointer_event(target, "mouseup", mouse);
                                }
                            }
                        }
                    } else if !pressed && dom_button == 0 {
                        self.dragging_scrollbar = None;
                        self.mouse_down_target = None;
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => match delta {
                MouseScrollDelta::LineDelta(x, y) => {
                    self.scroll_at_cursor(-x * 48.0, -y * 48.0);
                }
                MouseScrollDelta::PixelDelta(position) => {
                    let scale_factor = self
                        .window
                        .as_ref()
                        .map(|window| window.scale_factor())
                        .unwrap_or(1.0);

                    if let Some((x, y)) =
                        physical_to_logical_delta(position.x, position.y, scale_factor)
                    {
                        self.scroll_at_cursor(-(x as f32), -(y as f32));
                    }
                }
            },
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let keyboard = keyboard_event_data(
                    &event.logical_key,
                    &event.physical_key,
                    event.repeat,
                    self.modifiers,
                );

                match event.state {
                    ElementState::Pressed => {
                        if self.toolbar.address_focused {
                            self.handle_address_key(
                                &event.logical_key,
                                event.text.as_deref(),
                                self.modifiers,
                            );
                        } else if !self.handle_browser_shortcut(&event.logical_key, self.modifiers)
                        {
                            self.handle_key(
                                &event.logical_key,
                                keyboard,
                                self.modifiers.shift_key(),
                                event.text.as_deref(),
                            );
                        }
                    }
                    ElementState::Released => {
                        if !self.toolbar.address_focused {
                            self.handle_key_release(&event.logical_key, keyboard);
                        }
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if self.toolbar.address_focused {
                    self.insert_address_text(&text);
                } else {
                    self.insert_page_input_text(&text);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let script_report = self.session.process_async_script_completions();
        let dynamic_report = self.session.take_dynamic_script_report();

        let _font_report = self.session.process_async_font_completions();
        let image_report = self.session.process_async_image_completions();

        let media_report = self.session.process_async_media_completions();

        for error in media_report.errors {
            eprintln!("Remote media request failed: {error}");
        }

        for resource in media_report.resources {
            let final_url = resource.final_url;
            let shared_bytes = Arc::new(resource.body);

            match LocalVideoPlayback::spawn_shared_bytes(Arc::clone(&shared_bytes)) {
                Ok(playback) => {
                    self.video = Some(playback);
                    self._audio = None;
                    self.pending_remote_audio = None;

                    let (audio_sender, audio_receiver) = std::sync::mpsc::channel();
                    let audio_bytes = Arc::clone(&shared_bytes);

                    match thread::Builder::new()
                        .name("katz-remote-audio-startup".to_owned())
                        .spawn(move || {
                            let result = LocalAudioPlayback::spawn_shared_bytes(audio_bytes)
                                .map_err(|error| error.to_string());

                            let _ = audio_sender.send(result);
                        }) {
                        Ok(_startup_thread) => {
                            self.pending_remote_audio = Some(audio_receiver);
                        }
                        Err(error) => {
                            eprintln!(
                                "Could not start remote audio initialization: {error}.                                  Continuing with video only."
                            );
                        }
                    }

                    eprintln!("Started remote WebM video decoder: {final_url}");
                }
                Err(error) => {
                    eprintln!("Could not start remote WebM decoder: {error}");
                }
            }
        }

        // Wait for audio prebuffering to finish before starting video timing.
        let audio_start_result = self
            .pending_remote_audio
            .as_ref()
            .map(|receiver| receiver.try_recv());

        match audio_start_result {
            Some(Ok(Ok(Some(audio)))) => {
                if let Some(video) = self.video.as_mut() {
                    video.audio_clock = Some(audio.clock.clone());
                }

                self._audio = Some(audio);
                self.pending_remote_audio = None;
                eprintln!("Remote Opus audio output started.");
            }
            Some(Ok(Ok(None))) => {
                self.pending_remote_audio = None;
                eprintln!("Remote WebM has no Opus audio track; continuing video only.");
            }
            Some(Ok(Err(error))) => {
                self.pending_remote_audio = None;
                eprintln!("Remote audio unavailable: {error}. Continuing video only.");
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.pending_remote_audio = None;
                eprintln!("Remote audio startup worker disconnected; continuing video only.");
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }

        let audio_initializing = self.pending_remote_audio.is_some();
        let now = Instant::now();

        let video_result = if audio_initializing {
            None
        } else {
            self.video.as_mut().map(|video| video.advance(now))
        };

        let video_changed = match video_result {
            Some(Ok(changed)) => changed,
            Some(Err(error)) => {
                eprintln!("Local video playback stopped: {error}");
                self.video = None;
                false
            }
            None => false,
        };

        let mut page_changed = image_report.reflowed || video_changed;

        if let Some(reflowed) = self.session.take_reflowed_layout() {
            self.layout = Some(reflowed.layout);
            self.styles = Some(reflowed.styles);
            self.clamp_scroll();
            self.clamp_nested_scroll();
            page_changed = true;
        }

        if script_report.executed > 0 || dynamic_report.executed > 0 {
            self.relayout();
            page_changed = true;
        }

        if page_changed {
            self.request_redraw();
        }

        // Keep the normal asynchronous browser poll while also waking at
        // the next video presentation timestamp when it is sooner.
        let poll_interval = if self
            .video
            .as_ref()
            .is_some_and(|video| video.audio_clock.is_some())
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(50)
        };

        let fallback_wake = now + poll_interval;
        let next_wake = self
            .video
            .as_ref()
            .and_then(|video| video.next_frame_deadline(now))
            .map_or(fallback_wake, |deadline| deadline.min(fallback_wake));

        event_loop.set_control_flow(ControlFlow::WaitUntil(next_wake));
    }
}

#[cfg(target_os = "linux")]
const SYSTEM_FONT_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
    "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
];

#[cfg(target_os = "macos")]
const SYSTEM_FONT_PATHS: &[&str] = &[
    "/System/Library/Fonts/Supplemental/Arial.ttf",
    "/System/Library/Fonts/Supplemental/Verdana.ttf",
    "/Library/Fonts/Arial.ttf",
];

#[cfg(target_os = "android")]
const SYSTEM_FONT_PATHS: &[&str] = &[
    "/system/fonts/Roboto-Regular.ttf",
    "/system/fonts/NotoSans-Regular.ttf",
    "/system/fonts/DroidSans.ttf",
];

#[cfg(target_os = "windows")]
const SYSTEM_FONT_PATHS: &[&str] = &[
    r"C:\Windows\Fonts\arial.ttf",
    r"C:\Windows\Fonts\segoeui.ttf",
    r"C:\Windows\Fonts\calibri.ttf",
];

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    target_os = "ios"
)))]
const SYSTEM_FONT_PATHS: &[&str] = &[];

#[cfg(target_os = "ios")]
fn load_system_font() -> Result<Vec<u8>, io::Error> {
    Ok(include_bytes!("../../katz-image/assets/DejaVuSans.ttf").to_vec())
}

#[cfg(not(target_os = "ios"))]
fn load_system_font() -> Result<Vec<u8>, io::Error> {
    for font_path in SYSTEM_FONT_PATHS {
        if let Ok(bytes) = fs::read(font_path) {
            return Ok(bytes);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "No supported system font found for target {}. \
             Install a TrueType/OpenType font or configure a bundled font.",
            std::env::consts::OS
        ),
    ))
}

fn run_with_event_loop(
    event_loop: EventLoop<()>,
    address: &str,
    video_path: Option<&Path>,
    media_url: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    if video_path.is_some() && media_url.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose either --video or --video-url, not both.",
        )
        .into());
    }

    let context = Context::new(event_loop.owned_display_handle())?;
    let mut app = KatzGui::new(context, address, video_path, media_url)?;

    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Starts Katz Browser using the native desktop event loop.
pub fn run_desktop(address: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, None)
}

/// Starts the desktop browser with a local WebM video test overlay.
pub fn run_desktop_with_video(address: &str, video_path: &Path) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, Some(video_path), None)
}

/// Starts desktop playback of a bounded WebM resource fetched over HTTP(S).
///
/// This initial remote playback path supports VP9 video without audio.
pub fn run_desktop_with_video_url(address: &str, media_url: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, Some(media_url))
}

/// Starts Katz Browser from an iOS application entry point.
#[cfg(target_os = "ios")]
pub fn run_ios(address: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, None)
}

/// Starts Katz Browser using the Android activity supplied by Winit.
#[cfg(target_os = "android")]
pub fn run_android(
    android_app: winit::platform::android::activity::AndroidApp,
    address: &str,
) -> Result<(), Box<dyn Error>> {
    use winit::platform::android::EventLoopBuilderExtAndroid;

    let mut builder = EventLoop::builder();
    builder.with_android_app(android_app);

    run_with_event_loop(builder.build()?, address, None, None)
}

#[cfg(test)]
mod video_overlay_tests {
    use super::*;

    #[test]
    fn background_worker_delivers_decoded_video_frames() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../katz-media/tests/fixtures/tiny-vp9.webm");

        assert!(fixture.is_file(), "VP9 test fixture must exist");

        let mut playback =
            LocalVideoPlayback::spawn(&fixture).expect("decoder worker should start");

        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            let changed = playback
                .advance(Instant::now())
                .expect("background decoding should succeed");

            if changed {
                let frame = playback.frame().expect("current video frame");
                assert_eq!(frame.width, 64);
                assert_eq!(frame.height, 48);
                return;
            }

            thread::sleep(Duration::from_millis(2));
        }

        panic!("background decoder did not deliver a frame within three seconds");
    }

    #[test]
    fn network_worker_delivers_decoded_video_frames() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../katz-media/tests/fixtures/tiny-vp9.webm");

        let bytes = fs::read(&fixture).expect("VP9 fixture should be readable");
        let mut playback = LocalVideoPlayback::spawn_shared_bytes(Arc::new(bytes))
            .expect("network decoder worker should start");

        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            let changed = playback
                .advance(Instant::now())
                .expect("network video decoding should succeed");

            if changed {
                let frame = playback.frame().expect("decoded network video frame");
                assert_eq!(frame.width, 64);
                assert_eq!(frame.height, 48);
                assert_eq!(frame.pixels.len(), 64 * 48);
                return;
            }

            thread::sleep(Duration::from_millis(2));
        }

        panic!("network decoder did not deliver a frame within three seconds");
    }

    #[test]
    fn shared_network_audio_worker_decodes_opus_samples() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../katz-media/tests/fixtures/tiny-vp9-opus.webm");

        let bytes = fs::read(&fixture).expect("combined WebM fixture should be readable");
        let decoder = WebmOpusDecoder::from_shared_bytes(Arc::new(bytes))
            .expect("shared Opus decoder should open");

        let (producer, mut consumer) = RingBuffer::<f32>::new(48_000 * 4);
        let (ready_sender, ready_receiver) = sync_channel(1);

        decode_audio_file(decoder, producer, ready_sender, 48_000, 1);

        ready_receiver
            .try_recv()
            .expect("audio worker should report that decoded samples are ready");

        let mut sample_count = 0usize;
        let mut peak = 0.0_f32;

        while let Ok(sample) = consumer.pop() {
            assert!(sample.is_finite());
            peak = peak.max(sample.abs());
            sample_count += 1;
        }

        assert!(
            sample_count > 48_000,
            "expected over one second of decoded audio, got {sample_count} samples"
        );
        assert!(
            peak > 0.02,
            "decoded shared-buffer audio should not be silent"
        );
    }

    fn timestamped_test_frame(timestamp: f64) -> GuiVideoFrame {
        GuiVideoFrame {
            width: 1,
            height: 1,
            timestamp_seconds: Some(timestamp),
            pixels: vec![0],
        }
    }

    #[test]
    fn audio_clock_holds_video_frames_until_their_timestamp() {
        let (sender, receiver) = sync_channel(4);
        assert!(
            sender
                .send(VideoWorkerMessage::Frame(timestamped_test_frame(0.0)))
                .is_ok()
        );
        assert!(
            sender
                .send(VideoWorkerMessage::Frame(timestamped_test_frame(0.1)))
                .is_ok()
        );

        let stats = Arc::new(AudioUnderrunStats::default());
        let clock = AudioPlaybackClock::new(Arc::clone(&stats.output_frames), 44_100);

        let mut playback = LocalVideoPlayback {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            media_start_seconds: None,
            audio_clock: Some(clock),
            finished: false,
        };

        let now = Instant::now();

        assert!(playback.advance(now).expect("first frame should present"));
        assert_eq!(
            playback.frame().and_then(|frame| frame.timestamp_seconds),
            Some(0.0)
        );

        assert!(!playback.advance(now).expect("future frame should wait"));
        assert_eq!(
            playback.frame().and_then(|frame| frame.timestamp_seconds),
            Some(0.0)
        );

        // Advance the simulated audio output clock by 100 ms.
        stats.record_output_callback(8_820, 2);

        assert!(playback.advance(now).expect("second frame should present"));
        assert_eq!(
            playback.frame().and_then(|frame| frame.timestamp_seconds),
            Some(0.1)
        );
    }

    #[test]
    fn audio_clock_skips_video_frames_that_are_already_late() {
        let (sender, receiver) = sync_channel(8);

        for timestamp in [0.0, 0.03, 0.06, 0.1] {
            assert!(
                sender
                    .send(VideoWorkerMessage::Frame(timestamped_test_frame(timestamp)))
                    .is_ok()
            );
        }

        let stats = Arc::new(AudioUnderrunStats::default());

        // The audio clock is already at 100 ms when video catches up.
        stats.record_output_callback(8_820, 2);

        let clock = AudioPlaybackClock::new(Arc::clone(&stats.output_frames), 44_100);

        let mut playback = LocalVideoPlayback {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            media_start_seconds: None,
            audio_clock: Some(clock),
            finished: false,
        };

        assert!(
            playback
                .advance(Instant::now())
                .expect("late frames should be skipped")
        );

        assert_eq!(
            playback.frame().and_then(|frame| frame.timestamp_seconds),
            Some(0.1)
        );
    }

    #[test]
    fn video_frame_is_centered_and_keeps_toolbar_pixels_untouched() {
        let frame = prepare_video_frame(VideoFrame {
            width: 2,
            height: 1,
            pts: Some(0),
            time_base: Default::default(),
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        })
        .unwrap();

        assert_eq!(frame.pixels, vec![0x00ff_0000, 0x0000_ff00]);

        let mut pixels = vec![0x0012_3456; 4 * 4];

        assert!(draw_video_frame(&frame, &mut pixels, 4, 4, 1));

        // The toolbar row is not part of the video viewport.
        assert_eq!(&pixels[0..4], &[0x0012_3456; 4]);

        // The 2:1 frame is centered and enlarged to 4x2.
        assert_eq!(pixels[4], 0x00ff_0000);
        assert_eq!(pixels[7], 0x0000_ff00);
        assert_eq!(pixels[8], 0x00ff_0000);
        assert_eq!(pixels[11], 0x0000_ff00);

        // The remaining content row is the letterbox background.
        assert_eq!(&pixels[12..16], &[0; 4]);
    }
}

#[cfg(test)]
mod scrollbar_drag_tests {
    use super::*;
    use katz_core::{JsValue, KatzEngine};
    use katz_css::compute_styles;
    use katz_layout::layout_document;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;
    use winit::keyboard::KeyCode;

    fn start_local_click_server(
        pages: Vec<(&'static str, &'static str)>,
        request_count: usize,
    ) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();

                let mut request = [0_u8; 8192];
                let length = stream.read(&mut request).unwrap();
                let request_text = String::from_utf8_lossy(&request[..length]);

                let request_path = request_text
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");

                let page = pages
                    .iter()
                    .find(|(path, _)| *path == request_path)
                    .map(|(_, body)| *body);

                let (status, body) = page
                    .map(|body| ("200 OK", body))
                    .unwrap_or(("404 Not Found", "<h1>Not found</h1>"));

                let response = format!(
                    "HTTP/1.1 {status}\r\n\
                     Content-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\
                     \r\n\
                     {body}",
                    body.len()
                );

                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        (format!("http://{address}/index.html"), server)
    }

    fn session_element_id(session: &KatzBrowserSession, id: &str) -> NodeId {
        let runtime = session.runtime().expect("active runtime");
        let document = runtime.document();
        find_element_by_id(&document, id).expect("fixture element")
    }

    #[test]
    fn physical_window_dimensions_convert_to_logical_css_viewport() {
        assert_eq!(logical_viewport_size(1280, 720, 1.0), (1280.0, 720.0));
        assert_eq!(logical_viewport_size(2560, 1440, 2.0), (1280.0, 720.0));
        assert_eq!(logical_viewport_size(1920, 1080, 1.5), (1280.0, 720.0));
        assert_eq!(logical_frame_dimensions(2560, 1440, 2.0), (1280, 720));
        assert_eq!(logical_frame_dimensions(1001, 701, 1.5), (668, 468));

        // Invalid scale factors fail safely to the 1x coordinate system.
        assert_eq!(logical_viewport_size(800, 600, 0.0), (800.0, 600.0));
        assert_eq!(logical_viewport_size(800, 600, f64::NAN), (800.0, 600.0));
    }

    #[test]
    fn physical_pointer_positions_and_deltas_convert_to_logical_pixels() {
        assert_eq!(
            physical_to_logical_position(300.0, 150.0, 1.5),
            Some((200.0, 100.0))
        );
        assert_eq!(
            physical_to_logical_delta(-30.0, 60.0, 2.0),
            Some((-15.0, 30.0))
        );
        assert_eq!(physical_to_logical_position(f64::NAN, 1.0, 2.0), None);
    }

    #[test]
    fn bilinear_frame_scaling_preserves_edges_and_interpolates_pixels() {
        let source = [
            0x00ff_0000, // red
            0x0000_ff00, // green
            0x0000_00ff, // blue
            0x00ff_ffff, // white
        ];
        let mut destination = [0; 9];

        assert!(scale_pixels_bilinear(&source, 2, 2, &mut destination, 3, 3,));

        assert_eq!(destination[0], 0x00ff_0000);
        assert_eq!(destination[2], 0x0000_ff00);
        assert_eq!(destination[6], 0x0000_00ff);
        assert_eq!(destination[8], 0x00ff_ffff);
        assert_eq!(destination[4], 0x0080_8080);

        let mut identical = [0; 4];
        assert!(scale_pixels_bilinear(&source, 2, 2, &mut identical, 2, 2,));
        assert_eq!(identical, source);

        assert!(!scale_pixels_bilinear(&source, 2, 2, &mut [], 2, 2));
        assert!(!scale_pixels_bilinear(&source, 0, 2, &mut identical, 2, 2));
    }

    #[test]
    fn touch_gesture_requires_threshold_and_reports_content_scroll_delta() {
        let mut gesture = TouchGesture::new(42, 100.0, 100.0);

        assert!(!gesture.dragging);
        assert_eq!(gesture.finger_id, 42);

        // A small movement below the threshold is still a tap candidate.
        assert_eq!(gesture.move_to(104.0, 103.0), None);
        assert!(!gesture.dragging);

        // Crossing the threshold starts a drag and accounts for all movement
        // since touch start, not only the final segment.
        assert_eq!(gesture.move_to(106.0, 108.0), Some((-6.0, -8.0)));
        assert!(gesture.dragging);

        // Later deltas are relative to the preceding move.
        assert_eq!(gesture.move_to(110.0, 105.0), Some((-4.0, 3.0)));

        // Non-finite input is ignored without advancing the gesture.
        let previous = gesture.last_x;
        assert_eq!(gesture.move_to(f64::NAN, 1.0), None);
        assert_eq!(gesture.last_x, previous);
    }

    #[test]
    fn winit_mouse_input_maps_to_dom_mouse_event_data() {
        assert_eq!(mouse_button_mapping(MouseButton::Left), Some((0, 1)));
        assert_eq!(mouse_button_mapping(MouseButton::Middle), Some((1, 4)));
        assert_eq!(mouse_button_mapping(MouseButton::Right), Some((2, 2)));
        assert_eq!(mouse_button_mapping(MouseButton::Back), Some((3, 8)));
        assert_eq!(mouse_button_mapping(MouseButton::Forward), Some((4, 16)));
        assert_eq!(mouse_button_mapping(MouseButton::Other(7)), None);

        let mut buttons = 0;
        update_mouse_button_mask(&mut buttons, 1, true);
        update_mouse_button_mask(&mut buttons, 4, true);
        assert_eq!(buttons, 5, "left and middle should both be held");

        update_mouse_button_mask(&mut buttons, 1, false);
        assert_eq!(buttons, 4, "releasing left should preserve middle");

        let modifiers = ModifiersState::SHIFT
            .union(ModifiersState::CONTROL)
            .union(ModifiersState::ALT)
            .union(ModifiersState::SUPER);

        let mouse = mouse_event_data(31.5, 72.25, 2, buttons, modifiers);
        assert_eq!(mouse.client_x, 31.5);
        assert_eq!(mouse.client_y, 72.25);
        assert_eq!(mouse.button, 2);
        assert_eq!(mouse.buttons, 4);
        assert!(mouse.shift_key);
        assert!(mouse.ctrl_key);
        assert!(mouse.alt_key);
        assert!(mouse.meta_key);
    }

    #[test]
    fn winit_keyboard_input_maps_to_dom_keyboard_event_data() {
        let modifiers = ModifiersState::SHIFT
            .union(ModifiersState::CONTROL)
            .union(ModifiersState::ALT)
            .union(ModifiersState::SUPER);

        let space = keyboard_event_data(
            &Key::Named(NamedKey::Space),
            &PhysicalKey::Code(KeyCode::Space),
            true,
            modifiers,
        );

        assert_eq!(space.key, " ");
        assert_eq!(space.code, "Space");
        assert!(space.repeat);
        assert!(space.shift_key);
        assert!(space.ctrl_key);
        assert!(space.alt_key);
        assert!(space.meta_key);

        let letter = keyboard_event_data(
            &Key::Character("a".into()),
            &PhysicalKey::Code(KeyCode::KeyA),
            false,
            ModifiersState::empty(),
        );

        assert_eq!(letter.key, "a");
        assert_eq!(letter.code, "KeyA");
        assert!(!letter.repeat);
        assert!(!letter.shift_key);
        assert!(!letter.ctrl_key);
        assert!(!letter.alt_key);
        assert!(!letter.meta_key);
    }

    #[test]
    fn canceled_keydowns_suppress_tab_and_scroll_default_actions() {
        let page = r#"
            <!doctype html>
            <html>
              <head><title>Keyboard Default Cancellation</title></head>
              <body><button id="target">Target</button></body>
            </html>
        "#;

        let (start_url, _server) = start_local_click_server(vec![("/index.html", page)], 1);

        let mut session = KatzBrowserSession::new().unwrap();
        session.navigate(&start_url).unwrap();

        session
            .evaluate(
                r#"
                let cancelKeyboardDefaults = true;
                let target = document.getElementById("target");
                target.focus();
                target.addEventListener("keydown", function(event) {
                    if (cancelKeyboardDefaults) {
                        event.preventDefault();
                    }
                });
                "#,
            )
            .unwrap();

        let target = {
            let document = session.runtime().unwrap().document();
            find_element_by_id(&document, "target").unwrap()
        };

        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(target),
            "fixture should begin with the target button focused"
        );

        let keyboard_for = |key: &str, shift: bool| KeyboardEventData {
            key: key.to_owned(),
            code: key.to_owned(),
            repeat: false,
            shift_key: shift,
            ctrl_key: false,
            alt_key: false,
            meta_key: false,
        };

        // Every one of these events is canceled by the page listener.
        // The shared production gate must therefore produce no default action.
        let canceled_cases = [
            (Key::Named(NamedKey::Tab), "Tab"),
            (Key::Named(NamedKey::ArrowDown), "ArrowDown"),
            (Key::Named(NamedKey::PageDown), "PageDown"),
            (Key::Named(NamedKey::Home), "Home"),
            (Key::Named(NamedKey::End), "End"),
        ];

        for (key, key_value) in canceled_cases {
            let action = dispatch_keydown_with_default_action(
                &mut session,
                &key,
                false,
                keyboard_for(key_value, false),
            )
            .unwrap();

            assert_eq!(
                action, None,
                "preventDefault() should suppress the {key_value} default action"
            );

            assert_eq!(
                session.runtime().unwrap().document().active_element(),
                Some(target),
                "canceled {key_value} must not move focus"
            );
        }

        // Disable cancellation and verify that the same gate allows the
        // production default-action mapping through.
        session.evaluate("cancelKeyboardDefaults = false;").unwrap();

        let allowed_cases = [
            (
                Key::Named(NamedKey::Tab),
                "Tab",
                false,
                KeyboardDefaultAction::FocusNext { backwards: false },
            ),
            (
                Key::Named(NamedKey::Tab),
                "Tab",
                true,
                KeyboardDefaultAction::FocusNext { backwards: true },
            ),
            (
                Key::Named(NamedKey::ArrowLeft),
                "ArrowLeft",
                false,
                KeyboardDefaultAction::ScrollBy { x: -48.0, y: 0.0 },
            ),
            (
                Key::Named(NamedKey::ArrowRight),
                "ArrowRight",
                false,
                KeyboardDefaultAction::ScrollBy { x: 48.0, y: 0.0 },
            ),
            (
                Key::Named(NamedKey::ArrowDown),
                "ArrowDown",
                false,
                KeyboardDefaultAction::ScrollBy { x: 0.0, y: 48.0 },
            ),
            (
                Key::Named(NamedKey::ArrowUp),
                "ArrowUp",
                false,
                KeyboardDefaultAction::ScrollBy { x: 0.0, y: -48.0 },
            ),
            (
                Key::Named(NamedKey::PageDown),
                "PageDown",
                false,
                KeyboardDefaultAction::PageScroll { direction: 1.0 },
            ),
            (
                Key::Named(NamedKey::PageUp),
                "PageUp",
                false,
                KeyboardDefaultAction::PageScroll { direction: -1.0 },
            ),
            (
                Key::Named(NamedKey::Home),
                "Home",
                false,
                KeyboardDefaultAction::ScrollToVerticalEdge { to_end: false },
            ),
            (
                Key::Named(NamedKey::End),
                "End",
                false,
                KeyboardDefaultAction::ScrollToVerticalEdge { to_end: true },
            ),
        ];

        for (key, key_value, shift, expected) in allowed_cases {
            let action = dispatch_keydown_with_default_action(
                &mut session,
                &key,
                shift,
                keyboard_for(key_value, shift),
            )
            .unwrap();

            assert_eq!(
                action,
                Some(expected),
                "uncanceled {key_value} should retain its default action"
            );
        }
    }

    #[test]
    fn automated_keyboard_activation_and_cancellation() {
        let index = r#"
            <!doctype html>
            <html>
              <head><title>Automated Keyboard Activation Test</title></head>
              <body>
                <a id="link" href="/destination.html">Navigate</a>
                <button id="button">Button</button>
                <button id="blocked">Blocked keydown</button>
                <a id="cancel-link" href="/destination.html">Canceled click</a>
              </body>
            </html>
        "#;

        let destination_page = r#"
            <!doctype html>
            <html>
              <head><title>Keyboard Destination</title></head>
              <body><h1>Keyboard navigation succeeded</h1></body>
            </html>
        "#;

        let (start_url, server) = start_local_click_server(
            vec![
                ("/index.html", index),
                ("/destination.html", destination_page),
            ],
            2,
        );

        let mut session = KatzBrowserSession::new().unwrap();
        session.navigate(&start_url).unwrap();

        session
            .evaluate(
                r#"
                let keyboardLog = "";
                let buttonClicks = 0;
                let blockedClicks = 0;

                let link = document.getElementById("link");
                link.addEventListener("keydown", function() {
                    keyboardLog = keyboardLog + "link-down,";
                });
                link.addEventListener("keyup", function() {
                    keyboardLog = keyboardLog + "link-up,";
                });
                link.addEventListener("click", function() {
                    keyboardLog = keyboardLog + "link-click,";
                });

                let button = document.getElementById("button");
                button.addEventListener("keydown", function() {
                    keyboardLog = keyboardLog + "button-down,";
                });
                button.addEventListener("keyup", function() {
                    keyboardLog = keyboardLog + "button-up,";
                });
                button.addEventListener("click", function() {
                    buttonClicks = buttonClicks + 1;
                    keyboardLog = keyboardLog + "button-click,";
                });

                let blocked = document.getElementById("blocked");
                blocked.addEventListener("keydown", function(event) {
                    event.preventDefault();
                });
                blocked.addEventListener("click", function() {
                    blockedClicks = blockedClicks + 1;
                });

                let cancelLink = document.getElementById("cancel-link");
                cancelLink.addEventListener("click", function(event) {
                    event.preventDefault();
                });
                "#,
            )
            .unwrap();

        let mut pending = HashMap::new();

        // Enter on a focused link dispatches keydown, then click.
        let link = session_element_id(&session, "link");
        session.runtime_mut().unwrap().focus_element(link).unwrap();

        let destination = dispatch_keyboard_activation_key_down(
            &mut session,
            KeyboardActivationKey::Enter,
            &mut pending,
        )
        .unwrap()
        .expect("Enter should activate the focused link");

        assert!(
            destination.ends_with("/destination.html"),
            "unexpected keyboard link destination: {destination}"
        );

        assert_eq!(
            dispatch_keyboard_activation_key_up(
                &mut session,
                KeyboardActivationKey::Enter,
                &mut pending,
            )
            .unwrap(),
            None,
        );

        assert_eq!(
            session.evaluate("keyboardLog").unwrap(),
            JsValue::String("link-down,link-click,link-up,".into()),
            "Enter should dispatch keydown, click, and keyup in order"
        );

        // Enter on a button activates on keydown.
        let button = session_element_id(&session, "button");
        session
            .runtime_mut()
            .unwrap()
            .focus_element(button)
            .unwrap();

        assert_eq!(
            dispatch_keyboard_activation_key_down(
                &mut session,
                KeyboardActivationKey::Enter,
                &mut pending,
            )
            .unwrap(),
            None,
            "button activation must not navigate"
        );

        assert_eq!(
            session.evaluate("buttonClicks").unwrap(),
            JsValue::Number(1.0)
        );

        dispatch_keyboard_activation_key_up(
            &mut session,
            KeyboardActivationKey::Enter,
            &mut pending,
        )
        .unwrap();

        // Space on a button must wait until keyup before dispatching click.
        assert_eq!(
            dispatch_keyboard_activation_key_down(
                &mut session,
                KeyboardActivationKey::Space,
                &mut pending,
            )
            .unwrap(),
            None,
        );

        assert_eq!(
            session.evaluate("buttonClicks").unwrap(),
            JsValue::Number(1.0),
            "Space must not click on keydown"
        );

        assert_eq!(
            dispatch_keyboard_activation_key_up(
                &mut session,
                KeyboardActivationKey::Space,
                &mut pending,
            )
            .unwrap(),
            None,
        );

        assert_eq!(
            session.evaluate("buttonClicks").unwrap(),
            JsValue::Number(2.0),
            "Space keyup should activate the button exactly once"
        );

        // A canceled keydown suppresses the button's default activation.
        let blocked = session_element_id(&session, "blocked");
        session
            .runtime_mut()
            .unwrap()
            .focus_element(blocked)
            .unwrap();

        dispatch_keyboard_activation_key_down(
            &mut session,
            KeyboardActivationKey::Space,
            &mut pending,
        )
        .unwrap();

        dispatch_keyboard_activation_key_up(
            &mut session,
            KeyboardActivationKey::Space,
            &mut pending,
        )
        .unwrap();

        assert_eq!(
            session.evaluate("blockedClicks").unwrap(),
            JsValue::Number(0.0),
            "preventDefault on keydown must suppress Space activation"
        );

        // A canceled click event suppresses link navigation.
        let cancel_link = session_element_id(&session, "cancel-link");
        session
            .runtime_mut()
            .unwrap()
            .focus_element(cancel_link)
            .unwrap();

        assert_eq!(
            dispatch_keyboard_activation_key_down(
                &mut session,
                KeyboardActivationKey::Enter,
                &mut pending,
            )
            .unwrap(),
            None,
            "preventDefault on click must suppress link navigation"
        );

        dispatch_keyboard_activation_key_up(
            &mut session,
            KeyboardActivationKey::Enter,
            &mut pending,
        )
        .unwrap();

        assert!(
            session.current_url().unwrap().ends_with("/index.html"),
            "a canceled keyboard click must not navigate"
        );

        assert_eq!(
            session.evaluate("keyboardLog").unwrap(),
            JsValue::String(
                concat!(
                    "link-down,link-click,link-up,",
                    "button-down,button-click,button-up,",
                    "button-down,button-up,button-click,"
                )
                .into()
            ),
            "button activation must preserve Enter and Space event ordering"
        );

        let navigation = session.navigate(&destination).unwrap();
        assert!(
            navigation.final_url.ends_with("/destination.html"),
            "keyboard link destination failed to load"
        );

        server.join().expect("local test server");
    }

    #[test]
    fn automated_mouse_link_activation() {
        let index = r#"
            <!doctype html>
            <html>
            <head><title>Automated Mouse Test</title></head>
            <body>
              <a id="link" href="/destination.html">
                <span id="left">Left part</span>
                <span id="right">Right part</span>
              </a>

              <a id="blocked" href="/blocked.html">
                <span id="blocked-child">Blocked link</span>
              </a>

              <p>
                <a id="first" href="/first.html">
                  <span id="first-child">First link</span>
                </a>
                <a id="second" href="/second.html">
                  <span id="second-child">Second link</span>
                </a>
              </p>
            </body>
            </html>
        "#;

        let destination_page = r#"
            <!doctype html>
            <html>
            <head><title>Destination Loaded</title></head>
            <body><h1>Destination success</h1></body>
            </html>
        "#;

        let (start_url, server) = start_local_click_server(
            vec![
                ("/index.html", index),
                ("/destination.html", destination_page),
            ],
            2,
        );

        let mut session = KatzBrowserSession::new().unwrap();
        session.navigate(&start_url).unwrap();

        session
            .evaluate(
                r#"
                let clickLog = "";
                let blockedClickCount = 0;

                let blocked = document.getElementById("blocked");
                blocked.addEventListener("mousedown", function(event) {
                    event.preventDefault();
                });
                blocked.addEventListener("click", function(event) {
                    blockedClickCount = blockedClickCount + 1;
                    event.preventDefault();
                });

                let first = document.getElementById("first");
                first.addEventListener("mousedown", function() {
                    clickLog = clickLog + "down,";
                });

                let second = document.getElementById("second");
                second.addEventListener("mouseup", function() {
                    clickLog = clickLog + "up,";
                });

                let link = document.getElementById("link");
                link.addEventListener("mousedown", function() {
                    clickLog = clickLog + "down,";
                });
                link.addEventListener("mouseup", function() {
                    clickLog = clickLog + "up,";
                });
                link.addEventListener("click", function() {
                    clickLog = clickLog + "click,";
                });
                "#,
            )
            .unwrap();

        let blocked = session_element_id(&session, "blocked-child");

        assert!(
            !dispatch_host_mouse_event(&mut session, blocked, "mousedown").unwrap(),
            "cancelled mousedown must report preventDefault"
        );

        assert_eq!(
            complete_mouse_click(&mut session, blocked, blocked).unwrap(),
            None,
            "cancelled click must not produce a navigation destination"
        );

        assert_eq!(
            session.evaluate("blockedClickCount").unwrap(),
            JsValue::Number(1.0),
            "the blocked link's click listener must run exactly once"
        );

        // Press inside one link and release inside a different link.
        let first = session_element_id(&session, "first-child");
        let second = session_element_id(&session, "second-child");

        assert!(dispatch_host_mouse_event(&mut session, first, "mousedown").unwrap());

        assert_eq!(
            complete_mouse_click(&mut session, first, second).unwrap(),
            None,
            "pressing one link and releasing on another must not activate either"
        );

        // Press and release on different descendants of the same link.
        let left = session_element_id(&session, "left");
        let right = session_element_id(&session, "right");

        assert!(dispatch_host_mouse_event(&mut session, left, "mousedown").unwrap());

        let destination = complete_mouse_click(&mut session, left, right)
            .unwrap()
            .expect("nested link click should resolve to its anchor");

        assert!(
            destination.ends_with("/destination.html"),
            "unexpected destination: {destination}"
        );

        assert_eq!(
            session.evaluate("clickLog").unwrap(),
            JsValue::String("down,up,down,up,click,".into()),
            "mousedown, mouseup, and retargeted click must arrive in order"
        );

        let navigation = session.navigate(&destination).unwrap();

        assert!(
            navigation.final_url.ends_with("/destination.html"),
            "destination response did not load: {}",
            navigation.final_url
        );

        assert_eq!(session.current_url(), Some(navigation.final_url.as_str()));

        server.join().expect("local test server");
    }

    fn close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.001,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn thumb_size_and_position_follow_scroll_offset() {
        let thumb = scrollbar_thumb_geometry(0.0, 100.0, 400.0, 150.0, 300.0).unwrap();
        close(thumb.height, 25.0);
        close(thumb.travel, 75.0);
        close(thumb.y, 37.5);
    }

    #[test]
    fn track_click_maps_to_top_middle_and_bottom() {
        close(
            scrollbar_track_click_offset(20.0, 10.0, 20.0, 80.0, 400.0).unwrap(),
            0.0,
        );
        close(
            scrollbar_track_click_offset(60.0, 10.0, 20.0, 80.0, 400.0).unwrap(),
            200.0,
        );
        close(
            scrollbar_track_click_offset(100.0, 10.0, 20.0, 80.0, 400.0).unwrap(),
            400.0,
        );
    }

    #[test]
    fn dragging_scales_with_pointer_motion_and_clamps() {
        close(
            scrollbar_drag_offset(100.0, 20.0, 400.0, 80.0).unwrap(),
            200.0,
        );
        close(
            scrollbar_drag_offset(100.0, -100.0, 400.0, 80.0).unwrap(),
            0.0,
        );
        close(
            scrollbar_drag_offset(100.0, 100.0, 400.0, 80.0).unwrap(),
            400.0,
        );
    }

    #[test]
    fn invalid_or_zero_sized_scrollbars_are_rejected() {
        assert!(scrollbar_thumb_geometry(0.0, 0.0, 400.0, 0.0, 300.0).is_none());
        assert!(scrollbar_drag_offset(0.0, 10.0, 100.0, 0.0).is_none());
    }

    #[test]
    fn horizontal_thumb_geometry_click_and_drag_use_horizontal_distance() {
        // The same geometry helpers serve horizontal tracks using x coordinates.
        let thumb = scrollbar_thumb_geometry(10.0, 100.0, 400.0, 150.0, 300.0).unwrap();

        close(thumb.y, 47.5);
        close(thumb.height, 25.0);
        close(thumb.travel, 75.0);

        close(
            scrollbar_track_click_offset(60.0, 10.0, thumb.height, thumb.travel, 300.0).unwrap(),
            150.0,
        );

        close(
            scrollbar_drag_offset(150.0, 25.0, 300.0, thumb.travel).unwrap(),
            250.0,
        );

        assert_eq!(
            scrollbar_pointer(ScrollbarAxis::Horizontal, 123.0, 45.0),
            123.0,
        );
        assert_eq!(
            scrollbar_pointer(ScrollbarAxis::Vertical, 123.0, 45.0),
            45.0,
        );
    }

    #[test]
    fn nested_wheel_delta_is_consumed_inner_first_on_both_axes() {
        let mut offsets = HashMap::from([(2, ScrollOffset { x: 40.0, y: 70.0 })]);

        let remainder = consume_nested_scroll_deltas(
            &mut offsets,
            vec![
                ScrollCandidate {
                    depth: 1,
                    node_index: 1,
                    max_x: 100.0,
                    max_y: 100.0,
                    scrollport_height: 120.0,
                },
                ScrollCandidate {
                    depth: 2,
                    node_index: 2,
                    max_x: 50.0,
                    max_y: 80.0,
                    scrollport_height: 120.0,
                },
            ],
            30.0,
            40.0,
        );

        close(remainder.x, 0.0);
        close(remainder.y, 0.0);
        assert!(remainder.changed);

        assert_eq!(offsets.get(&2), Some(&ScrollOffset { x: 50.0, y: 80.0 }),);
        assert_eq!(offsets.get(&1), Some(&ScrollOffset { x: 20.0, y: 30.0 }),);
    }

    #[test]
    fn nested_wheel_delta_transfers_each_axis_independently() {
        let mut offsets = HashMap::from([(2, ScrollOffset { x: 40.0, y: 0.0 })]);

        let remainder = consume_nested_scroll_deltas(
            &mut offsets,
            vec![
                ScrollCandidate {
                    depth: 1,
                    node_index: 1,
                    max_x: 100.0,
                    max_y: 100.0,
                    scrollport_height: 120.0,
                },
                ScrollCandidate {
                    depth: 2,
                    node_index: 2,
                    max_x: 50.0,
                    max_y: 0.0,
                    scrollport_height: 120.0,
                },
            ],
            20.0,
            30.0,
        );

        close(remainder.x, 0.0);
        close(remainder.y, 0.0);

        assert_eq!(offsets.get(&2), Some(&ScrollOffset { x: 50.0, y: 0.0 }),);
        assert_eq!(offsets.get(&1), Some(&ScrollOffset { x: 10.0, y: 30.0 }),);
    }

    #[test]
    fn keyboard_page_step_prefers_deepest_vertical_scrollport() {
        let candidates = vec![
            ScrollCandidate {
                depth: 1,
                node_index: 1,
                max_x: 0.0,
                max_y: 300.0,
                scrollport_height: 120.0,
            },
            ScrollCandidate {
                depth: 2,
                node_index: 2,
                max_x: 100.0,
                max_y: 80.0,
                scrollport_height: 60.0,
            },
            ScrollCandidate {
                depth: 3,
                node_index: 3,
                max_x: 100.0,
                max_y: 0.0,
                scrollport_height: 20.0,
            },
        ];

        // The deepest candidate is horizontal-only, so use the next
        // deepest vertical container: 80% of 60px, subject to the 48px floor.
        close(keyboard_page_step(&candidates, 768.0), 48.0);
        close(keyboard_page_step(&[], 768.0), 614.4);
    }

    #[test]
    fn home_and_end_target_deepest_vertical_container() {
        let candidates = vec![
            ScrollCandidate {
                depth: 1,
                node_index: 1,
                max_x: 0.0,
                max_y: 200.0,
                scrollport_height: 120.0,
            },
            ScrollCandidate {
                depth: 2,
                node_index: 2,
                max_x: 0.0,
                max_y: 80.0,
                scrollport_height: 60.0,
            },
        ];

        let mut offsets = HashMap::from([
            (1, ScrollOffset { x: 0.0, y: 30.0 }),
            (2, ScrollOffset { x: 0.0, y: 15.0 }),
        ]);

        assert_eq!(
            set_nested_scroll_edge(&mut offsets, candidates.clone(), false),
            Some(true),
        );
        close(offsets.get(&2).unwrap().y, 0.0);
        close(offsets.get(&1).unwrap().y, 30.0);

        assert_eq!(
            set_nested_scroll_edge(&mut offsets, candidates.clone(), true),
            Some(true),
        );
        close(offsets.get(&2).unwrap().y, 80.0);
        close(offsets.get(&1).unwrap().y, 30.0);

        assert_eq!(
            set_nested_scroll_edge(&mut offsets, candidates, true),
            Some(false),
        );

        let horizontal_only = vec![ScrollCandidate {
            depth: 1,
            node_index: 3,
            max_x: 100.0,
            max_y: 0.0,
            scrollport_height: 60.0,
        }];
        assert_eq!(
            set_nested_scroll_edge(&mut offsets, horizontal_only, false),
            None,
        );
    }

    #[test]
    fn real_nested_layout_keyboard_navigation_targets_inner_scrollport() {
        let (layout, styles, _outer_id, inner_id) = nested_layout_fixture();
        let inner = layout
            .scroll_containers(&styles)
            .into_iter()
            .find(|container| container.node_index == inner_id)
            .unwrap();

        let candidates = scroll_candidates_at_cursor(
            &layout,
            &styles,
            &HashMap::new(),
            0.0,
            (inner.scrollport.x + 5.0) as f64,
            (inner.scrollport.y + 5.0) as f64,
        );

        assert!(
            candidates
                .iter()
                .any(|candidate| candidate.node_index == inner_id)
        );
        close(
            keyboard_page_step(&candidates, 768.0),
            (inner.scrollport.height * 0.8).max(48.0),
        );

        let mut offsets = HashMap::new();
        assert_eq!(
            set_nested_scroll_edge(&mut offsets, candidates.clone(), true),
            Some(true),
        );
        close(offsets.get(&inner_id).unwrap().y, inner.max_scroll_y);

        assert_eq!(
            set_nested_scroll_edge(&mut offsets, candidates, false),
            Some(true),
        );
        close(offsets.get(&inner_id).unwrap().y, 0.0);
    }

    fn tab_order_fixture() -> (Document, ComputedStyles, LayoutTree) {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #display-none { display: none; }
                  #visibility-hidden { visibility: hidden; }
                </style>
              </head>
              <body>
                <a id="link" href="/next">Link</a>
                <button id="positive-two" tabindex="2">Two</button>
                <button id="positive-one" tabindex="1">One</button>
                <button id="zero" tabindex="0">Zero</button>
                <button id="negative" tabindex="-1">Negative</button>
                <button id="disabled" disabled>Disabled</button>
                <input id="hidden-input" type="hidden">
                <button id="hidden" hidden>Hidden</button>
                <button id="display-none">Not displayed</button>
                <button id="visibility-hidden">Not visible</button>
                <div inert><button id="inert-child">Inert</button></div>
                <div id="editable" contenteditable="true">Editable</div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(500.0));
        (document, styles, layout)
    }

    #[test]
    fn tab_order_sorts_positive_indices_and_filters_ineligible_elements() {
        let (document, styles, layout) = tab_order_fixture();
        let stops = collect_tab_stops(&document, &styles, &layout);

        let ids: Vec<String> = stops
            .iter()
            .map(|stop| {
                document
                    .get_attribute(stop.node_id, "id")
                    .unwrap()
                    .unwrap()
                    .to_owned()
            })
            .collect();

        assert_eq!(
            ids,
            vec!["positive-one", "positive-two", "link", "zero", "editable",]
        );
    }

    #[test]
    fn tab_and_shift_tab_advance_and_wrap_in_tab_order() {
        let (document, styles, layout) = tab_order_fixture();
        let stops = collect_tab_stops(&document, &styles, &layout);

        assert!(stops.len() >= 2);

        let first = stops.first().unwrap().node_id;
        let second = stops[1].node_id;
        let last = stops.last().unwrap().node_id;

        assert_eq!(next_tab_stop(&stops, None, false), Some(first));
        assert_eq!(next_tab_stop(&stops, None, true), Some(last));
        assert_eq!(next_tab_stop(&stops, Some(first), false), Some(second));
        assert_eq!(next_tab_stop(&stops, Some(first), true), Some(last));
        assert_eq!(next_tab_stop(&stops, Some(last), false), Some(first));
    }

    #[test]
    fn empty_tab_order_has_no_next_focus_target() {
        assert_eq!(next_tab_stop(&[], None, false), None);
        assert_eq!(next_tab_stop(&[], None, true), None);
    }

    fn find_element_by_id(document: &Document, wanted: &str) -> Option<NodeId> {
        fn visit(document: &Document, id: NodeId, wanted: &str) -> Option<NodeId> {
            if document.get_attribute(id, "id").ok().flatten() == Some(wanted) {
                return Some(id);
            }

            let node = document.get(id)?;
            for child in node.children() {
                if let Some(found) = visit(document, *child, wanted) {
                    return Some(found);
                }
            }

            None
        }

        visit(document, document.root(), wanted)
    }

    #[test]
    fn tab_navigation_dispatches_focus_events_wraps_and_reveals_controls() {
        let page = r#"
            <!doctype html>
            <html>
              <head>
                <title>Automated Keyboard Focus Test</title>
                <style>
                  html, body {
                    margin: 0;
                    padding: 0;
                  }
                  #scroller {
                    width: 160px;
                    height: 48px;
                    margin: 0;
                    padding: 0;
                    overflow-y: auto;
                  }
                  #spacer {
                    height: 120px;
                  }
                  button {
                    display: block;
                    width: 80px;
                    height: 20px;
                    margin: 0;
                    padding: 0;
                    border: 0;
                  }
                </style>
              </head>
              <body>
                <div id="scroller">
                  <button id="first">First</button>
                  <div id="spacer"></div>
                  <button id="second">Second</button>
                </div>
              </body>
            </html>
        "#;

        let (start_url, server) = start_local_click_server(vec![("/index.html", page)], 1);

        let mut session = KatzBrowserSession::new().unwrap();
        session.navigate(&start_url).unwrap();

        session
            .evaluate(
                r#"
                let focusLog = "";

                let first = document.getElementById("first");
                first.addEventListener("focus", function() {
                    focusLog = focusLog + "first-focus,";
                });
                first.addEventListener("blur", function() {
                    focusLog = focusLog + "first-blur,";
                });

                let second = document.getElementById("second");
                second.addEventListener("focus", function() {
                    focusLog = focusLog + "second-focus,";
                });
                second.addEventListener("blur", function() {
                    focusLog = focusLog + "second-blur,";
                });
                "#,
            )
            .unwrap();

        let (styles, layout, first, second, scroller, scroll_container) = {
            let document = session.runtime().unwrap().document();
            let styles = compute_styles(&document);
            let layout = layout_document(
                &document,
                &styles,
                LayoutOptions::new(220.0).with_viewport_height(80.0),
            );

            let first = find_element_by_id(&document, "first").unwrap();
            let second = find_element_by_id(&document, "second").unwrap();
            let scroller = find_element_by_id(&document, "scroller").unwrap();

            let scroll_container = layout
                .scroll_containers(&styles)
                .into_iter()
                .find(|container| container.node_index == scroller.index())
                .expect("fixture scroll container");

            (styles, layout, first, second, scroller, scroll_container)
        };

        assert!(
            scroll_container.max_scroll_y > 0.0,
            "fixture must have a vertical scroll range"
        );

        let second_box = layout.get(second).expect("second button layout box");
        assert!(
            second_box.border_box.bottom() > scroll_container.scrollport.bottom(),
            "second button must initially be below the scrollport"
        );

        let mut page_scroll_y = 0.0;
        let mut scroll_offsets = HashMap::new();

        // Tab from the unfocused document selects the first button.
        assert_eq!(
            focus_next_element(
                &mut session,
                &styles,
                &layout,
                false,
                &mut page_scroll_y,
                &mut scroll_offsets,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 220.0,
                    height: 80.0,
                },
            )
            .unwrap(),
            Some(false),
        );
        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(first),
        );

        // The next Tab selects the off-screen button and scrolls it into view.
        assert_eq!(
            focus_next_element(
                &mut session,
                &styles,
                &layout,
                false,
                &mut page_scroll_y,
                &mut scroll_offsets,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 220.0,
                    height: 80.0,
                },
            )
            .unwrap(),
            Some(true),
        );
        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(second),
        );

        let second_scroll = scroll_offsets
            .get(&scroller.index())
            .expect("scroller offset after focusing second button")
            .y;

        assert!(second_scroll > 0.0);
        assert!(second_scroll <= scroll_container.max_scroll_y);

        let second_screen_y = second_box.border_box.y - second_scroll;
        assert!(
            second_screen_y >= scroll_container.scrollport.y - 0.001,
            "focused button should not remain above the scrollport"
        );
        assert!(
            second_screen_y + second_box.border_box.height
                <= scroll_container.scrollport.bottom() + 0.001,
            "focused button should fit inside the scrollport"
        );

        // Tab wraps from the final stop to the first stop.
        assert_eq!(
            focus_next_element(
                &mut session,
                &styles,
                &layout,
                false,
                &mut page_scroll_y,
                &mut scroll_offsets,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 220.0,
                    height: 80.0,
                },
            )
            .unwrap(),
            Some(true),
        );
        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(first),
        );

        // Shift+Tab moves backwards and wraps from first to last.
        assert_eq!(
            focus_next_element(
                &mut session,
                &styles,
                &layout,
                true,
                &mut page_scroll_y,
                &mut scroll_offsets,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 220.0,
                    height: 80.0,
                },
            )
            .unwrap(),
            Some(true),
        );
        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(second),
        );

        assert_eq!(
            focus_next_element(
                &mut session,
                &styles,
                &layout,
                true,
                &mut page_scroll_y,
                &mut scroll_offsets,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 220.0,
                    height: 80.0,
                },
            )
            .unwrap(),
            Some(true),
        );
        assert_eq!(
            session.runtime().unwrap().document().active_element(),
            Some(first),
        );

        assert_eq!(
            session.evaluate("focusLog").unwrap(),
            JsValue::String(
                concat!(
                    "first-focus,",
                    "first-blur,second-focus,",
                    "second-blur,first-focus,",
                    "first-blur,second-focus,",
                    "second-blur,first-focus,"
                )
                .into()
            ),
            "focus and blur listeners must run in order for every traversal"
        );

        server.join().expect("local test server");
    }

    #[test]
    fn focusing_offscreen_nested_element_reveals_inner_and_outer_scrollports() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #outer {
                    width: 120px;
                    height: 80px;
                    margin: 0;
                    padding: 0;
                    overflow: auto;
                  }
                  #inner {
                    display: block;
                    width: 80px;
                    height: 50px;
                    margin-left: 180px;
                    margin-top: 160px;
                    padding: 0;
                    overflow: auto;
                  }
                  #inner-content {
                    width: 260px;
                    height: 240px;
                    margin: 0;
                    padding: 0;
                  }
                  #focus-target {
                    display: block;
                    width: 20px;
                    height: 16px;
                    margin-left: 230px;
                    margin-top: 210px;
                    padding: 0;
                    border: 0;
                  }
                </style>
              </head>
              <body>
                <div id="outer">
                  <div id="inner">
                    <div id="inner-content">
                      <button id="focus-target">Continue</button>
                    </div>
                  </div>
                </div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(
            &document,
            &styles,
            LayoutOptions::new(120.0).with_viewport_height(80.0),
        );

        let target = find_element_by_id(&document, "focus-target").unwrap();
        let outer_id = find_element_by_id(&document, "outer").unwrap();
        let inner_id = find_element_by_id(&document, "inner").unwrap();

        let containers = layout.scroll_containers(&styles);
        let outer = containers
            .iter()
            .find(|item| item.node_index == outer_id.index())
            .expect("outer scroll container");
        let inner = containers
            .iter()
            .find(|item| item.node_index == inner_id.index())
            .expect("inner scroll container");

        assert!(outer.max_scroll_x > 0.0 && outer.max_scroll_y > 0.0);
        assert!(inner.max_scroll_x > 0.0 && inner.max_scroll_y > 0.0);

        let mut page_scroll = 0.0;
        let mut offsets = HashMap::new();

        assert!(reveal_focused_element(
            &layout,
            &styles,
            target,
            &mut page_scroll,
            &mut offsets,
            120.0,
            80.0,
        ));

        let inner_offset = offsets.get(&inner_id.index()).copied().unwrap();
        let outer_offset = offsets.get(&outer_id.index()).copied().unwrap();

        assert!(inner_offset.x > 0.0 && inner_offset.y > 0.0);
        assert!(outer_offset.x > 0.0 && outer_offset.y > 0.0);

        let target_rect = layout.get(target).unwrap().border_box;
        let target_scroll =
            effective_gui_scroll(layout.ancestor_boxes(target), page_scroll, &offsets);
        let target_screen = Rect {
            x: target_rect.x - target_scroll.x,
            y: target_rect.y - target_scroll.y,
            ..target_rect
        };

        let inner_scroll =
            effective_gui_scroll(layout.ancestor_boxes(inner_id), page_scroll, &offsets);
        let inner_screen = Rect {
            x: inner.scrollport.x - inner_scroll.x,
            y: inner.scrollport.y - inner_scroll.y,
            ..inner.scrollport
        };

        let outer_scroll =
            effective_gui_scroll(layout.ancestor_boxes(outer_id), page_scroll, &offsets);
        let outer_screen = Rect {
            x: outer.scrollport.x - outer_scroll.x,
            y: outer.scrollport.y - outer_scroll.y,
            ..outer.scrollport
        };

        let fits = |target: Rect, port: Rect| {
            target.x >= port.x - 0.01
                && target.y >= port.y - 0.01
                && target.right() <= port.right() + 0.01
                && target.bottom() <= port.bottom() + 0.01
        };

        assert!(
            fits(target_screen, inner_screen),
            "target should fit inner scrollport"
        );
        assert!(
            fits(target_screen, outer_screen),
            "target should fit outer scrollport"
        );
        assert!(page_scroll.abs() < 0.01);
    }

    #[test]
    fn click_target_uses_nearest_common_inclusive_ancestor() {
        let document = KatzEngine::new().parse_html(
            r#"
            <html>
              <body>
                <main id="main">
                  <a id="link" href="/next">
                    <span id="left">Left</span>
                    <span id="right">Right</span>
                  </a>
                  <span id="outside">Outside</span>
                </main>
              </body>
            </html>
            "#,
        );

        let main = find_element_by_id(&document, "main").unwrap();
        let link = find_element_by_id(&document, "link").unwrap();
        let left = find_element_by_id(&document, "left").unwrap();
        let right = find_element_by_id(&document, "right").unwrap();
        let outside = find_element_by_id(&document, "outside").unwrap();

        assert_eq!(
            common_inclusive_ancestor(&document, left, right),
            Some(link),
        );
        assert_eq!(
            common_inclusive_ancestor(&document, left, outside),
            Some(main),
        );
        assert_eq!(common_inclusive_ancestor(&document, left, left), Some(left),);
    }

    #[test]
    fn mouse_event_hit_test_targets_nested_element() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #link { display: inline; }
                  #inner { display: inline; }
                </style>
              </head>
              <body>
                <a id="link" href="/next">
                  <span id="inner">Open link</span>
                </a>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(
            &document,
            &styles,
            LayoutOptions::new(220.0).with_viewport_height(100.0),
        );

        let inner = find_element_by_id(&document, "inner").unwrap();
        let inner_box = layout.get(inner).expect("nested span layout box");
        let rect = inner_box
            .fragments
            .first()
            .copied()
            .unwrap_or(inner_box.border_box);

        let hit = event_target_at_point(
            &document,
            &styles,
            &layout,
            &HashMap::new(),
            0.0,
            (rect.x + rect.width / 2.0) as f64,
            (rect.y + rect.height / 2.0) as f64,
        );

        assert_eq!(
            hit,
            Some(inner),
            "event target should be the nested span, not its ancestor link"
        );
    }

    #[test]
    fn mouse_hit_test_selects_deepest_focusable_control() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #container {
                    display: block;
                    width: 140px;
                    height: 100px;
                  }
                  #button {
                    display: block;
                    width: 100px;
                    height: 40px;
                    margin: 0;
                  }
                  #disabled {
                    display: block;
                    width: 100px;
                    height: 30px;
                    margin: 8px 0 0;
                  }
                  #negative {
                    display: block;
                    width: 100px;
                    height: 30px;
                    margin: 8px 0 0;
                  }
                </style>
              </head>
              <body>
                <div id="container" tabindex="0">
                  <button id="button"><span>Press here</span></button>
                  <button id="disabled" disabled>Disabled</button>
                  <div id="negative" tabindex="-1">Programmatic tabindex</div>
                </div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(
            &document,
            &styles,
            LayoutOptions::new(240.0).with_viewport_height(180.0),
        );

        let button = find_element_by_id(&document, "button").unwrap();
        let disabled = find_element_by_id(&document, "disabled").unwrap();
        let negative = find_element_by_id(&document, "negative").unwrap();

        let button_rect = layout.get(button).unwrap().border_box;
        let button_x = (button_rect.x + button_rect.width / 2.0) as f64;
        let button_y = (button_rect.y + button_rect.height / 2.0) as f64;

        assert_eq!(
            focus_target_at_point(
                &document,
                &styles,
                &layout,
                &HashMap::new(),
                0.0,
                button_x,
                button_y,
            ),
            Some(button),
            "clicking button content should focus the button, not its tabindex parent"
        );

        let disabled_rect = layout.get(disabled).unwrap().border_box;
        assert_eq!(
            focus_target_at_point(
                &document,
                &styles,
                &layout,
                &HashMap::new(),
                0.0,
                (disabled_rect.x + disabled_rect.width / 2.0) as f64,
                (disabled_rect.y + disabled_rect.height / 2.0) as f64,
            ),
            Some(find_element_by_id(&document, "container").unwrap()),
            "disabled controls should not themselves become focus targets"
        );

        let negative_rect = layout.get(negative).unwrap().border_box;
        assert_eq!(
            focus_target_at_point(
                &document,
                &styles,
                &layout,
                &HashMap::new(),
                0.0,
                (negative_rect.x + negative_rect.width / 2.0) as f64,
                (negative_rect.y + negative_rect.height / 2.0) as f64,
            ),
            Some(negative),
            "a negative tabindex element can still receive mouse focus"
        );
    }

    #[test]
    fn mouse_hit_test_respects_nested_scroll_offsets_and_clipping() {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #scroller {
                    display: block;
                    width: 100px;
                    height: 70px;
                    margin: 0;
                    padding: 0;
                    overflow: auto;
                  }
                  #content {
                    width: 320px;
                    height: 260px;
                    margin: 0;
                    padding: 0;
                  }
                  #target {
                    display: block;
                    width: 40px;
                    height: 24px;
                    margin-left: 230px;
                    margin-top: 190px;
                  }
                </style>
              </head>
              <body>
                <div id="scroller">
                  <div id="content">
                    <button id="target">Target</button>
                  </div>
                </div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(
            &document,
            &styles,
            LayoutOptions::new(100.0).with_viewport_height(70.0),
        );

        let scroller = find_element_by_id(&document, "scroller").unwrap();
        let target = find_element_by_id(&document, "target").unwrap();
        let container = layout
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.node_index == scroller.index())
            .expect("scroll container");

        assert!(container.max_scroll_x > 0.0);
        assert!(container.max_scroll_y > 0.0);

        let target_rect = layout.get(target).unwrap().border_box;
        let center = |rect: Rect| {
            (
                (rect.x + rect.width / 2.0) as f64,
                (rect.y + rect.height / 2.0) as f64,
            )
        };

        let (initial_x, initial_y) = center(target_rect);
        assert_eq!(
            focus_target_at_point(
                &document,
                &styles,
                &layout,
                &HashMap::new(),
                0.0,
                initial_x,
                initial_y,
            ),
            None,
            "off-screen content must not be hit through an overflow clip"
        );

        let offsets = HashMap::from([(
            scroller.index(),
            ScrollOffset {
                x: container.max_scroll_x,
                y: container.max_scroll_y,
            },
        )]);

        let screen_target = Rect {
            x: target_rect.x - container.max_scroll_x,
            y: target_rect.y - container.max_scroll_y,
            ..target_rect
        };
        let (visible_x, visible_y) = center(screen_target);

        assert_eq!(
            focus_target_at_point(
                &document, &styles, &layout, &offsets, 0.0, visible_x, visible_y,
            ),
            Some(target),
            "the same target should be hit after its scroll container reveals it"
        );
    }

    fn nested_layout_fixture() -> (LayoutTree, ComputedStyles, usize, usize) {
        let document = KatzEngine::new().parse_html(
            r##"
            <html>
              <head>
                <style>
                  html, body { margin: 0; padding: 0; }
                  #outer {
                    width: 200px; height: 120px;
                    margin: 0; padding: 0; overflow: auto;
                  }
                  #inner {
                    width: 100px; height: 60px;
                    margin: 0; padding: 0; overflow: auto;
                  }
                  #inner-content {
                    width: 300px; height: 180px;
                    margin: 0; padding: 0;
                  }
                  #outer-content {
                    width: 300px; height: 180px;
                    margin: 0; padding: 0;
                  }
                </style>
              </head>
              <body>
                <div id="outer">
                  <div id="inner"><div id="inner-content"></div></div>
                  <div id="outer-content"></div>
                </div>
              </body>
            </html>
            "##,
        );

        let styles = compute_styles(&document);
        let layout = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let containers = layout.scroll_containers(&styles);

        let outer = containers
            .iter()
            .find(|item| (item.scrollport.width - 200.0).abs() < 0.1)
            .expect("outer scroll container");
        let inner = containers
            .iter()
            .find(|item| (item.scrollport.width - 100.0).abs() < 0.1)
            .expect("inner scroll container");

        assert!(outer.max_scroll_x > 0.0 && outer.max_scroll_y > 0.0);
        assert!(inner.max_scroll_x > 0.0 && inner.max_scroll_y > 0.0);

        (layout, styles, outer.node_index, inner.node_index)
    }

    #[test]
    fn automated_nested_scrollbar_and_wheel_interactions() {
        let (layout, styles, outer_id, inner_id) = nested_layout_fixture();

        let containers = layout.scroll_containers(&styles);
        let outer = containers
            .iter()
            .find(|item| item.node_index == outer_id)
            .unwrap();
        let inner = containers
            .iter()
            .find(|item| item.node_index == inner_id)
            .unwrap();

        // Start with the outer container offset so scrollbar hit-testing
        // must account for the parent's transformed screen coordinates.
        let mut offsets = HashMap::from([(outer_id, ScrollOffset { x: 5.0, y: 10.0 })]);

        // Vertical track click followed by a vertical thumb drag.
        let vertical_track_x = inner.scrollport.right() - 8.0 - 5.0;
        let vertical_track_y = inner.scrollport.y - 10.0;
        let vertical_track_height = inner.scrollport.height - 8.0;

        let vertical_click_x = vertical_track_x + 3.0;
        let vertical_click_y = vertical_track_y + vertical_track_height * 0.75;

        let vertical_drag = begin_scrollbar_drag_at(
            &layout,
            &styles,
            &mut offsets,
            0.0,
            vertical_click_x as f64,
            vertical_click_y as f64,
        )
        .expect("vertical scrollbar track click");

        assert!(matches!(vertical_drag.axis, ScrollbarAxis::Vertical));
        assert_eq!(vertical_drag.node_index, inner_id);

        let after_vertical_track_click = offsets[&inner_id].y;
        assert!(
            after_vertical_track_click > inner.max_scroll_y * 0.5,
            "track click should move the vertical thumb toward the clicked position"
        );

        assert!(update_scrollbar_drag_at(
            &mut offsets,
            vertical_drag,
            vertical_click_x as f64,
            (vertical_click_y + vertical_drag.thumb_travel * 0.1) as f64,
        ));

        let after_vertical_drag = offsets[&inner_id].y;
        assert!(after_vertical_drag > after_vertical_track_click);
        assert!(after_vertical_drag <= inner.max_scroll_y);

        // Horizontal track click followed by a horizontal thumb drag.
        let horizontal_track_x = inner.scrollport.x - 5.0;
        let horizontal_track_y = inner.scrollport.bottom() - 10.0 - 8.0;
        let horizontal_track_width = inner.scrollport.width - 8.0;

        let horizontal_click_x = horizontal_track_x + horizontal_track_width * 0.75;
        let horizontal_click_y = horizontal_track_y + 4.0;

        let horizontal_drag = begin_scrollbar_drag_at(
            &layout,
            &styles,
            &mut offsets,
            0.0,
            horizontal_click_x as f64,
            horizontal_click_y as f64,
        )
        .expect("horizontal scrollbar track click");

        assert!(matches!(horizontal_drag.axis, ScrollbarAxis::Horizontal));
        assert_eq!(horizontal_drag.node_index, inner_id);

        let after_horizontal_track_click = offsets[&inner_id].x;
        assert!(
            after_horizontal_track_click > inner.max_scroll_x * 0.5,
            "horizontal track click should move the thumb toward the clicked position"
        );

        assert!(update_scrollbar_drag_at(
            &mut offsets,
            horizontal_drag,
            (horizontal_click_x + horizontal_drag.thumb_travel * 0.1) as f64,
            horizontal_click_y as f64,
        ));

        let after_horizontal_drag = offsets[&inner_id].x;
        assert!(after_horizontal_drag > after_horizontal_track_click);
        assert!(after_horizontal_drag <= inner.max_scroll_x);

        // A wheel gesture over the inner scrollport must consume movement
        // there first, then hand the unconsumed portion to the outer port.
        let mut wheel_offsets = HashMap::from([(
            inner_id,
            ScrollOffset {
                x: inner.max_scroll_x - 5.0,
                y: inner.max_scroll_y - 7.0,
            },
        )]);

        let candidates = scroll_candidates_at_cursor(
            &layout,
            &styles,
            &wheel_offsets,
            0.0,
            (inner.scrollport.x + 20.0) as f64,
            (inner.scrollport.y + 20.0) as f64,
        );

        assert_eq!(candidates.len(), 2);

        let remainder = consume_nested_scroll_deltas(&mut wheel_offsets, candidates, 20.0, 30.0);

        assert!(remainder.changed);
        close(remainder.x, 0.0);
        close(remainder.y, 0.0);

        let inner_after_wheel = wheel_offsets[&inner_id];
        close(inner_after_wheel.x, inner.max_scroll_x);
        close(inner_after_wheel.y, inner.max_scroll_y);

        let outer_after_wheel = wheel_offsets[&outer_id];
        close(outer_after_wheel.x, 15.0);
        close(outer_after_wheel.y, 23.0);

        // Once the inner and outer containers are at their limits, the
        // unconsumed remainder must be returned rather than discarded.
        let mut edge_offsets = HashMap::from([
            (
                inner_id,
                ScrollOffset {
                    x: inner.max_scroll_x,
                    y: inner.max_scroll_y,
                },
            ),
            (
                outer_id,
                ScrollOffset {
                    x: outer.max_scroll_x,
                    y: outer.max_scroll_y,
                },
            ),
        ]);

        let edge_candidates = scroll_candidates_at_cursor(
            &layout,
            &styles,
            &edge_offsets,
            0.0,
            (inner.scrollport.x + 20.0) as f64,
            (inner.scrollport.y + 20.0) as f64,
        );

        let edge_remainder =
            consume_nested_scroll_deltas(&mut edge_offsets, edge_candidates, 12.0, 14.0);

        close(edge_remainder.x, 12.0);
        close(edge_remainder.y, 14.0);
        assert!(!edge_remainder.changed);
    }

    #[test]
    fn real_nested_layout_selects_inner_horizontal_and_vertical_scrollbars() {
        let (layout, styles, outer_id, inner_id) = nested_layout_fixture();

        let inner = layout
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.node_index == inner_id)
            .unwrap();

        let offsets = HashMap::from([(outer_id, ScrollOffset { x: 5.0, y: 10.0 })]);

        let horizontal_hit = scrollbar_drag_hit_at(
            &layout,
            &styles,
            &offsets,
            0.0,
            (inner.scrollport.x + 4.0 - 5.0) as f64,
            (inner.scrollport.bottom() - 5.0 - 10.0) as f64,
        )
        .expect("inner horizontal scrollbar hit");

        assert_eq!(horizontal_hit.drag.node_index, inner_id);
        assert!(matches!(
            horizontal_hit.drag.axis,
            ScrollbarAxis::Horizontal
        ));

        let vertical_hit = scrollbar_drag_hit_at(
            &layout,
            &styles,
            &offsets,
            0.0,
            (inner.scrollport.right() - 5.0 - 5.0) as f64,
            (inner.scrollport.y + 4.0 - 10.0) as f64,
        )
        .expect("inner vertical scrollbar hit");

        assert_eq!(vertical_hit.drag.node_index, inner_id);
        assert!(matches!(vertical_hit.drag.axis, ScrollbarAxis::Vertical));
    }

    #[test]
    fn real_nested_layout_routes_wheel_inner_first_and_hands_off_at_edges() {
        let (layout, styles, outer_id, inner_id) = nested_layout_fixture();

        let containers = layout.scroll_containers(&styles);
        let outer = containers
            .iter()
            .find(|item| item.node_index == outer_id)
            .unwrap();
        let inner = containers
            .iter()
            .find(|item| item.node_index == inner_id)
            .unwrap();

        let cursor_x = inner.scrollport.x + 5.0;
        let cursor_y = inner.scrollport.y + 5.0;

        let candidates = scroll_candidates_at_cursor(
            &layout,
            &styles,
            &HashMap::new(),
            0.0,
            cursor_x as f64,
            cursor_y as f64,
        );

        assert_eq!(candidates.len(), 2);

        let inner_candidate = candidates
            .iter()
            .find(|item| item.node_index == inner_id)
            .unwrap();
        let outer_candidate = candidates
            .iter()
            .find(|item| item.node_index == outer_id)
            .unwrap();

        assert!(inner_candidate.depth > outer_candidate.depth);

        let mut offsets = HashMap::from([(
            inner_id,
            ScrollOffset {
                x: inner.max_scroll_x - 10.0,
                y: inner.max_scroll_y - 10.0,
            },
        )]);

        let remainder = consume_nested_scroll_deltas(&mut offsets, candidates, 30.0, 40.0);

        close(remainder.x, 0.0);
        close(remainder.y, 0.0);

        let inner_offset = offsets.get(&inner_id).unwrap();
        close(inner_offset.x, inner.max_scroll_x);
        close(inner_offset.y, inner.max_scroll_y);

        let outer_offset = offsets.get(&outer_id).unwrap();
        close(outer_offset.x, 20.0);
        close(outer_offset.y, 30.0);

        let outer_only = scroll_candidates_at_cursor(
            &layout,
            &styles,
            &HashMap::new(),
            0.0,
            (outer.scrollport.x + 150.0) as f64,
            (outer.scrollport.y + 90.0) as f64,
        );

        assert_eq!(outer_only.len(), 1);
        assert_eq!(outer_only[0].node_index, outer_id);
    }
}

#[cfg(test)]
mod toolbar_tests {
    use super::*;

    #[test]
    fn address_normalization_adds_https_to_bare_domains() {
        assert_eq!(
            normalize_address("example.com").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_address("  example.com/path  ").unwrap(),
            "https://example.com/path"
        );
    }

    #[test]
    fn address_normalization_preserves_explicit_http_schemes() {
        assert_eq!(
            normalize_address("http://example.com").unwrap(),
            "http://example.com"
        );
        assert_eq!(
            normalize_address("https://example.com/path?q=1").unwrap(),
            "https://example.com/path?q=1"
        );
    }

    #[test]
    fn address_normalization_rejects_empty_and_whitespace_queries() {
        assert!(normalize_address("").is_err());
        assert!(normalize_address("   ").is_err());
        assert!(normalize_address("two words").is_err());
    }

    #[test]
    fn address_cursor_helpers_preserve_utf8_character_boundaries() {
        let address = "aé🙂";

        assert_eq!(previous_char_boundary(address, address.len()), 3);
        assert_eq!(previous_char_boundary(address, 3), 1);
        assert_eq!(previous_char_boundary(address, 1), 0);

        assert_eq!(next_char_boundary(address, 0), 1);
        assert_eq!(next_char_boundary(address, 1), 3);
        assert_eq!(next_char_boundary(address, 3), address.len());
        assert_eq!(next_char_boundary(address, address.len()), address.len());
    }

    #[test]
    fn toolbar_controls_have_separate_click_regions() {
        let geometry = toolbar_geometry(1024);

        assert!(geometry.back.x + geometry.back.width <= geometry.forward.x);
        assert!(geometry.forward.x + geometry.forward.width <= geometry.reload.x);
        assert!(geometry.reload.x + geometry.reload.width <= geometry.address.x);
        assert!(geometry.address.x + geometry.address.width <= geometry.go.x);

        assert!(
            geometry
                .back
                .contains(geometry.back.x as f64 + 1.0, geometry.back.y as f64 + 1.0,)
        );
        assert!(!geometry.back.contains(
            geometry.forward.x as f64 + 1.0,
            geometry.forward.y as f64 + 1.0,
        ));
    }
}

#[cfg(test)]
mod audio_fade_tests {
    use super::fade_out_audio;

    #[test]
    fn final_audio_packet_fades_smoothly_to_silence() {
        const CHANNELS: usize = 2;
        const TOTAL_FRAMES: usize = 4_410;
        const FADE_FRAMES: usize = 3_528;

        let mut samples = vec![0.5_f32; TOTAL_FRAMES * CHANNELS];

        fade_out_audio(&mut samples, 44_100, CHANNELS);

        let fade_start = TOTAL_FRAMES - FADE_FRAMES;

        assert_eq!(samples[0], 0.5);
        assert_eq!(samples[(fade_start - 1) * CHANNELS], 0.5);
        assert!(samples[fade_start * CHANNELS] < samples[(fade_start - 1) * CHANNELS]);
        assert!(
            samples[(fade_start + FADE_FRAMES / 2) * CHANNELS]
                > samples[(TOTAL_FRAMES - 100) * CHANNELS]
        );
        assert!(samples[(TOTAL_FRAMES - 100) * CHANNELS] > 0.0);
        assert_eq!(samples[samples.len() - 2], 0.0);
        assert_eq!(samples[samples.len() - 1], 0.0);
    }
}

#[cfg(test)]
mod audio_underrun_tests {
    use super::*;

    #[test]
    fn ring_buffer_preserves_samples_across_wraparound() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(4);

        producer
            .push_entire_slice(&[1.0, 2.0, 3.0, 4.0])
            .expect("initial write should fit");

        assert_eq!(consumer.pop(), Ok(1.0));
        assert_eq!(consumer.pop(), Ok(2.0));

        producer
            .push_entire_slice(&[5.0, 6.0])
            .expect("wrapped write should fit");

        assert_eq!(consumer.pop(), Ok(3.0));
        assert_eq!(consumer.pop(), Ok(4.0));
        assert_eq!(consumer.pop(), Ok(5.0));
        assert_eq!(consumer.pop(), Ok(6.0));
    }

    #[test]
    fn audio_playback_clock_tracks_output_frames() {
        let stats = AudioUnderrunStats::default();
        let clock = AudioPlaybackClock::new(Arc::clone(&stats.output_frames), 44_100);

        assert_eq!(clock.media_time_seconds(), 0.0);
        stats.record_output_callback(8_820, 2);

        assert!((clock.media_time_seconds() - 0.1).abs() < 0.000_001);
    }

    #[test]
    fn empty_ring_counts_silent_output_frames() {
        let (_producer, mut consumer) = RingBuffer::<f32>::new(8);
        let stats = AudioUnderrunStats::default();
        let mut output = [1.0_f32; 8];

        fill_audio_output(&mut output, &mut consumer, &stats, 2);

        assert!(output.iter().all(|sample| *sample == 0.0));
        assert_eq!(stats.snapshot(), (4, 1));
    }

    #[test]
    fn audio_output_recovers_when_samples_arrive_after_underrun() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
        let stats = AudioUnderrunStats::default();

        producer
            .push_entire_slice(&[0.25; 4])
            .expect("initial audio should fit");

        let mut first_output = [0.0_f32; 4];
        fill_audio_output(&mut first_output, &mut consumer, &stats, 2);

        assert_eq!(first_output, [0.25; 4]);
        assert_eq!(stats.snapshot(), (0, 0));

        let mut starved_output = [1.0_f32; 4];
        fill_audio_output(&mut starved_output, &mut consumer, &stats, 2);

        assert_eq!(starved_output, [0.0; 4]);
        assert_eq!(stats.snapshot(), (2, 1));

        producer
            .push_entire_slice(&[-0.5; 4])
            .expect("recovered audio should fit");

        let mut recovered_output = [0.0_f32; 4];
        fill_audio_output(&mut recovered_output, &mut consumer, &stats, 2);

        assert_eq!(recovered_output, [-0.5; 4]);
        assert_eq!(stats.snapshot(), (2, 1));
    }

    #[test]
    fn callback_stats_track_total_and_maximum_buffer_sizes() {
        let stats = AudioUnderrunStats::default();

        stats.record_output_callback(8, 2);
        stats.record_output_callback(12, 2);

        assert_eq!(stats.callback_snapshot(), (2, 10, 6));
    }

    #[test]
    fn abandoned_audio_producer_does_not_count_as_underrun() {
        let (producer, mut consumer) = RingBuffer::<f32>::new(8);
        drop(producer);

        let stats = AudioUnderrunStats::default();
        let mut output = [1.0_f32; 4];

        fill_audio_output(&mut output, &mut consumer, &stats, 2);

        assert!(output.iter().all(|sample| *sample == 0.0));
        assert_eq!(stats.snapshot(), (0, 0));
    }
}

#[cfg(test)]
mod audio_quality_tests {
    use super::*;

    const OUTPUT_RATE: u32 = 44_100;
    const OUTPUT_CHANNELS: usize = 2;

    const FIXTURE: &[u8] = include_bytes!("../../katz-media/tests/fixtures/tiny-vp9-opus.webm");

    fn rms(samples: &[f32]) -> f64 {
        let energy: f64 = samples
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum();

        (energy / samples.len() as f64).sqrt()
    }

    fn decode_fixture() -> (Vec<f32>, Vec<usize>) {
        let mut decoder = WebmOpusDecoder::from_bytes(FIXTURE).expect("audio fixture should open");

        let mut output = Vec::new();
        let mut boundaries = Vec::new();
        let mut pending: Option<Vec<f32>> = None;

        while let Some(frame) = decoder.next_frame().expect("Opus should decode") {
            assert_eq!(frame.sample_rate, 48_000);
            assert_eq!(frame.channels, 1);

            let samples = convert_audio_frame(frame, OUTPUT_RATE, OUTPUT_CHANNELS)
                .expect("audio conversion should succeed");

            if let Some(previous) = pending.replace(samples) {
                output.extend(previous);
                boundaries.push(output.len() / OUTPUT_CHANNELS);
            }
        }

        if let Some(mut final_packet) = pending {
            boundaries.push(output.len() / OUTPUT_CHANNELS);
            fade_out_audio(&mut final_packet, OUTPUT_RATE, OUTPUT_CHANNELS);
            output.extend(final_packet);
        }

        (output, boundaries)
    }

    #[test]
    fn decoded_audio_has_correct_duration_and_stereo_output() {
        let (samples, _) = decode_fixture();

        assert_eq!(samples.len() % OUTPUT_CHANNELS, 0);

        let frames = samples.len() / OUTPUT_CHANNELS;
        let duration = frames as f64 / f64::from(OUTPUT_RATE);

        assert!(
            (1.35..=1.55).contains(&duration),
            "unexpected audio duration: {duration:.4}s"
        );

        for pair in samples.chunks_exact(2) {
            assert_eq!(pair[0], pair[1], "mono-to-stereo channels should match");
        }
    }

    #[test]
    fn decoded_audio_is_finite_and_not_clipped() {
        let (samples, _) = decode_fixture();

        assert!(!samples.is_empty());

        for sample in &samples {
            assert!(sample.is_finite(), "audio contains a non-finite sample");
            assert!(sample.abs() <= 1.0, "audio sample clipped: {sample}");
        }

        let stable =
            &samples[OUTPUT_RATE as usize / 5 * 2..samples.len() - OUTPUT_RATE as usize / 10 * 2];

        let level = rms(stable);

        assert!(
            (0.02..0.20).contains(&level),
            "unexpected tone RMS level: {level:.5}"
        );
    }

    #[test]
    fn decoded_tone_frequency_is_close_to_440_hz() {
        let (samples, _) = decode_fixture();

        let mono: Vec<f32> = samples
            .chunks_exact(OUTPUT_CHANNELS)
            .map(|frame| frame[0])
            .collect();

        let start = OUTPUT_RATE as usize / 10;
        let end = mono.len() - OUTPUT_RATE as usize / 10;
        let stable = &mono[start..end];

        let positive_crossings = stable
            .windows(2)
            .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
            .count();

        let duration = (stable.len() - 1) as f64 / f64::from(OUTPUT_RATE);
        let frequency = positive_crossings as f64 / duration;

        assert!(
            (435.0..=445.0).contains(&frequency),
            "expected approximately 440 Hz, measured {frequency:.2} Hz"
        );
    }

    #[test]
    fn decoded_audio_has_no_large_packet_boundary_discontinuities() {
        let (samples, boundaries) = decode_fixture();

        assert!(boundaries.len() > 10, "expected multiple audio packets");

        let mut maximum_boundary_jump = 0.0_f32;
        let mut maximum_internal_jump = 0.0_f32;

        let frames = samples.len() / OUTPUT_CHANNELS;
        let boundary_set: std::collections::HashSet<usize> = boundaries.into_iter().collect();

        for frame in 1..frames {
            let jump =
                (samples[frame * OUTPUT_CHANNELS] - samples[(frame - 1) * OUTPUT_CHANNELS]).abs();

            if boundary_set.contains(&frame) {
                maximum_boundary_jump = maximum_boundary_jump.max(jump);
            } else {
                maximum_internal_jump = maximum_internal_jump.max(jump);
            }
        }

        assert!(
            maximum_boundary_jump <= 0.05,
            "large packet-edge discontinuity: {maximum_boundary_jump:.5}"
        );

        assert!(
            maximum_boundary_jump <= maximum_internal_jump * 4.0 + 0.005,
            "packet joins are much rougher than normal samples: \
             boundary={maximum_boundary_jump:.5}, \
             internal={maximum_internal_jump:.5}"
        );
    }

    #[test]
    fn final_audio_fades_smoothly_to_silence() {
        let (samples, _) = decode_fixture();

        let mono: Vec<f32> = samples
            .chunks_exact(OUTPUT_CHANNELS)
            .map(|frame| frame[0])
            .collect();

        let fade_frames = OUTPUT_RATE as usize / 200;
        let before_window = OUTPUT_RATE as usize / 50; // 20 ms
        let tail_window = OUTPUT_RATE as usize / 1_000; // 1 ms
        let fade_start = mono.len() - fade_frames;

        assert!(fade_start >= before_window);

        let before_start = fade_start - before_window;
        let tail_start = mono.len() - tail_window;

        let before = rms(&mono[before_start..fade_start]);
        let tail = rms(&mono[tail_start..]);

        eprintln!("Audio fade RMS: before={before:.6}, tail={tail:.6}");

        assert!(before > 0.01, "audio should be audible before its fade");
        assert!(
            tail < before * 0.35,
            "final audio did not fade enough: before={before:.5}, tail={tail:.5}"
        );

        assert_eq!(mono.last().copied(), Some(0.0));
    }

    #[test]
    fn fade_out_reaches_exact_silence() {
        let mut samples = vec![0.5_f32; 4_410 * OUTPUT_CHANNELS];

        fade_out_audio(&mut samples, OUTPUT_RATE, OUTPUT_CHANNELS);

        assert_eq!(samples[0], 0.5);
        assert!(samples[samples.len() - 2] >= 0.0);
        assert_eq!(samples[samples.len() - 2], 0.0);
        assert_eq!(samples[samples.len() - 1], 0.0);
    }
}
