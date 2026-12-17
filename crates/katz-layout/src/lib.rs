//! Initial layout primitives for Katz Browser.
//!
//! Calculates geometry from the DOM and computed CSS. This crate does not
//! paint pixels, shape fonts, or implement the complete CSS formatting model.
//!
//! Current support:
//! - block boxes and vertical stacking;
//! - pixel and percentage widths;
//! - pixel heights and viewport-relative percentage heights;
//! - margin, padding, and border-width shorthands and side properties;
//! - content-box and border-box sizing;
//! - approximate inline text wrapping.
//!
//! Margins do not collapse. Text metrics are estimates. Flexbox, grid,
//! floats, positioning, full inline decorations, and font shaping are not
//! implemented.

use std::collections::HashMap;

use katz_css::{ComputedStyle, ComputedStyles};
use katz_dom::{Document, NodeId, NodeKind};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    fn union(self, other: Self) -> Self {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());

        Self {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    fn horizontal(self) -> f32 {
        self.left + self.right
    }

    fn vertical(self) -> f32 {
        self.top + self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayoutOptions {
    pub viewport_width_px: f32,
    pub viewport_height_px: Option<f32>,
    pub average_character_width_px: f32,
    pub line_height_px: f32,
}

impl LayoutOptions {
    pub fn new(viewport_width_px: f32) -> Self {
        Self {
            viewport_width_px,
            viewport_height_px: None,
            average_character_width_px: 8.0,
            line_height_px: 20.0,
        }
    }

    pub fn with_viewport_height(mut self, height_px: f32) -> Self {
        self.viewport_height_px = Some(height_px);
        self
    }

    pub fn with_text_metrics(
        mut self,
        average_character_width_px: f32,
        line_height_px: f32,
    ) -> Self {
        self.average_character_width_px = average_character_width_px;
        self.line_height_px = line_height_px;
        self
    }
}

impl Default for LayoutOptions {
    fn default() -> Self {
        Self::new(800.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutFragment {
    pub node_id: NodeId,
    pub rect: Rect,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutBox {
    pub node_id: NodeId,
    pub display: String,
    /// Outer rectangle including margins.
    pub margin_box: Rect,
    /// Rectangle including border and padding.
    pub border_box: Rect,
    /// Rectangle inside the border.
    pub padding_box: Rect,
    /// Rectangle inside padding.
    pub content_box: Rect,
    pub margin: Edges,
    pub padding: Edges,
    pub border: Edges,
    pub visible: bool,
    /// Inline boxes can have multiple fragments across wrapped lines.
    pub fragments: Vec<Rect>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutTree {
    pub viewport: Rect,
    pub document_height: f32,
    boxes: HashMap<NodeId, LayoutBox>,
    fragments: Vec<LayoutFragment>,
}

impl LayoutTree {
    pub fn get(&self, id: NodeId) -> Option<&LayoutBox> {
        self.boxes.get(&id)
    }

    /// Return all boxes sorted by DOM node ID.
    pub fn boxes(&self) -> Vec<&LayoutBox> {
        let mut result = self.boxes.values().collect::<Vec<_>>();
        result.sort_by_key(|item| item.node_id.index());
        result
    }

    pub fn box_count(&self) -> usize {
        self.boxes.len()
    }

    pub fn fragments(&self) -> &[LayoutFragment] {
        &self.fragments
    }
}

pub fn layout_document(
    document: &Document,
    styles: &ComputedStyles,
    options: LayoutOptions,
) -> LayoutTree {
    let width = finite_positive(options.viewport_width_px, 800.0);
    let height = options
        .viewport_height_px
        .filter(|value| value.is_finite() && *value >= 0.0);

    let normalized = NormalizedOptions {
        viewport_height: height,
        character_width: finite_positive(options.average_character_width_px, 8.0),
        line_height: finite_positive(options.line_height_px, 20.0),
    };

    let mut builder = LayoutBuilder {
        document,
        styles,
        options: normalized,
        boxes: HashMap::new(),
        fragments: Vec::new(),
    };

    let document_height = builder.layout_children(document.root(), 0.0, 0.0, width);

    LayoutTree {
        viewport: Rect {
            x: 0.0,
            y: 0.0,
            width,
            height: height.unwrap_or(document_height),
        },
        document_height,
        boxes: builder.boxes,
        fragments: builder.fragments,
    }
}

#[derive(Clone, Copy)]
struct NormalizedOptions {
    viewport_height: Option<f32>,
    character_width: f32,
    line_height: f32,
}

struct LayoutBuilder<'a> {
    document: &'a Document,
    styles: &'a ComputedStyles,
    options: NormalizedOptions,
    boxes: HashMap<NodeId, LayoutBox>,
    fragments: Vec<LayoutFragment>,
}

impl LayoutBuilder<'_> {
    fn style(&self, id: NodeId) -> ComputedStyle {
        self.styles.get(id).cloned().unwrap_or_default()
    }

    fn display(&self, id: NodeId) -> String {
        self.style(id)
            .get("display")
            .unwrap_or("inline")
            .trim()
            .to_ascii_lowercase()
    }

    fn layout_children(&mut self, parent_id: NodeId, x: f32, y: f32, width: f32) -> f32 {
        let children = self
            .document
            .get(parent_id)
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        let mut cursor_y = y;
        let mut inline_nodes = Vec::new();

        for id in children {
            let Some(kind) = self.document.get(id).map(|node| node.kind().clone()) else {
                continue;
            };

            match kind {
                NodeKind::Text(_) | NodeKind::DocumentFragment => {
                    inline_nodes.push(id);
                }
                NodeKind::Element(_) => {
                    let display = self.display(id);
                    if display == "none" {
                        continue;
                    }

                    if is_block_display(&display) {
                        cursor_y += self.layout_inline_nodes(&inline_nodes, x, cursor_y, width);
                        inline_nodes.clear();

                        cursor_y += self.layout_block(id, x, cursor_y, width);
                    } else {
                        inline_nodes.push(id);
                    }
                }
                NodeKind::Document
                | NodeKind::DocumentType { .. }
                | NodeKind::Comment(_)
                | NodeKind::ProcessingInstruction { .. } => {}
            }
        }

        cursor_y += self.layout_inline_nodes(&inline_nodes, x, cursor_y, width);
        cursor_y - y
    }

    fn layout_block(
        &mut self,
        id: NodeId,
        containing_x: f32,
        flow_y: f32,
        available_width: f32,
    ) -> f32 {
        if self
            .document
            .get(id)
            .and_then(|node| node.element())
            .is_none()
        {
            return 0.0;
        }

        let style = self.style(id);
        let display = style
            .get("display")
            .unwrap_or("block")
            .trim()
            .to_ascii_lowercase();

        if display == "none" {
            return 0.0;
        }

        let margin = edges_from_style(&style, "margin", "margin", available_width, true);
        let padding = edges_from_style(&style, "padding", "padding", available_width, false);
        let border = edges_from_style(&style, "border-width", "border", available_width, false);

        let horizontal_decoration = padding.horizontal() + border.horizontal();
        let vertical_decoration = padding.vertical() + border.vertical();

        let border_x = containing_x + margin.left;
        let border_y = flow_y + margin.top;

        let specified_width = style
            .get("width")
            .and_then(|value| parse_length(value, available_width));

        let border_sizing = style
            .get("box-sizing")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("border-box"));

        let content_width = match specified_width {
            Some(value) if border_sizing => value - horizontal_decoration,
            Some(value) => value,
            None => available_width - margin.horizontal() - horizontal_decoration,
        }
        .max(0.0);

        let content_x = border_x + border.left + padding.left;
        let content_y = border_y + border.top + padding.top;

        let auto_height = self.layout_children(id, content_x, content_y, content_width);

        let specified_height = style.get("height").and_then(|value| {
            if value.trim().ends_with('%') {
                self.options
                    .viewport_height
                    .and_then(|height| parse_length(value, height))
            } else {
                parse_length(value, 0.0)
            }
        });

        let content_height = match specified_height {
            Some(value) if border_sizing => value - vertical_decoration,
            Some(value) => value,
            None => auto_height,
        }
        .max(0.0);

        let border_box = Rect {
            x: border_x,
            y: border_y,
            width: content_width + horizontal_decoration,
            height: content_height + vertical_decoration,
        };

        let padding_box = Rect {
            x: border_x + border.left,
            y: border_y + border.top,
            width: content_width + padding.horizontal(),
            height: content_height + padding.vertical(),
        };

        let content_box = Rect {
            x: content_x,
            y: content_y,
            width: content_width,
            height: content_height,
        };

        let margin_box = Rect {
            x: border_x - margin.left,
            y: flow_y,
            width: border_box.width + margin.horizontal(),
            height: border_box.height + margin.vertical(),
        };

        let visible = !matches!(
            style.visibility().trim().to_ascii_lowercase().as_str(),
            "hidden" | "collapse"
        );

        self.boxes.insert(
            id,
            LayoutBox {
                node_id: id,
                display,
                margin_box,
                border_box,
                padding_box,
                content_box,
                margin,
                padding,
                border,
                visible,
                fragments: vec![border_box],
            },
        );

        margin_box.height
    }

    fn layout_inline_nodes(&mut self, ids: &[NodeId], x: f32, y: f32, width: f32) -> f32 {
        if ids.is_empty() {
            return 0.0;
        }

        let mut cursor = InlineCursor::new(
            x,
            y,
            width,
            self.options.character_width,
            self.options.line_height,
        );

        for id in ids {
            self.layout_inline_node(*id, &mut cursor, 0);
        }

        cursor.height()
    }

    fn layout_inline_node(&mut self, id: NodeId, cursor: &mut InlineCursor, depth: usize) {
        if depth >= 64 {
            return;
        }

        let Some(kind) = self.document.get(id).map(|node| node.kind().clone()) else {
            return;
        };

        match kind {
            NodeKind::Text(text) => {
                let start = self.fragments.len();
                cursor.place_text(id, &text, &mut self.fragments);

                let rects = self.fragments[start..]
                    .iter()
                    .filter(|fragment| fragment.node_id == id)
                    .map(|fragment| fragment.rect)
                    .collect::<Vec<_>>();

                if !rects.is_empty() {
                    self.insert_inline_box(id, "inline", rects);
                }
            }
            NodeKind::Element(_) => {
                let display = self.display(id);
                if display == "none" {
                    return;
                }

                let start = self.fragments.len();
                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                for child in children {
                    self.layout_inline_node(child, cursor, depth + 1);
                }

                let rects = self.fragments[start..]
                    .iter()
                    .map(|fragment| fragment.rect)
                    .collect::<Vec<_>>();

                if !rects.is_empty() {
                    self.insert_inline_box(id, &display, rects);
                }
            }
            NodeKind::DocumentFragment => {
                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                for child in children {
                    self.layout_inline_node(child, cursor, depth + 1);
                }
            }
            NodeKind::Document
            | NodeKind::DocumentType { .. }
            | NodeKind::Comment(_)
            | NodeKind::ProcessingInstruction { .. } => {}
        }
    }

    fn insert_inline_box(&mut self, id: NodeId, display: &str, rects: Vec<Rect>) {
        let Some(bounds) = union_rects(&rects) else {
            return;
        };

        let visible = !matches!(
            self.style(id)
                .visibility()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "hidden" | "collapse"
        );

        self.boxes.insert(
            id,
            LayoutBox {
                node_id: id,
                display: display.to_owned(),
                margin_box: bounds,
                border_box: bounds,
                padding_box: bounds,
                content_box: bounds,
                margin: Edges::default(),
                padding: Edges::default(),
                border: Edges::default(),
                visible,
                fragments: rects,
            },
        );
    }
}

struct InlineCursor {
    start_x: f32,
    start_y: f32,
    x: f32,
    y: f32,
    width: f32,
    character_width: f32,
    line_height: f32,
    line_has_content: bool,
    pending_space: bool,
}

impl InlineCursor {
    fn new(x: f32, y: f32, width: f32, character_width: f32, line_height: f32) -> Self {
        Self {
            start_x: x,
            start_y: y,
            x,
            y,
            width: width.max(1.0),
            character_width,
            line_height,
            line_has_content: false,
            pending_space: false,
        }
    }

    fn place_text(&mut self, node_id: NodeId, text: &str, output: &mut Vec<LayoutFragment>) {
        let words = text.split_whitespace().collect::<Vec<_>>();

        if words.is_empty() {
            if text.chars().last().is_some_and(char::is_whitespace) {
                self.pending_space = true;
            }
            return;
        }

        let leading = text.chars().next().is_some_and(char::is_whitespace);

        for (index, word) in words.iter().enumerate() {
            let separated = index > 0 || (index == 0 && (leading || self.pending_space));
            self.place_word(node_id, word, separated, output);
            self.pending_space = false;
        }

        self.pending_space = text.chars().last().is_some_and(char::is_whitespace);
    }

    fn place_word(
        &mut self,
        node_id: NodeId,
        word: &str,
        separated: bool,
        output: &mut Vec<LayoutFragment>,
    ) {
        if word.is_empty() {
            return;
        }

        let word_width = word.chars().count() as f32 * self.character_width;
        let right = self.start_x + self.width;

        if self.line_has_content && separated {
            if self.x + self.character_width + word_width > right {
                self.next_line();
            } else {
                self.x += self.character_width;
            }
        }

        if word_width <= self.width {
            if self.line_has_content && self.x + word_width > right {
                self.next_line();
            }

            output.push(LayoutFragment {
                node_id,
                rect: Rect {
                    x: self.x,
                    y: self.y,
                    width: word_width,
                    height: self.line_height,
                },
                text: word.to_owned(),
            });

            self.x += word_width;
            self.line_has_content = true;
        } else {
            for character in word.chars() {
                if self.line_has_content && self.x + self.character_width > right {
                    self.next_line();
                }

                output.push(LayoutFragment {
                    node_id,
                    rect: Rect {
                        x: self.x,
                        y: self.y,
                        width: self.character_width,
                        height: self.line_height,
                    },
                    text: character.to_string(),
                });

                self.x += self.character_width;
                self.line_has_content = true;
            }
        }
    }

    fn next_line(&mut self) {
        self.y += self.line_height;
        self.x = self.start_x;
        self.line_has_content = false;
    }

    fn height(&self) -> f32 {
        if self.line_has_content {
            self.y - self.start_y + self.line_height
        } else {
            0.0
        }
    }
}

fn is_block_display(display: &str) -> bool {
    matches!(
        display,
        "block"
            | "list-item"
            | "table"
            | "table-caption"
            | "table-column"
            | "table-column-group"
            | "table-header-group"
            | "table-row-group"
            | "table-footer-group"
            | "table-row"
            | "table-cell"
            | "flex"
            | "grid"
            | "flow-root"
    )
}

fn finite_positive(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        fallback
    }
}

fn parse_length(value: &str, reference: f32) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();

    let result = if let Some(number) = value.strip_suffix("px") {
        number.trim().parse::<f32>().ok()?
    } else if let Some(number) = value.strip_suffix('%') {
        number.trim().parse::<f32>().ok()? * reference / 100.0
    } else {
        let number = value.parse::<f32>().ok()?;
        if number != 0.0 {
            return None;
        }
        number
    };

    (result.is_finite() && result >= 0.0).then_some(result)
}

fn parse_edge_value(value: &str, reference: f32, allow_negative: bool) -> Option<f32> {
    if allow_negative && value.trim().eq_ignore_ascii_case("auto") {
        return Some(0.0);
    }

    let value = value.trim();
    let negative = value.starts_with('-');
    if negative && !allow_negative {
        return None;
    }

    let magnitude = value.strip_prefix('-').unwrap_or(value);
    let magnitude = parse_length(magnitude, reference)?;

    Some(if negative { -magnitude } else { magnitude })
}

fn parse_edge_shorthand(value: &str, reference: f32, allow_negative: bool) -> Option<Edges> {
    let tokens = value.split_ascii_whitespace().collect::<Vec<_>>();
    if !(1..=4).contains(&tokens.len()) {
        return None;
    }

    let values = tokens
        .iter()
        .map(|token| parse_edge_value(token, reference, allow_negative))
        .collect::<Option<Vec<_>>>()?;

    Some(match values.as_slice() {
        [all] => Edges {
            top: *all,
            right: *all,
            bottom: *all,
            left: *all,
        },
        [vertical, horizontal] => Edges {
            top: *vertical,
            right: *horizontal,
            bottom: *vertical,
            left: *horizontal,
        },
        [top, horizontal, bottom] => Edges {
            top: *top,
            right: *horizontal,
            bottom: *bottom,
            left: *horizontal,
        },
        [top, right, bottom, left] => Edges {
            top: *top,
            right: *right,
            bottom: *bottom,
            left: *left,
        },
        _ => return None,
    })
}

fn edges_from_style(
    style: &ComputedStyle,
    shorthand: &str,
    prefix: &str,
    reference: f32,
    allow_negative: bool,
) -> Edges {
    let defaults = style
        .get(shorthand)
        .and_then(|value| parse_edge_shorthand(value, reference, allow_negative))
        .unwrap_or_default();

    let side = |name: &str, fallback: f32| {
        let property = if prefix == "border" {
            format!("border-{name}-width")
        } else {
            format!("{prefix}-{name}")
        };

        style
            .get(&property)
            .and_then(|value| parse_edge_value(value, reference, allow_negative))
            .unwrap_or(fallback)
    };

    Edges {
        top: side("top", defaults.top),
        right: side("right", defaults.right),
        bottom: side("bottom", defaults.bottom),
        left: side("left", defaults.left),
    }
}

fn union_rects(rects: &[Rect]) -> Option<Rect> {
    let mut iter = rects.iter().copied();
    let first = iter.next()?;
    Some(iter.fold(first, Rect::union))
}

#[cfg(test)]
mod tests {
    use super::*;
    use katz_css::compute_styles;
    use katz_dom::{Attribute, Document};

    fn append(
        document: &mut Document,
        parent: NodeId,
        tag: &str,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        let id = document.create_element(tag, attributes);
        document.insert_node_before(parent, id, None).unwrap();
        id
    }

    fn append_text(document: &mut Document, parent: NodeId, text: &str) -> NodeId {
        let id = document.create_text(text);
        document.insert_node_before(parent, id, None).unwrap();
        id
    }

    fn basic_document() -> (Document, NodeId) {
        let mut document = Document::new();
        let root = document.root();
        let html = append(&mut document, root, "html", vec![]);
        let body = append(&mut document, html, "body", vec![]);
        (document, body)
    }

    #[test]
    fn box_model_calculates_content_padding_border_and_margin() {
        let (mut document, body) = basic_document();
        let p = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new(
                "style",
                "width:100px;height:20px;margin:10px 5px;padding:4px 6px;border-width:2px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));
        let layout = tree.get(p).unwrap();

        assert_eq!(layout.border_box.x, 5.0);
        assert_eq!(layout.border_box.y, 10.0);
        assert_eq!(layout.border_box.width, 116.0);
        assert_eq!(layout.border_box.height, 32.0);
        assert_eq!(layout.content_box.x, 13.0);
        assert_eq!(layout.content_box.y, 16.0);
        assert_eq!(layout.content_box.width, 100.0);
        assert_eq!(layout.content_box.height, 20.0);
        assert_eq!(layout.margin_box.width, 126.0);
        assert_eq!(layout.margin_box.height, 52.0);
    }

    #[test]
    fn border_box_sizing_includes_padding_and_border_in_width() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "box-sizing:border-box;width:100px;padding:10px;border-width:2px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.border_box.width, 100.0);
        assert_eq!(layout.content_box.width, 76.0);
    }

    #[test]
    fn block_children_stack_with_non_collapsing_margins() {
        let (mut document, body) = basic_document();
        let first = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "height:20px;margin-bottom:10px")],
        );
        let second = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "height:15px;margin-top:5px")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        assert_eq!(tree.get(first).unwrap().border_box.y, 0.0);
        assert_eq!(tree.get(second).unwrap().border_box.y, 35.0);
    }

    #[test]
    fn inline_text_wraps_into_line_fragments() {
        let (mut document, body) = basic_document();
        let p = append(&mut document, body, "p", vec![]);
        let text = append_text(&mut document, p, "one two three four five");

        let styles = compute_styles(&document);
        let options = LayoutOptions::new(80.0).with_text_metrics(8.0, 20.0);
        let tree = layout_document(&document, &styles, options);

        let p_box = tree.get(p).unwrap();
        let text_box = tree.get(text).unwrap();

        assert_eq!(p_box.content_box.width, 80.0);
        assert_eq!(p_box.content_box.height, 60.0);
        assert_eq!(text_box.fragments.len(), 5);
    }

    #[test]
    fn display_none_is_excluded_but_hidden_visibility_keeps_geometry() {
        let (mut document, body) = basic_document();

        let none = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "display:none;height:30px")],
        );
        let hidden = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "visibility:hidden;height:20px")],
        );
        let following = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "height:10px")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        assert!(tree.get(none).is_none());
        assert!(!tree.get(hidden).unwrap().visible);
        assert_eq!(tree.get(hidden).unwrap().border_box.height, 20.0);
        assert_eq!(tree.get(following).unwrap().border_box.y, 20.0);
    }

    #[test]
    fn percentage_width_uses_containing_block_width() {
        let (mut document, body) = basic_document();
        let child = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "width:50%;padding:5px")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(child).unwrap();

        assert_eq!(layout.content_box.width, 200.0);
        assert_eq!(layout.border_box.width, 210.0);
    }
}
