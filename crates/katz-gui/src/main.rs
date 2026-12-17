use std::{
    collections::HashMap,
    error::Error,
    fs, io,
    num::NonZeroU32,
    rc::Rc,
    time::{Duration, Instant},
};

use katz_browser::KatzBrowserSession;
use katz_css::{ComputedStyles, MediaContext, MediaType};
use katz_layout::{LayoutOptions, LayoutTree};
use katz_render::{RenderOptions, Renderer};
use softbuffer::{Context, Surface};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle},
    keyboard::{Key, NamedKey},
    window::{Window, WindowId},
};

type WindowRef = Rc<Window>;
type WindowSurface = Surface<OwnedDisplayHandle, WindowRef>;

struct KatzGui {
    context: Context<OwnedDisplayHandle>,
    window: Option<WindowRef>,
    surface: Option<WindowSurface>,
    session: KatzBrowserSession,
    renderer: Renderer,
    layout: Option<LayoutTree>,
    styles: Option<ComputedStyles>,
    scroll_y: f32,
    scroll_offsets: HashMap<usize, f32>,
    cursor_position: Option<(f64, f64)>,
    title: String,
}

impl KatzGui {
    fn new(context: Context<OwnedDisplayHandle>, address: &str) -> Result<Self, Box<dyn Error>> {
        let mut session = KatzBrowserSession::new()?;
        let navigation = session.navigate(address)?;
        let final_url = navigation.final_url.clone();

        eprintln!("Loaded {final_url}");

        let renderer = Renderer::from_font_bytes(load_system_font()?)?;

        Ok(Self {
            context,
            window: None,
            surface: None,
            session,
            renderer,
            layout: None,
            styles: None,
            scroll_y: 0.0,
            scroll_offsets: HashMap::new(),
            cursor_position: None,
            title: format!("Katz Browser — {final_url}"),
        })
    }

    fn relayout(&mut self) {
        let Some(size) = self.window.as_ref().map(|window| window.inner_size()) else {
            return;
        };

        if size.width == 0 || size.height == 0 {
            return;
        }

        let options =
            LayoutOptions::new(size.width as f32).with_viewport_height(size.height as f32);
        let media = MediaContext {
            media_type: MediaType::Screen,
            viewport_width_px: Some(size.width),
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
        let Some(size) = self.window.as_ref().map(|window| window.inner_size()) else {
            return;
        };

        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };

        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let Some(styles) = self.styles.as_ref() else {
            return;
        };

        let options = RenderOptions::new(size.width, size.height).with_scroll(self.scroll_y);
        let frame = match self.renderer.render_with_styles_and_scroll_offsets(
            layout,
            styles,
            options,
            &self.scroll_offsets,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                eprintln!("Could not render the page: {error}");
                return;
            }
        };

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

        if buffer.len() != frame.pixels().len() {
            eprintln!(
                "Window buffer has {} pixels, renderer produced {}",
                buffer.len(),
                frame.pixels().len()
            );
            return;
        }

        buffer.copy_from_slice(frame.pixels());

        if let Err(error) = buffer.present() {
            eprintln!("Could not present the rendered frame: {error}");
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    fn viewport_height(&self) -> f32 {
        self.window
            .as_ref()
            .map(|window| window.inner_size().height as f32)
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
                .map(|container| (container.node_index, container.max_scroll_y))
                .collect::<HashMap<_, _>>(),
            _ => {
                self.scroll_offsets.clear();
                return;
            }
        };

        self.scroll_offsets.retain(|node_index, offset| {
            let Some(maximum) = limits.get(node_index) else {
                return false;
            };

            if !offset.is_finite() {
                *offset = 0.0;
            } else {
                *offset = offset.clamp(0.0, *maximum);
            }

            true
        });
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

    /// Route wheel input to the deepest scrollable container under the cursor.
    /// If that container is already at the relevant edge, try its ancestors
    /// before falling back to the page scroll position.
    fn scroll_at_cursor(&mut self, amount: f32) {
        if !amount.is_finite() || amount == 0.0 {
            return;
        }

        let Some((cursor_x, cursor_y)) = self.cursor_position else {
            self.scroll_by(amount);
            return;
        };

        if !cursor_x.is_finite() || !cursor_y.is_finite() {
            self.scroll_by(amount);
            return;
        }

        let mut candidates = Vec::new();

        if let (Some(layout), Some(styles)) = (self.layout.as_ref(), self.styles.as_ref()) {
            for container in layout.scroll_containers(styles) {
                if container.max_scroll_y <= 0.0 {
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
                let ancestor_scroll = ancestors
                    .iter()
                    .filter_map(|ancestor| self.scroll_offsets.get(&ancestor.node_id.index()))
                    .filter(|offset| offset.is_finite())
                    .map(|offset| offset.max(0.0))
                    .sum::<f32>();

                // A scroll container moves with its ancestors, but not with
                // its own scroll offset.
                let left = container.scrollport.x;
                let right = container.scrollport.right();
                let top = container.scrollport.y - self.scroll_y - ancestor_scroll;
                let bottom = top + container.scrollport.height;

                let x = cursor_x as f32;
                let y = cursor_y as f32;

                if x < left || x >= right || y < top || y >= bottom {
                    continue;
                }

                candidates.push((
                    ancestors.len(),
                    container.node_index,
                    container.max_scroll_y,
                ));
            }
        }

        // Try the deepest scroll container first.
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));

        for (_, node_index, maximum) in candidates {
            let current = self
                .scroll_offsets
                .get(&node_index)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, maximum);
            let next = (current + amount).clamp(0.0, maximum);

            if (next - current).abs() > 0.001 {
                self.scroll_offsets.insert(node_index, next);
                self.request_redraw();
                return;
            }
        }

        // No eligible container under the pointer could consume the wheel.
        self.scroll_by(amount);
    }

    fn handle_key(&mut self, key: &Key) {
        let page = (self.viewport_height() * 0.8).max(48.0);

        match key {
            Key::Named(NamedKey::PageDown) => self.scroll_by(page),
            Key::Named(NamedKey::PageUp) => self.scroll_by(-page),
            Key::Named(NamedKey::ArrowDown) => self.scroll_by(48.0),
            Key::Named(NamedKey::ArrowUp) => self.scroll_by(-48.0),
            Key::Named(NamedKey::Home) => self.set_scroll(0.0),
            Key::Named(NamedKey::End) => self.set_scroll(self.max_scroll()),
            _ => {}
        }
    }
}

impl ApplicationHandler<()> for KatzGui {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title(self.title.clone())
            .with_inner_size(LogicalSize::new(1024.0, 768.0));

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
                self.cursor_position = Some((position.x, position.y));
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_position = None;
            }
            WindowEvent::MouseWheel { delta, .. } => match delta {
                MouseScrollDelta::LineDelta(_, lines) => {
                    self.scroll_at_cursor(-lines * 48.0);
                }
                MouseScrollDelta::PixelDelta(position) => {
                    self.scroll_at_cursor(-(position.y as f32));
                }
            },
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                self.handle_key(&event.logical_key);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let script_report = self.session.process_async_script_completions();
        let dynamic_report = self.session.take_dynamic_script_report();

        let _font_report = self.session.process_async_font_completions();
        let mut page_changed = false;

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

        event_loop.set_control_flow(ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(50),
        ));
    }
}

fn load_system_font() -> Result<Vec<u8>, io::Error> {
    const FONT_PATHS: &[&str] = &[
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    ];

    for path in FONT_PATHS {
        if let Ok(bytes) = fs::read(path) {
            return Ok(bytes);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No supported system font found. On Ubuntu, install fonts-dejavu-core.",
    ))
}

fn main() -> Result<(), Box<dyn Error>> {
    let address = std::env::args().nth(1).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: cargo run -p katz-gui -- https://example.com",
        )
    })?;

    let event_loop = EventLoop::new()?;
    let context = Context::new(event_loop.owned_display_handle())?;
    let mut app = KatzGui::new(context, &address)?;

    event_loop.run_app(&mut app)?;
    Ok(())
}
