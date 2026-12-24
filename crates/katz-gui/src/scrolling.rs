use std::collections::HashMap;

use katz_dom::NodeId;
use katz_ipc::IpcMessageKind;

use super::host_input::focus_target_at_point;
use super::host_scroll::{
    begin_scrollbar_drag_at, reveal_focused_element, update_scrollbar_drag_at,
};
use super::logical_viewport_size;
use super::toolbar::TOOLBAR_HEIGHT;

impl super::KatzGui {
    pub(super) fn viewport_width(&self) -> f32 {
        self.window
            .as_ref()
            .map(|window| {
                let size = window.inner_size();
                logical_viewport_size(size.width, size.height, window.scale_factor()).0
            })
            .unwrap_or(0.0)
    }

    pub(super) fn viewport_height(&self) -> f32 {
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
        self.active_tab
            .layout
            .as_ref()
            .map(|layout| (layout.document_height - self.viewport_height()).max(0.0))
            .unwrap_or(0.0)
    }

    pub(super) fn clamp_scroll(&mut self) {
        self.active_tab.input_dispatcher.page_scroll_y = self
            .active_tab
            .input_dispatcher
            .page_scroll_y
            .clamp(0.0, self.max_scroll());
    }

    pub(super) fn clamp_nested_scroll(&mut self) {
        let limits = match (
            self.active_tab.layout.as_ref(),
            self.active_tab.styles.as_ref(),
        ) {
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
                self.active_tab.input_dispatcher.scroll_offsets.clear();
                return;
            }
        };

        self.active_tab
            .input_dispatcher
            .scroll_offsets
            .retain(|node_index, offset| {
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

    pub(super) fn focus_at_pointer(&mut self, x: f64, y: f64) {
        if y < TOOLBAR_HEIGHT as f64 {
            return;
        }

        let target = {
            let (Some(styles), Some(layout), Some(runtime)) = (
                self.active_tab.styles.as_ref(),
                self.active_tab.layout.as_ref(),
                self.active_tab.session.runtime(),
            ) else {
                return;
            };

            let document = runtime.document();

            focus_target_at_point(
                &document,
                styles,
                layout,
                &self.active_tab.input_dispatcher.scroll_offsets,
                self.active_tab.input_dispatcher.page_scroll_y,
                x,
                y - TOOLBAR_HEIGHT as f64,
            )
        };

        if let Some(target) = target {
            self.sync_page_input_focus(Some(target));
            self.scroll_focused_element_into_view(target);
            self.request_redraw();
        } else {
            self.sync_page_input_focus(None);
        }
    }

    pub(super) fn begin_scrollbar_drag(&mut self, x: f64, y: f64) -> bool {
        if y < TOOLBAR_HEIGHT as f64 {
            return false;
        }

        let Some((layout, styles)) = self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        else {
            return false;
        };

        let Some(drag) = begin_scrollbar_drag_at(
            layout,
            styles,
            &mut self.active_tab.input_dispatcher.scroll_offsets,
            self.active_tab.input_dispatcher.page_scroll_y,
            x,
            y - TOOLBAR_HEIGHT as f64,
        ) else {
            return false;
        };

        self.active_tab.dragging_scrollbar = Some(drag);
        self.request_redraw();
        true
    }

    pub(super) fn update_scrollbar_drag(&mut self, x: f64, y: f64) {
        let Some(drag) = self.active_tab.dragging_scrollbar else {
            return;
        };

        if update_scrollbar_drag_at(
            &mut self.active_tab.input_dispatcher.scroll_offsets,
            drag,
            x,
            y,
        ) {
            self.request_redraw();
        }
    }

    pub(super) fn scroll_at_cursor(&mut self, amount_x: f32, amount_y: f32) {
        if (!amount_x.is_finite() || amount_x == 0.0) && (!amount_y.is_finite() || amount_y == 0.0)
        {
            return;
        }

        // Coordinates sent to the dispatcher exclude the browser toolbar.
        // With no valid pointer position, use an off-page point so vertical
        // deltas fall through to the document viewport.
        let (client_x, client_y) = match self.cursor_position {
            Some((x, y)) if x.is_finite() && y.is_finite() => {
                if y < TOOLBAR_HEIGHT as f64 {
                    return;
                }
                (x, y - TOOLBAR_HEIGHT as f64)
            }
            _ => (0.0, -1.0),
        };

        if self.active_tab.renderer_state.is_enabled() {
            self.send_renderer_input(|document_context_id| IpcMessageKind::BrowserWheel {
                document_context_id,
                client_x,
                client_y,
                delta_x: amount_x as f64,
                delta_y: amount_y as f64,
            });
            return;
        }

        let Some((layout, styles)) = self
            .active_tab
            .layout
            .as_ref()
            .zip(self.active_tab.styles.as_ref())
        else {
            return;
        };

        if self.active_tab.input_dispatcher.scroll_wheel(
            layout,
            styles,
            self.viewport_height(),
            client_x,
            client_y,
            amount_x,
            amount_y,
        ) {
            self.request_redraw();
        }
    }

    fn scroll_focused_element_into_view(&mut self, target: NodeId) {
        let (Some(layout), Some(styles)) = (
            self.active_tab.layout.as_ref(),
            self.active_tab.styles.as_ref(),
        ) else {
            return;
        };

        let viewport_width = self.viewport_width();
        let viewport_height = self.viewport_height();

        let changed = reveal_focused_element(
            layout,
            styles,
            target,
            &mut self.active_tab.input_dispatcher.page_scroll_y,
            &mut self.active_tab.input_dispatcher.scroll_offsets,
            viewport_width,
            viewport_height,
        );

        if changed {
            self.clamp_scroll();
            self.clamp_nested_scroll();
        }
    }
}
