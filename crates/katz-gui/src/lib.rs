mod address_bar;
mod async_completions;
mod audio_backend;
mod host_input;
mod host_scroll;
mod html_video_controls;
mod isolated_html_video_audio;
mod isolated_renderer_state;
mod keyboard_input;
mod media_completions;
mod navigation;
mod page_input;
mod pointer_input;
mod renderer_compositor;
mod renderer_control;
pub mod renderer_host;
mod renderer_presentation;
mod scrolling;
mod tabs;
mod toolbar;
mod video_playback;
mod window_rendering;
use audio_backend::LocalAudioPlayback;
#[cfg(test)]
use audio_backend::{
    AudioPlaybackClock, AudioUnderrunStats, convert_audio_frame, decode_audio_file, fade_out_audio,
    fill_audio_output, trim_audio_frame_to_start,
};
use host_input::*;
use host_scroll::*;
#[cfg(test)]
use html_video_controls::{format_video_time, video_timeline_position_seconds};
use isolated_html_video_audio::IsolatedHtmlVideoAudio;
use isolated_renderer_state::IsolatedRendererState;
use tabs::{BrowserTab, TabCloseResult, TabCollection, TabId};
use toolbar::*;
use video_playback::*;

#[cfg(test)]
use katz_media::VideoFrame;
use std::io;
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::mpsc::sync_channel;
use std::sync::mpsc::{Receiver, TryRecvError};
#[cfg(test)]
use std::thread;

#[cfg(test)]
use rtrb::RingBuffer;

use fontdue::{Font as UiFont, FontSettings};

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    fs,
    rc::Rc,
    time::{Duration, Instant},
};

use crate::renderer_host::{RendererHtmlVideoMediaBudget, RendererProcessHost};
use katz_browser::{KatzBrowserSession, KeyboardEventData};
use katz_css::{ComputedStyles, MediaContext, MediaType};
use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};
use katz_ipc::{BrowserInputModifiers, HtmlVideoPlaybackCommand, IpcMessageKind};
use katz_layout::{LayoutOptions, LayoutTree, Rect};
#[cfg(test)]
use katz_media::{AudioFrame, WebmOpusDecoder};

use katz_render::{Renderer, ScrollOffset};
use softbuffer::{Context, Surface};
use url::Url;
#[cfg(test)]
use winit::keyboard::NamedKey;
use winit::{
    application::ApplicationHandler,
    event::{ElementState, Ime, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    keyboard::{Key, ModifiersState},
    window::{Window, WindowId},
};
#[cfg(test)]
use winit::{event::MouseButton, keyboard::PhysicalKey};

type WindowRef = Rc<Window>;
type WindowSurface = Surface<OwnedDisplayHandle, WindowRef>;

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

/// Collect connected HTML <video src> elements in document order.
///
/// The resource loader resolves relative URLs against the document base URL.
fn document_video_sources(session: &KatzBrowserSession) -> VecDeque<(usize, String)> {
    let mut sources = VecDeque::new();

    let Some(runtime) = session.runtime() else {
        return sources;
    };

    let document = runtime.document();
    let mut pending = vec![document.root()];

    while let Some(node_id) = pending.pop() {
        let Some(node) = document.get(node_id) else {
            continue;
        };

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html
                && element.tag_name.eq_ignore_ascii_case("video")
            {
                if let Some(src) = element_attribute(&document, node_id, "src") {
                    if !src.trim().is_empty() {
                        sources.push_back((node_id.index(), src));
                    }
                }
            }
        }

        // Reverse the children so traversal preserves document order.
        pending.extend(node.children().iter().rev().copied());
    }

    sources
}

mod renderer_input;
pub use renderer_input::RendererInputDispatcher;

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
    // Native-window resources are shared by every tab in this window.
    context: Context<OwnedDisplayHandle>,
    window: Option<WindowRef>,
    surface: Option<WindowSurface>,
    ui_font: UiFont,
    renderer_font_bytes: Vec<u8>,

    // Keep the active tab as a direct field so Rust can safely split borrows
    // of its independent page-state fields. The collection stores inactive tabs.
    active_tab: BrowserTab,
    tabs: TabCollection<BrowserTab>,

    // These track the native window's current input-device state.
    cursor_position: Option<(f64, f64)>,
    mouse_buttons: u16,
    modifiers: ModifiersState,
    should_close_window: bool,
    servicing_background_tab: bool,
}

impl KatzGui {
    fn new(
        context: Context<OwnedDisplayHandle>,
        address: &str,
        video_path: Option<&Path>,
        media_url: Option<&str>,
        isolated_renderer: bool,
    ) -> Result<Self, Box<dyn Error>> {
        if isolated_renderer && media_url.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Remote media and HTML video playback are not yet available in isolated-renderer mode.",
            )
            .into());
        }
        let mut session = KatzBrowserSession::new()?;
        let isolated_html_video_media_budget = RendererHtmlVideoMediaBudget::default();
        let (final_url, renderer_process) = if isolated_renderer {
            let normalized = normalize_address(address)
                .map_err(|detail| io::Error::new(io::ErrorKind::InvalidInput, detail))?;
            let requested_url = Url::parse(&normalized)?;
            let host = RendererProcessHost::launch_with_html_video_media_budget(
                &requested_url,
                isolated_html_video_media_budget.clone(),
            )?;
            let final_url = host.final_url().as_str().to_owned();
            (final_url, Some(host))
        } else {
            let navigation = session.navigate(address)?;
            (navigation.final_url.clone(), None)
        };

        eprintln!("Loaded {final_url}");

        if let Some(media_url) = media_url {
            let request_id = session
                .request_media_resource(media_url)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

            eprintln!("Scheduled remote media request {request_id}: {media_url}");
        }

        let queued_html_video_sources = if renderer_process.is_some() {
            VecDeque::new()
        } else {
            document_video_sources(&session)
        };

        let font_bytes = load_system_font()?;
        let ui_font = UiFont::from_bytes(font_bytes.clone(), FontSettings::default())
            .map_err(|error| io::Error::other(format!("Could not load toolbar font: {error:?}")))?;
        let renderer = Renderer::from_font_bytes(font_bytes.clone())?;
        let page_title = if renderer_process.is_some() {
            final_url.clone()
        } else {
            document_page_title(&session).unwrap_or_else(|| final_url.clone())
        };
        let mut video = video_path.map(LocalVideoPlayback::spawn).transpose()?;
        let audio = video_path
            .map(LocalAudioPlayback::spawn)
            .transpose()?
            .flatten();

        if let (Some(video), Some(audio)) = (video.as_mut(), audio.as_ref()) {
            video.audio_clock = Some(audio.clock.clone());
        }

        let initial_tab = BrowserTab {
            session,
            renderer,
            is_new_tab: false,
            renderer_state: IsolatedRendererState::new(isolated_renderer, renderer_process),
            isolated_video_audio: IsolatedHtmlVideoAudio::new(isolated_html_video_media_budget),
            video,
            _audio: audio,
            pending_remote_audio: None,
            html_video_players: HashMap::new(),
            pending_html_video_requests: HashMap::new(),
            queued_html_video_sources,
            toolbar: BrowserToolbar::new(final_url.clone(), page_title.clone()),
            input_dispatcher: RendererInputDispatcher::default(),
            history: vec![final_url.clone()],
            history_index: 0,
            layout: None,
            styles: None,
            dragging_scrollbar: None,
            dragging_video_timeline: None,
            touch_video_play_button: None,
            touch_input: TouchInputState::default(),
            renderer_touch_drag_active: false,
            title: format!("Katz Browser — {page_title}"),
        };

        let mut gui = Self {
            context,
            window: None,
            surface: None,
            ui_font,
            renderer_font_bytes: font_bytes,
            active_tab: initial_tab,
            tabs: TabCollection::new(),
            cursor_position: None,
            mouse_buttons: 0,
            modifiers: ModifiersState::empty(),
            should_close_window: false,
            servicing_background_tab: false,
        };

        gui.start_next_html_video_request();
        Ok(gui)
    }

    fn tab_strip_items(&self) -> Vec<(String, bool)> {
        let active_id = self.tabs.active_id();

        self.tabs
            .tab_ids()
            .iter()
            .map(|id| {
                let active = Some(*id) == active_id;
                let title = if active {
                    self.active_tab.toolbar.page_title.clone()
                } else {
                    self.tabs
                        .inactive_value(*id)
                        .map(|tab| tab.toolbar.page_title.clone())
                        .unwrap_or_default()
                };

                let title = if title.trim().is_empty() {
                    "New tab".to_owned()
                } else {
                    title
                };

                (title, active)
            })
            .collect()
    }

    fn reset_active_tab_pointer_state(&mut self) {
        if let Some((node_index, was_paused)) = self.active_tab.touch_video_play_button.take() {
            if let Some(playback) = self.active_tab.html_video_players.get_mut(&node_index) {
                playback.restore_paused_state(was_paused, Instant::now());
            }
        }

        self.active_tab.input_dispatcher.cancel_mouse_press();
        self.active_tab.dragging_scrollbar = None;
        self.active_tab.dragging_video_timeline = None;
        self.active_tab.touch_input.reset();
        self.active_tab.renderer_touch_drag_active = false;
        self.mouse_buttons = 0;
        self.cursor_position = None;
    }

    fn activate_tab(&mut self, id: TabId) -> bool {
        if self.tabs.active_id() == Some(id) {
            return true;
        }

        self.reset_active_tab_pointer_state();

        if !self.tabs.activate(id, &mut self.active_tab) {
            return false;
        }

        if let Some(window) = self.window.as_ref() {
            window.set_title(&self.active_tab.title);
            window.set_ime_allowed(self.active_tab.toolbar.address_focused);
        }

        self.relayout();
        self.queue_renderer_viewport_resize(Duration::ZERO);
        self.flush_pending_renderer_viewport();
        self.request_redraw();
        true
    }

    fn create_new_tab(&mut self) {
        self.reset_active_tab_pointer_state();

        let isolated = self.active_tab.renderer_state.is_enabled();
        let tab = match BrowserTab::new_blank(&self.renderer_font_bytes, isolated) {
            Ok(tab) => tab,
            Err(error) => {
                eprintln!("Could not create a new tab: {error}");
                return;
            }
        };

        let id = match self.tabs.insert_active(tab, &mut self.active_tab) {
            Ok(id) => id,
            Err(error) => {
                eprintln!("Could not add the new tab: {error:?}");
                return;
            }
        };

        eprintln!("Created tab {}", id.get());

        if let Some(window) = self.window.as_ref() {
            window.set_title(&self.active_tab.title);
            window.set_ime_allowed(true);
        }

        self.relayout();
        self.focus_address();
        self.request_redraw();
    }

    fn activate_tab_at_index(&mut self, index: usize) -> bool {
        let Some(id) = self.tabs.tab_ids().get(index).copied() else {
            return false;
        };
        self.activate_tab(id)
    }

    fn cycle_tabs(&mut self, backwards: bool) {
        let count = self.tabs.len();
        if count < 2 {
            return;
        }

        let current = self.tabs.active_index().unwrap_or(0);
        let next = if backwards {
            (current + count - 1) % count
        } else {
            (current + 1) % count
        };

        self.activate_tab_at_index(next);
    }

    fn close_active_tab(&mut self) {
        let Some(id) = self.tabs.active_id() else {
            self.should_close_window = true;
            return;
        };

        self.reset_active_tab_pointer_state();

        match self.tabs.close(id, &mut self.active_tab) {
            TabCloseResult::Closed(closed_tab) => {
                // Dropping the tab also shuts down its renderer and media workers.
                drop(closed_tab);

                if let Some(window) = self.window.as_ref() {
                    window.set_title(&self.active_tab.title);
                    window.set_ime_allowed(self.active_tab.toolbar.address_focused);
                }

                self.relayout();
                self.queue_renderer_viewport_resize(Duration::ZERO);
                self.flush_pending_renderer_viewport();
                self.request_redraw();
            }
            TabCloseResult::LastTab => {
                self.should_close_window = true;
            }
            TabCloseResult::NotFound => {
                eprintln!("Could not close the active tab: tab identity was not found");
            }
        }
    }

    fn service_background_tabs(&mut self) {
        let Some(active_id) = self.tabs.active_id() else {
            return;
        };

        let tab_ids = self.tabs.tab_ids().to_vec();
        let mouse_buttons = self.mouse_buttons;
        let mut tab_strip_changed = false;
        self.servicing_background_tab = true;

        for id in tab_ids {
            if id == active_id || !self.tabs.activate(id, &mut self.active_tab) {
                continue;
            }

            let previous_page_title = self.active_tab.toolbar.page_title.clone();
            self.queue_renderer_viewport_resize(Duration::ZERO);
            let renderer_frame_changed = self.poll_isolated_renderer();
            self.flush_pending_renderer_viewport();
            let completion_effects = self.process_async_completions();
            let (video_changed, _now) = self.poll_video_playback();
            self.apply_page_updates(completion_effects, video_changed, renderer_frame_changed);
            tab_strip_changed |= self.active_tab.toolbar.page_title != previous_page_title;
        }

        let restored = self.tabs.activate(active_id, &mut self.active_tab);
        self.servicing_background_tab = false;
        self.mouse_buttons = mouse_buttons;

        debug_assert!(restored, "background servicing lost the active tab");

        if tab_strip_changed {
            self.request_redraw();
        }
    }

    fn relayout(&mut self) {
        // New tabs have no document to lay out yet.
        if self.active_tab.is_new_tab || self.active_tab.renderer_state.is_enabled() {
            self.active_tab.layout = None;
            self.active_tab.styles = None;
            return;
        }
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

        match self
            .active_tab
            .session
            .layout_for_media_with_styles(options, media)
        {
            Ok(styled) => {
                self.active_tab.layout = Some(styled.layout);
                self.active_tab.styles = Some(styled.styles);
                self.clamp_scroll();
                self.clamp_nested_scroll();
            }
            Err(error) => {
                eprintln!("Could not lay out the page: {error}");
            }
        }
    }

    fn request_redraw(&self) {
        if self.servicing_background_tab {
            return;
        }
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

impl ApplicationHandler<()> for KatzGui {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes().with_title(self.active_tab.title.clone());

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

        // The process starts before the native window exists. Send its actual
        // page viewport as soon as Winit provides the window dimensions.
        self.queue_renderer_viewport_resize(Duration::ZERO);
        self.flush_pending_renderer_viewport();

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
                self.queue_renderer_viewport_resize(Duration::from_millis(60));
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

                if let Some((node_index, _)) = self.active_tab.dragging_video_timeline {
                    self.update_html_video_timeline_preview(node_index, x);
                    self.request_redraw();
                }

                self.update_scrollbar_drag(x, y - TOOLBAR_HEIGHT as f64);

                // Page DOM pointer movement is renderer-dispatched.
                if self.active_tab.dragging_scrollbar.is_none()
                    && self.active_tab.dragging_video_timeline.is_none()
                {
                    if self.active_tab.renderer_state.is_enabled() {
                        if y >= TOOLBAR_HEIGHT as f64 {
                            let client_y = y - TOOLBAR_HEIGHT as f64;
                            let buttons = self.mouse_buttons;
                            let modifiers = self.renderer_input_modifiers();

                            self.send_renderer_input(move |document_context_id| {
                                IpcMessageKind::BrowserPointerMove {
                                    document_context_id,
                                    client_x: x,
                                    client_y,
                                    buttons,
                                    modifiers,
                                }
                            });
                        }
                    } else if let Some((layout, styles)) = self
                        .active_tab
                        .layout
                        .as_ref()
                        .zip(self.active_tab.styles.as_ref())
                    {
                        let mouse = mouse_event_data(
                            x,
                            y - TOOLBAR_HEIGHT as f64,
                            -1,
                            self.mouse_buttons,
                            self.modifiers,
                        );

                        if let Err(error) = self.active_tab.input_dispatcher.pointer_move(
                            &mut self.active_tab.session,
                            styles,
                            layout,
                            mouse,
                        ) {
                            eprintln!("Could not dispatch page pointer movement: {error}");
                        }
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
                            (ElementState::Pressed, _) | (ElementState::Released, _) => {
                                if y >= TOOLBAR_HEIGHT as f64 {
                                    if self.active_tab.renderer_state.is_enabled() {
                                        self.send_renderer_input(|document_context_id| {
                                            IpcMessageKind::BrowserMouseButton {
                                                document_context_id,
                                                client_x: mouse.client_x,
                                                client_y: mouse.client_y,
                                                button: mouse.button,
                                                buttons: mouse.buttons,
                                                pressed,
                                                modifiers: BrowserInputModifiers {
                                                    shift_key: mouse.shift_key,
                                                    ctrl_key: mouse.ctrl_key,
                                                    alt_key: mouse.alt_key,
                                                    meta_key: mouse.meta_key,
                                                },
                                            }
                                        });
                                    } else if let Some((layout, styles)) = self
                                        .active_tab
                                        .layout
                                        .as_ref()
                                        .zip(self.active_tab.styles.as_ref())
                                    {
                                        let pressed = state == ElementState::Pressed;
                                        if let Err(error) =
                                            self.active_tab.input_dispatcher.mouse_button(
                                                &mut self.active_tab.session,
                                                styles,
                                                layout,
                                                pressed,
                                                mouse,
                                            )
                                        {
                                            eprintln!(
                                                "Could not dispatch non-primary page mouse event: {error}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    } else if !pressed && dom_button == 0 {
                        self.active_tab.dragging_scrollbar = None;
                        self.active_tab.dragging_video_timeline = None;
                        self.active_tab.input_dispatcher.mouse_down_target = None;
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
                        if !self.handle_browser_shortcut(
                            &event.logical_key,
                            self.modifiers,
                            event.repeat,
                        ) {
                            if self.active_tab.toolbar.address_focused {
                                self.handle_address_key(
                                    &event.logical_key,
                                    event.text.as_deref(),
                                    self.modifiers,
                                );
                            } else {
                                self.handle_key(
                                    &event.logical_key,
                                    keyboard,
                                    self.modifiers.shift_key(),
                                    event.text.as_deref(),
                                );
                            }
                        }
                    }
                    ElementState::Released => {
                        if !self.active_tab.toolbar.address_focused
                            && !self.is_browser_shortcut(&event.logical_key, self.modifiers)
                        {
                            self.handle_key_release(&event.logical_key, keyboard);
                        }
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if self.active_tab.toolbar.address_focused {
                    self.insert_address_text(&text);
                } else {
                    self.insert_page_input_text(&text);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.should_close_window {
            event_loop.exit();
            return;
        }

        let renderer_frame_changed = self.poll_isolated_renderer();

        self.flush_pending_renderer_viewport();

        let completion_effects = self.process_async_completions();

        let (video_changed, now) = self.poll_video_playback();

        self.apply_page_updates(completion_effects, video_changed, renderer_frame_changed);
        self.service_background_tabs();

        let next_wake = self.next_wake_deadline(now);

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
    isolated_renderer: bool,
) -> Result<(), Box<dyn Error>> {
    if video_path.is_some() && media_url.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose either --video or --video-url, not both.",
        )
        .into());
    }

    let context = Context::new(event_loop.owned_display_handle())?;
    let mut app = KatzGui::new(context, address, video_path, media_url, isolated_renderer)?;

    event_loop.run_app(&mut app)?;
    Ok(())
}

/// Starts Katz Browser using the native desktop event loop.
pub fn run_desktop(address: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, None, false)
}

/// Starts Katz Browser with its page runtime in an isolated renderer process.
pub fn run_desktop_isolated(address: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, None, true)
}

/// Starts the desktop browser with a local WebM video test overlay.
pub fn run_desktop_with_video(address: &str, video_path: &Path) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, Some(video_path), None, false)
}

/// Starts the desktop browser with a local WebM overlay and an isolated page renderer.
pub fn run_desktop_isolated_with_video(
    address: &str,
    video_path: &Path,
) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, Some(video_path), None, true)
}

/// Starts desktop playback of a bounded WebM resource fetched over HTTP(S).
///
/// This initial remote playback path supports VP9 video without audio.
pub fn run_desktop_with_video_url(address: &str, media_url: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, Some(media_url), false)
}

/// Starts Katz Browser from an iOS application entry point.
#[cfg(target_os = "ios")]
pub fn run_ios(address: &str) -> Result<(), Box<dyn Error>> {
    run_with_event_loop(EventLoop::new()?, address, None, None, false)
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

    run_with_event_loop(builder.build()?, address, None, None, false)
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

    #[test]
    fn audio_seek_trims_first_overlapping_opus_packet() {
        let mut frame = AudioFrame {
            sample_rate: 10,
            channels: 1,
            timestamp_seconds: Some(1.0),
            samples: (0..10).map(|value| value as f32).collect(),
        };

        assert!(trim_audio_frame_to_start(&mut frame, 1.35));
        assert_eq!(frame.samples, vec![4.0, 5.0, 6.0, 7.0, 8.0, 9.0]);
        assert!((frame.timestamp_seconds.unwrap() - 1.4).abs() < 1e-9);
    }

    #[test]
    fn audio_seek_skips_packets_that_end_before_target() {
        let mut frame = AudioFrame {
            sample_rate: 10,
            channels: 1,
            timestamp_seconds: Some(1.0),
            samples: (0..10).map(|value| value as f32).collect(),
        };

        assert!(!trim_audio_frame_to_start(&mut frame, 2.0));
        assert_eq!(frame.samples.len(), 10);
    }

    #[test]
    fn audio_clock_preserves_nonzero_media_start_timestamp() {
        let output_frames = Arc::new(AtomicU64::new(24_000));
        let clock = AudioPlaybackClock::with_media_start(Arc::clone(&output_frames), 48_000, 3.25);

        assert!((clock.media_time_seconds() - 3.75).abs() < 1e-9);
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
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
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
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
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

    #[test]
    fn tab_strip_tabs_and_add_button_have_separate_regions() {
        let geometry = tab_strip_geometry(1024, 4);

        assert_eq!(geometry.tabs.len(), 4);
        for (index, rect) in geometry.tabs.iter().enumerate() {
            assert!(rect.width > 0);
            assert_eq!(rect.y, 52);
            assert_eq!(rect.height, 24);
            assert!(rect.x + rect.width <= 1024);

            if let Some(next) = geometry.tabs.get(index + 1) {
                assert!(rect.x + rect.width <= next.x);
            }
        }

        let last = geometry.tabs.last().unwrap();
        assert!(last.x + last.width <= geometry.add.x);
        assert!(geometry.add.width > 0);
        assert!(geometry.add.x + geometry.add.width <= 1024);

        assert!(
            geometry
                .add
                .contains(geometry.add.x as f64 + 1.0, geometry.add.y as f64 + 1.0,)
        );
        assert!(
            !geometry
                .add
                .contains(last.x as f64 + 1.0, last.y as f64 + 1.0,)
        );
    }

    #[test]
    fn tab_strip_geometry_stays_inside_narrow_windows() {
        for width in [20, 100, 320, 640] {
            let geometry = tab_strip_geometry(width, 3);

            assert_eq!(geometry.tabs.len(), 3);
            for rect in &geometry.tabs {
                assert!(rect.x.saturating_add(rect.width) <= width);
            }

            assert!(geometry.add.x.saturating_add(geometry.add.width) <= width);
        }
    }

    #[test]
    fn empty_tab_strip_still_exposes_add_button() {
        let geometry = tab_strip_geometry(800, 0);

        assert!(geometry.tabs.is_empty());
        assert_eq!(geometry.add.width, 28);
        assert!(
            geometry
                .add
                .contains(geometry.add.x as f64 + 1.0, geometry.add.y as f64 + 1.0,)
        );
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

    #[test]
    fn audio_ring_is_marked_drained_only_after_buffered_samples_are_consumed() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(8);
        producer.push(0.25).unwrap();
        producer.push(-0.25).unwrap();
        drop(producer);

        let stats = AudioUnderrunStats::default();
        let mut output = [0.0_f32; 2];

        fill_audio_output(&mut output, &mut consumer, &stats, 1);

        assert_eq!(output, [0.25, -0.25]);
        assert!(
            !stats
                .producer_finished
                .load(std::sync::atomic::Ordering::Acquire),
            "drain must not be reported while buffered samples remain"
        );

        let mut trailing_silence = [1.0_f32; 2];
        fill_audio_output(&mut trailing_silence, &mut consumer, &stats, 1);

        assert_eq!(trailing_silence, [0.0, 0.0]);
        assert!(
            stats
                .producer_finished
                .load(std::sync::atomic::Ordering::Acquire),
            "closed and empty ring must report drained"
        );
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

#[cfg(test)]
mod html_video_playback_control_tests {
    use super::*;

    #[test]
    fn pausing_freezes_frames_and_resuming_shifts_the_clock() {
        let (sender, receiver) = sync_channel(1);
        drop(sender);

        let start = Instant::now();
        let mut playback = LocalVideoPlayback {
            receiver,
            current_frame: None,
            next_frame: Some(GuiVideoFrame {
                width: 1,
                height: 1,
                timestamp_seconds: Some(3.0),
                pixels: vec![0],
            }),
            started_at: Some(start),
            paused_at: None,
            media_start_seconds: Some(0.0),
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        };

        let original_deadline = playback.frame_deadline(playback.next_frame.as_ref().unwrap());

        let paused_at = start + Duration::from_secs(1);
        playback.toggle_play_pause(paused_at);

        assert!(playback.is_paused());
        assert!(!playback.frame_is_due(
            playback.next_frame.as_ref().unwrap(),
            paused_at + Duration::from_secs(10)
        ));
        assert!(
            playback
                .next_frame_deadline(paused_at + Duration::from_secs(10))
                .is_none()
        );

        let resumed_at = paused_at + Duration::from_secs(2);
        playback.toggle_play_pause(resumed_at);

        assert!(!playback.is_paused());
        assert_eq!(
            playback.frame_deadline(playback.next_frame.as_ref().unwrap()),
            original_deadline + Duration::from_secs(2)
        );
    }

    #[test]
    fn elapsed_time_uses_the_presented_frame_timestamp() {
        let (sender, receiver) = sync_channel(1);
        drop(sender);

        let playback = LocalVideoPlayback {
            receiver,
            current_frame: Some(GuiVideoFrame {
                width: 1,
                height: 1,
                timestamp_seconds: Some(12.5),
                pixels: vec![0],
            }),
            next_frame: None,
            started_at: Some(Instant::now()),
            paused_at: None,
            media_start_seconds: Some(10.0),
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        };

        assert_eq!(playback.position_seconds(), 2.5);
        assert_eq!(format_video_time(playback.position_seconds()), "0:02");
    }
}

#[cfg(test)]
mod html_video_duration_delivery_tests {
    use super::*;

    #[test]
    fn player_receives_duration_metadata_before_video_frames() {
        let (sender, receiver) = sync_channel(2);

        sender
            .send(VideoWorkerMessage::Duration(Some(5.0)))
            .expect("duration message should be queued");
        drop(sender);

        let mut playback = LocalVideoPlayback {
            receiver,
            current_frame: None,
            next_frame: None,
            started_at: None,
            paused_at: None,
            media_start_seconds: None,
            duration_seconds: None,
            source_bytes: None,
            pending_seek_seconds: None,
            resume_after_seek: false,
            scrub_preview_seconds: None,
            audio_clock: None,
            finished: false,
        };

        playback
            .receive_next_frame()
            .expect("duration metadata should be accepted");

        assert_eq!(playback.duration_seconds, Some(5.0));
        assert!(playback.next_frame.is_none());
    }
}

#[cfg(test)]
mod html_video_seek_tests {
    use super::*;

    #[test]
    fn network_player_can_seek_while_paused() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../katz-media/tests/fixtures/tiny-vp9.webm");
        let bytes = fs::read(fixture).expect("VP9 fixture should be readable");

        let mut playback = LocalVideoPlayback::spawn_shared_bytes(Arc::new(bytes))
            .expect("network video worker should start");

        let initial_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < initial_deadline {
            playback
                .advance(Instant::now())
                .expect("initial decode should succeed");

            if playback.frame().is_some() && playback.duration_seconds.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        assert!(playback.frame().is_some(), "initial frame should arrive");
        let duration = playback
            .duration_seconds
            .expect("container duration should be delivered");
        assert!(duration > 0.0);

        let target = duration * 0.5;
        let now = Instant::now();
        playback.paused_at = Some(now - Duration::from_secs(20));

        playback
            .seek_to_seconds(target, now, false)
            .expect("a new background seek worker should start");

        assert!(playback.is_paused());
        assert_eq!(
            playback.paused_at,
            Some(now),
            "seeking must reset the pause timestamp"
        );
        assert_eq!(playback.position_seconds(), target);

        let seek_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < seek_deadline && playback.pending_seek_seconds.is_some() {
            playback
                .advance(Instant::now())
                .expect("seek decode should succeed");
            thread::sleep(Duration::from_millis(2));
        }

        assert!(
            playback.pending_seek_seconds.is_none(),
            "seek should finish and present a frame"
        );
        assert!(
            playback.frame().is_some(),
            "the sought frame should be visible"
        );
        assert!(playback.is_paused(), "seeking should preserve paused state");

        // Resuming after a long pre-seek pause must anchor the new playback
        // clock at the selected media position, not at the old pause time.
        let resumed_at = Instant::now();
        playback.toggle_play_pause(resumed_at);

        assert!(!playback.is_paused());

        let clock_anchor = playback.started_at.unwrap() + Duration::from_secs_f64(target);

        let clock_drift = if clock_anchor >= resumed_at {
            clock_anchor.duration_since(resumed_at)
        } else {
            resumed_at.duration_since(clock_anchor)
        };

        assert!(
            clock_drift <= Duration::from_millis(5),
            "resumed playback clock drifted by {clock_drift:?}"
        );
    }
}

#[cfg(test)]
mod html_video_timeline_tests {
    use super::*;

    #[test]
    fn timeline_pointer_maps_to_time_and_clamps_at_both_ends() {
        let track = UiRect {
            x: 100,
            y: 20,
            width: 200,
            height: 8,
        };

        assert_eq!(
            video_timeline_position_seconds(track, 100.0, 10.0),
            Some(0.0)
        );
        assert_eq!(
            video_timeline_position_seconds(track, 150.0, 10.0),
            Some(2.5)
        );
        assert_eq!(
            video_timeline_position_seconds(track, 200.0, 10.0),
            Some(5.0)
        );
        assert_eq!(
            video_timeline_position_seconds(track, 300.0, 10.0),
            Some(10.0)
        );
        assert_eq!(
            video_timeline_position_seconds(track, 50.0, 10.0),
            Some(0.0)
        );
        assert_eq!(
            video_timeline_position_seconds(track, 400.0, 10.0),
            Some(10.0)
        );
    }

    #[test]
    fn timeline_rejects_invalid_duration_or_empty_track() {
        let track = UiRect {
            x: 100,
            y: 20,
            width: 0,
            height: 8,
        };

        assert_eq!(video_timeline_position_seconds(track, 100.0, 10.0), None);

        let track = UiRect {
            width: 200,
            ..track
        };

        assert_eq!(video_timeline_position_seconds(track, 100.0, 0.0), None);
        assert_eq!(
            video_timeline_position_seconds(track, 100.0, f64::NAN),
            None
        );
    }
}
