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

use std::{
    collections::HashMap,
    error::Error,
    fmt, fs,
    path::Path,
    sync::{Arc, Mutex},
};

use katz_css::{ComputedStyle, ComputedStyles};
use katz_dom::{Document, NodeId, NodeKind};

/// Errors returned when loading a font.
#[derive(Debug)]
pub enum FontError {
    Io(std::io::Error),
    InvalidFont,
}

impl fmt::Display for FontError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "could not read font: {error}"),
            Self::InvalidFont => write!(formatter, "invalid or unsupported font file"),
        }
    }
}

impl Error for FontError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::InvalidFont => None,
        }
    }
}

/// Font metrics scaled into CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontMetrics {
    pub ascent_px: f32,
    pub descent_px: f32,
    pub line_gap_px: f32,
}

/// An owned TrueType/OpenType font face.
///
/// Katz owns the font bytes. Parsed faces borrow those bytes temporarily.
#[derive(Clone, Debug)]
pub struct FontFace {
    // Clones share immutable font data and the glyph-advance cache.
    data: Arc<[u8]>,
    units_per_em: u16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    glyph_advances: Arc<Mutex<HashMap<char, Option<u16>>>>,
}

/// Maximum decoded SFNT size accepted for one font.
const MAX_DECODED_FONT_BYTES: usize = 32 * 1024 * 1024;

// Validate the WOFF1 table directory against totalSfntSize before
// decompression. This prevents attacker-controlled origLength fields from
// causing large per-table allocations in the WOFF1 decoder.
fn woff1_directory_matches_declared_size(data: &[u8], declared_size: usize) -> bool {
    const HEADER_SIZE: usize = 44;
    const TABLE_ENTRY_SIZE: usize = 20;

    if data.len() < HEADER_SIZE || declared_size % 4 != 0 {
        return false;
    }

    let table_count = u16::from_be_bytes([data[12], data[13]]) as usize;
    if table_count == 0 {
        return false;
    }

    let Some(directory_length) = table_count.checked_mul(TABLE_ENTRY_SIZE) else {
        return false;
    };
    let Some(directory_end) = HEADER_SIZE.checked_add(directory_length) else {
        return false;
    };
    if directory_end > data.len() {
        return false;
    }

    let Some(mut expected_size) = table_count
        .checked_mul(16)
        .and_then(|directory_size| 12usize.checked_add(directory_size))
    else {
        return false;
    };

    for entry in data[HEADER_SIZE..directory_end].chunks_exact(TABLE_ENTRY_SIZE) {
        let original_length =
            u32::from_be_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;

        let Some(padded_length) = original_length.checked_add(3).map(|length| length & !3) else {
            return false;
        };

        let Some(next_size) = expected_size.checked_add(padded_length) else {
            return false;
        };

        if next_size > MAX_DECODED_FONT_BYTES {
            return false;
        }
        expected_size = next_size;
    }

    expected_size == declared_size
}

fn decode_font_data(data: Vec<u8>) -> Result<Vec<u8>, FontError> {
    let signature = data.get(..4).unwrap_or_default();

    if signature != b"wOFF" && signature != b"wOF2" {
        if data.len() > MAX_DECODED_FONT_BYTES {
            return Err(FontError::InvalidFont);
        }
        return Ok(data);
    }

    if data.len() < 20 {
        return Err(FontError::InvalidFont);
    }

    // Both WOFF formats place totalSfntSize at bytes 16..20.
    let declared_size = u32::from_be_bytes(
        data[16..20]
            .try_into()
            .map_err(|_| FontError::InvalidFont)?,
    ) as usize;

    if signature == b"wOFF" {
        // WOFF1 requires an exact totalSfntSize. Verify the table directory
        // before Wuff allocates per-table decompression buffers.
        if declared_size == 0
            || declared_size > MAX_DECODED_FONT_BYTES
            || !woff1_directory_matches_declared_size(&data, declared_size)
        {
            return Err(FontError::InvalidFont);
        }

        let decoded = wuff::decompress_woff1(&data).map_err(|_| FontError::InvalidFont)?;

        if decoded.len() != declared_size || decoded.len() > MAX_DECODED_FONT_BYTES {
            return Err(FontError::InvalidFont);
        }

        return Ok(decoded);
    }

    // WOFF2 totalSfntSize is a reference value, not an exact output-size
    // constraint. Wuff bounds its internal reconstruction; enforce Katz's
    // stricter limit on the actual decoded font.
    if data.len() < 48 {
        return Err(FontError::InvalidFont);
    }

    let decoded = wuff::decompress_woff2(&data).map_err(|_| FontError::InvalidFont)?;

    if decoded.len() > MAX_DECODED_FONT_BYTES {
        return Err(FontError::InvalidFont);
    }

    Ok(decoded)
}

impl FontFace {
    /// Load and validate the first face in a font file.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, FontError> {
        Self::from_bytes(fs::read(path).map_err(FontError::Io)?)
    }

    /// Load and validate font data from memory.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self, FontError> {
        let data = decode_font_data(data)?;

        let (units_per_em, ascender, descender, line_gap) = {
            let face = ttf_parser::Face::parse(&data, 0).map_err(|_| FontError::InvalidFont)?;

            (
                face.units_per_em(),
                face.ascender(),
                face.descender(),
                face.line_gap(),
            )
        };

        let data: Arc<[u8]> = data.into();

        Ok(Self {
            data,
            units_per_em,
            ascender,
            descender,
            line_gap,
            glyph_advances: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// Size of the decoded font data retained by this face.
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    /// Return vertical metrics at the requested CSS font size.
    pub fn metrics_at_size(&self, font_size_px: f32) -> FontMetrics {
        let size = if font_size_px.is_finite() && font_size_px > 0.0 {
            font_size_px
        } else {
            0.0
        };

        let scale = size / self.units_per_em as f32;

        FontMetrics {
            ascent_px: self.ascender.max(0) as f32 * scale,
            descent_px: self.descender.unsigned_abs() as f32 * scale,
            line_gap_px: self.line_gap as f32 * scale,
        }
    }

    /// Return a character's real horizontal advance in CSS pixels.
    /// Returns None when the font does not contain the character.
    pub fn glyph_advance_px(&self, character: char, font_size_px: f32) -> Option<f32> {
        if !font_size_px.is_finite() || font_size_px <= 0.0 {
            return None;
        }

        let units = self.glyph_advance_units(character)?;

        Some(units as f32 * font_size_px / self.units_per_em as f32)
    }

    fn glyph_advance_units(&self, character: char) -> Option<u16> {
        {
            let cache = self
                .glyph_advances
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if let Some(cached) = cache.get(&character) {
                return *cached;
            }
        }

        let advance = ttf_parser::Face::parse(&self.data, 0)
            .ok()
            .and_then(|face| {
                let glyph = face.glyph_index(character)?;
                face.glyph_hor_advance(glyph)
            });

        let mut cache = self
            .glyph_advances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        *cache.entry(character).or_insert(advance)
    }
}

/// A successfully loaded font associated with its CSS @font-face descriptors.
#[derive(Debug)]
pub struct LoadedFontFace {
    pub family: String,
    pub weight: String,
    pub style: String,
    pub unicode_range: String,
    pub face: FontFace,
}

type FontMatchRank = (u8, u8, u16, usize);
type RankedFontFace<'a> = (FontMatchRank, &'a LoadedFontFace);

/// Parse a CSS font-family list while respecting quoted family names.
pub fn parse_font_family_list(source: &str) -> Vec<String> {
    let mut families = Vec::new();
    let mut current = String::new();
    let mut quote = None;

    for character in source.chars() {
        match (quote, character) {
            (Some(active), value) if value == active => {
                quote = None;
                current.push(value);
            }
            (Some(_), value) => current.push(value),
            (None, '"' | '\'') => {
                quote = Some(character);
                current.push(character);
            }
            (None, ',') => {
                push_font_family(&mut families, &current);
                current.clear();
            }
            (None, value) => current.push(value),
        }
    }

    push_font_family(&mut families, &current);
    families
}

fn push_font_family(families: &mut Vec<String>, source: &str) {
    let family = source.trim();

    if family.is_empty() {
        return;
    }

    let unquoted = if family.len() >= 2 {
        let first = family.chars().next().unwrap_or_default();
        let last = family.chars().next_back().unwrap_or_default();

        if (first == '"' || first == '\'') && first == last {
            &family[first.len_utf8()..family.len() - last.len_utf8()]
        } else {
            family
        }
    } else {
        family
    };

    let family = unquoted.trim();
    if !family.is_empty() {
        families.push(family.to_owned());
    }
}

fn css_font_weight(value: &str) -> u16 {
    match value.trim().to_ascii_lowercase().as_str() {
        "normal" => 400,
        "bold" => 700,
        "bolder" => 700,
        "lighter" => 300,
        other => other.parse::<u16>().unwrap_or(400).clamp(1, 1000),
    }
}

fn css_font_style(value: &str) -> &'static str {
    match value
        .trim()
        .split_ascii_whitespace()
        .next()
        .unwrap_or("normal")
        .to_ascii_lowercase()
        .as_str()
    {
        "italic" => "italic",
        "oblique" => "oblique",
        _ => "normal",
    }
}

fn font_weight_descriptor_value(value: &str) -> Option<u16> {
    let value = value.trim().to_ascii_lowercase();

    let weight = match value.as_str() {
        "normal" => 400,
        "bold" => 700,
        "bolder" | "lighter" => return None,
        _ => value.parse::<u16>().ok()?,
    };

    (1..=1000).contains(&weight).then_some(weight)
}

/// Parse a single weight or inclusive variable-font weight range.
fn css_font_weight_range(value: &str) -> Option<(u16, u16)> {
    let parts: Vec<_> = value.split_ascii_whitespace().collect();

    let (start, end) = match parts.as_slice() {
        [single] => {
            let weight = font_weight_descriptor_value(single)?;
            (weight, weight)
        }
        [first, second] => (
            font_weight_descriptor_value(first)?,
            font_weight_descriptor_value(second)?,
        ),
        _ => return None,
    };

    Some((start.min(end), start.max(end)))
}

/// Returns a CSS matching priority and distance for the requested weight.
fn font_weight_match_rank(requested: u16, range: (u16, u16)) -> (u8, u16) {
    let requested = requested.clamp(1, 1000);
    let effective = requested.clamp(range.0, range.1);

    if (400..=500).contains(&requested) {
        if (requested..=500).contains(&effective) {
            (0, effective - requested)
        } else if effective < requested {
            (1, requested - effective)
        } else {
            (2, effective - 500)
        }
    } else if requested < 400 {
        if effective <= requested {
            (0, requested - effective)
        } else {
            (1, effective - requested)
        }
    } else if effective >= requested {
        (0, effective - requested)
    } else {
        (1, requested - effective)
    }
}

// Lower ranks sort first. CSS @font-face rules declared later take
// precedence when family, style, and weight matching are otherwise equal.
fn font_face_declaration_rank(index: usize) -> usize {
    usize::MAX - index
}

fn font_style_match_rank(requested: &str, candidate: &str) -> u8 {
    if requested == candidate {
        return 0;
    }

    match requested {
        "normal" if candidate == "oblique" => 1,
        "normal" if candidate == "italic" => 2,
        "italic" if candidate == "oblique" => 1,
        "italic" if candidate == "normal" => 2,
        "oblique" if candidate == "italic" => 1,
        "oblique" if candidate == "normal" => 2,
        _ => 3,
    }
}

/// Compute the CSS style and weight matching rank for a font-face candidate.
///
/// Lower tuple values are preferred. Invalid font-weight descriptors return
/// `None`, matching the layout engine's own candidate filtering.
pub fn font_face_match_rank(
    requested_weight: &str,
    requested_style: &str,
    candidate_weight: &str,
    candidate_style: &str,
) -> Option<(u8, u8, u16)> {
    let candidate_range = css_font_weight_range(candidate_weight)?;
    let requested_weight = css_font_weight(requested_weight);
    let requested_style = css_font_style(requested_style);
    let candidate_style = css_font_style(candidate_style);

    let style_rank = font_style_match_rank(requested_style, candidate_style);
    let (weight_group, weight_distance) = font_weight_match_rank(requested_weight, candidate_range);

    Some((style_rank, weight_group, weight_distance))
}

/// Return whether any character belongs to a CSS `unicode-range` descriptor.
///
/// The descriptor is parsed once, even when checking many visible characters.
pub fn font_face_unicode_range_matches_any<I>(descriptor: &str, characters: I) -> bool
where
    I: IntoIterator<Item = char>,
{
    let ranges: Option<Vec<_>> = descriptor
        .split(',')
        .map(parse_unicode_range_token)
        .collect();
    let Some(ranges) = ranges else {
        return false;
    };

    characters.into_iter().any(|character| {
        let codepoint = character as u32;
        ranges
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&codepoint))
    })
}

/// Return whether a character belongs to a CSS `unicode-range` descriptor.
pub fn font_face_unicode_range_contains(descriptor: &str, character: char) -> bool {
    font_face_unicode_range_matches_any(descriptor, std::iter::once(character))
}

/// Parse and match CSS Unicode range tokens.
///
/// Supports single codepoints, inclusive intervals, and trailing wildcards.
fn parse_unicode_range_token(token: &str) -> Option<(u32, u32)> {
    let token = token.trim();
    let value = token
        .strip_prefix("U+")
        .or_else(|| token.strip_prefix("u+"))?;

    if value.is_empty() {
        return None;
    }

    // An interval can contain two six-digit endpoints, so validate their
    // individual lengths after splitting rather than limiting the whole token.
    if let Some((start, end)) = value.split_once('-') {
        if start.is_empty() || end.is_empty() || start.len() > 6 || end.len() > 6 {
            return None;
        }

        let start = u32::from_str_radix(start, 16).ok()?;
        let end = u32::from_str_radix(end, 16).ok()?;

        if start > end || end > 0x10FFFF {
            return None;
        }

        return Some((start, end));
    }

    if value.len() > 6 {
        return None;
    }

    if let Some(wildcard_start) = value.find('?') {
        let prefix = &value[..wildcard_start];
        let wildcards = &value[wildcard_start..];

        if !wildcards.chars().all(|character| character == '?') || wildcards.len() > 5 {
            return None;
        }

        let prefix_value = if prefix.is_empty() {
            0
        } else {
            u32::from_str_radix(prefix, 16).ok()?
        };

        let multiplier = 16_u32.checked_pow(wildcards.len() as u32)?;
        let start = prefix_value.checked_mul(multiplier)?;
        let end = start.checked_add(multiplier - 1)?;

        if end > 0x10FFFF {
            return None;
        }

        return Some((start, end));
    }

    let codepoint = u32::from_str_radix(value, 16).ok()?;
    (codepoint <= 0x10FFFF).then_some((codepoint, codepoint))
}

fn unicode_range_contains(descriptor: &str, character: char) -> bool {
    let ranges: Option<Vec<_>> = descriptor
        .split(',')
        .map(parse_unicode_range_token)
        .collect();

    ranges.is_some_and(|ranges| {
        let codepoint = character as u32;
        ranges
            .iter()
            .any(|(start, end)| (*start..=*end).contains(&codepoint))
    })
}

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
    /// Vertical scroll position in document CSS pixels.
    pub viewport_scroll_y_px: f32,
    pub average_character_width_px: f32,
    pub line_height_px: f32,
    /// Base font size used to resolve font-relative CSS lengths.
    pub font_size_px: f32,
    /// Approximate font ascent from the baseline.
    pub font_ascent_px: f32,
    /// Approximate font descent below the baseline.
    pub font_descent_px: f32,
}

impl LayoutOptions {
    pub fn new(viewport_width_px: f32) -> Self {
        Self {
            viewport_width_px,
            viewport_height_px: None,
            viewport_scroll_y_px: 0.0,
            average_character_width_px: 8.0,
            line_height_px: 20.0,
            font_size_px: 16.0,
            font_ascent_px: 16.0,
            font_descent_px: 4.0,
        }
    }

    pub fn with_viewport_height(mut self, height_px: f32) -> Self {
        self.viewport_height_px = Some(height_px);
        self
    }

    /// Set the vertical scroll offset used for the viewport rectangle.
    ///
    /// The offset is clamped to zero here and to the document's maximum scroll
    /// position after layout has determined the document height.
    pub fn with_scroll_offset(mut self, scroll_y_px: f32) -> Self {
        self.viewport_scroll_y_px = if scroll_y_px.is_finite() {
            scroll_y_px.max(0.0)
        } else {
            0.0
        };
        self
    }

    pub fn with_text_metrics(
        mut self,
        average_character_width_px: f32,
        line_height_px: f32,
    ) -> Self {
        self.average_character_width_px = average_character_width_px;

        if line_height_px.is_finite()
            && line_height_px > 0.0
            && self.line_height_px.is_finite()
            && self.line_height_px > 0.0
        {
            let scale = line_height_px / self.line_height_px;
            self.font_ascent_px *= scale;
            self.font_descent_px *= scale;
        }

        self.line_height_px = line_height_px;
        self
    }

    /// Set the base font size used by CSS font-relative length resolution.
    pub fn with_font_size(mut self, font_size_px: f32) -> Self {
        if font_size_px.is_finite()
            && font_size_px > 0.0
            && self.font_size_px.is_finite()
            && self.font_size_px > 0.0
        {
            let scale = font_size_px / self.font_size_px;
            self.average_character_width_px *= scale;
            self.font_ascent_px *= scale;
            self.font_descent_px *= scale;
        }

        self.font_size_px = font_size_px;
        self
    }

    /// Set approximate font ascent and descent in CSS pixels.
    pub fn with_font_metrics(mut self, ascent_px: f32, descent_px: f32) -> Self {
        self.font_ascent_px = ascent_px;
        self.font_descent_px = descent_px;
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollContainer {
    pub node_index: usize,
    pub scrollport: Rect,
    pub content_height: f32,
    pub max_scroll_y: f32,
    pub content_width: f32,
    pub max_scroll_x: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LayoutTree {
    pub viewport: Rect,
    pub document_height: f32,
    boxes: HashMap<NodeId, LayoutBox>,
    fragments: Vec<LayoutFragment>,
    parent_ids: HashMap<NodeId, NodeId>,
}

impl LayoutTree {
    pub fn get(&self, id: NodeId) -> Option<&LayoutBox> {
        self.boxes.get(&id)
    }

    /// Return layout boxes belonging to the DOM ancestors of a node,
    /// ordered from the nearest ancestor outwards.
    pub fn ancestor_boxes(&self, id: NodeId) -> Vec<&LayoutBox> {
        let mut result = Vec::new();
        let mut current = self.parent_ids.get(&id).copied();

        while let Some(parent_id) = current {
            if let Some(layout_box) = self.boxes.get(&parent_id) {
                result.push(layout_box);
            }
            current = self.parent_ids.get(&parent_id).copied();
        }

        result
    }

    /// Calculate horizontal and vertical ranges of CSS scroll containers.
    pub fn scroll_containers(&self, styles: &ComputedStyles) -> Vec<ScrollContainer> {
        let mut result = Vec::new();

        for container in self.boxes.values() {
            if container.display.eq_ignore_ascii_case("inline") {
                continue;
            }

            let Some(style) = styles.get(container.node_id) else {
                continue;
            };

            let (overflow_x, overflow_y) = style.overflow_axes();

            let scrolls_x = matches!(overflow_x.as_str(), "auto" | "scroll" | "overlay");
            let scrolls_y = matches!(overflow_y.as_str(), "auto" | "scroll" | "overlay");

            if !scrolls_x && !scrolls_y {
                continue;
            }

            let mut content_right = container.padding_box.right();
            let mut content_bottom = container.padding_box.bottom();

            for descendant in self.boxes.values() {
                if descendant.node_id == container.node_id {
                    continue;
                }

                if scrolls_x
                    && self.descendant_contributes_to_scroll(
                        descendant.node_id,
                        container.node_id,
                        styles,
                        "overflow-x",
                    )
                {
                    let right = descendant.margin_box.right();
                    if right.is_finite() {
                        content_right = content_right.max(right);
                    }
                }

                if scrolls_y
                    && self.descendant_contributes_to_scroll(
                        descendant.node_id,
                        container.node_id,
                        styles,
                        "overflow-y",
                    )
                {
                    let bottom = descendant.margin_box.bottom();
                    if bottom.is_finite() {
                        content_bottom = content_bottom.max(bottom);
                    }
                }
            }

            for fragment in &self.fragments {
                if scrolls_x
                    && self.descendant_contributes_to_scroll(
                        fragment.node_id,
                        container.node_id,
                        styles,
                        "overflow-x",
                    )
                {
                    let right = fragment.rect.right();
                    if right.is_finite() {
                        content_right = content_right.max(right);
                    }
                }

                if scrolls_y
                    && self.descendant_contributes_to_scroll(
                        fragment.node_id,
                        container.node_id,
                        styles,
                        "overflow-y",
                    )
                {
                    let bottom = fragment.rect.bottom();
                    if bottom.is_finite() {
                        content_bottom = content_bottom.max(bottom);
                    }
                }
            }

            let content_width =
                (content_right - container.padding_box.x).max(container.padding_box.width);
            let content_height =
                (content_bottom - container.padding_box.y).max(container.padding_box.height);

            result.push(ScrollContainer {
                node_index: container.node_id.index(),
                scrollport: container.padding_box,
                content_width,
                content_height,
                max_scroll_x: (content_width - container.padding_box.width).max(0.0),
                max_scroll_y: (content_height - container.padding_box.height).max(0.0),
            });
        }

        result.sort_by_key(|item| item.node_index);
        result
    }

    fn descendant_contributes_to_scroll(
        &self,
        node_id: NodeId,
        container_id: NodeId,
        styles: &ComputedStyles,
        overflow_axis: &str,
    ) -> bool {
        let mut current = self.parent_ids.get(&node_id).copied();

        while let Some(ancestor_id) = current {
            if ancestor_id == container_id {
                return true;
            }

            if let Some(style) = styles.get(ancestor_id) {
                let (overflow_x, overflow_y) = style.overflow_axes();
                let overflow = match overflow_axis {
                    "overflow-x" => overflow_x,
                    "overflow-y" => overflow_y,
                    _ => "visible".to_owned(),
                };

                if matches!(
                    overflow.as_str(),
                    "hidden" | "clip" | "auto" | "scroll" | "overlay"
                ) {
                    return false;
                }
            }

            current = self.parent_ids.get(&ancestor_id).copied();
        }

        false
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
    layout_document_internal(document, styles, options, None, &[], &HashMap::new())
}

/// Calculate layout using real font advances and vertical metrics.
pub fn layout_document_with_font(
    document: &Document,
    styles: &ComputedStyles,
    options: LayoutOptions,
    font: &FontFace,
) -> LayoutTree {
    layout_document_internal(document, styles, options, Some(font), &[], &HashMap::new())
}

/// Calculate layout using CSS family, weight, and style matching against
/// loaded @font-face resources. The optional font is the final host fallback.
pub fn layout_document_with_fonts(
    document: &Document,
    styles: &ComputedStyles,
    options: LayoutOptions,
    fonts: &[LoadedFontFace],
    fallback: Option<&FontFace>,
) -> LayoutTree {
    layout_document_internal(document, styles, options, fallback, fonts, &HashMap::new())
}

/// Calculate layout using decoded image intrinsic dimensions.
pub fn layout_document_with_image_sizes(
    document: &Document,
    styles: &ComputedStyles,
    options: LayoutOptions,
    image_sizes: &HashMap<NodeId, (u32, u32)>,
) -> LayoutTree {
    layout_document_internal(document, styles, options, None, &[], image_sizes)
}

/// Calculate layout using web fonts and decoded image intrinsic dimensions.
pub fn layout_document_with_fonts_and_image_sizes(
    document: &Document,
    styles: &ComputedStyles,
    options: LayoutOptions,
    fonts: &[LoadedFontFace],
    fallback: Option<&FontFace>,
    image_sizes: &HashMap<NodeId, (u32, u32)>,
) -> LayoutTree {
    layout_document_internal(document, styles, options, fallback, fonts, image_sizes)
}

fn layout_document_internal<'a>(
    document: &'a Document,
    styles: &'a ComputedStyles,
    options: LayoutOptions,
    font: Option<&'a FontFace>,
    font_faces: &'a [LoadedFontFace],
    image_sizes: &'a HashMap<NodeId, (u32, u32)>,
) -> LayoutTree {
    let width = finite_positive(options.viewport_width_px, 800.0);
    let height = options
        .viewport_height_px
        .filter(|value| value.is_finite() && *value >= 0.0);

    let normalized = NormalizedOptions {
        viewport_height: height,
        character_width: finite_positive(options.average_character_width_px, 8.0),
        line_height: finite_positive(options.line_height_px, 20.0),
        font_size: finite_positive(options.font_size_px, 16.0),
        font_ascent: finite_nonnegative(options.font_ascent_px, 16.0),
        font_descent: finite_nonnegative(options.font_descent_px, 4.0),
    };

    let mut builder = LayoutBuilder {
        document,
        styles,
        font,
        font_faces,
        image_sizes,
        options: normalized,
        boxes: HashMap::new(),
        fragments: Vec::new(),
        fragment_line_y: Vec::new(),
        inline_box_lines: HashMap::new(),
    };

    let document_height = builder.layout_children(document.root(), 0.0, 0.0, width);

    // Keep parent links for every laid-out box and text node, including
    // intermediate DOM ancestors that do not have their own layout box.
    let layout_nodes = builder
        .boxes
        .keys()
        .copied()
        .chain(builder.fragments.iter().map(|fragment| fragment.node_id))
        .collect::<Vec<_>>();

    let mut parent_ids = HashMap::new();
    for mut current in layout_nodes {
        while let Some(node) = document.get(current) {
            let Some(parent_id) = node.parent() else {
                break;
            };

            parent_ids.entry(current).or_insert(parent_id);
            current = parent_id;
        }
    }

    let viewport_y = height
        .map(|viewport_height| {
            finite_nonnegative(options.viewport_scroll_y_px, 0.0)
                .min((document_height - viewport_height).max(0.0))
        })
        .unwrap_or(0.0);

    LayoutTree {
        viewport: Rect {
            x: 0.0,
            y: viewport_y,
            width,
            height: height.unwrap_or(document_height),
        },
        document_height,
        boxes: builder.boxes,
        fragments: builder.fragments,
        parent_ids,
    }
}

#[derive(Clone, Copy)]
struct NormalizedOptions {
    viewport_height: Option<f32>,
    character_width: f32,
    line_height: f32,
    font_size: f32,
    font_ascent: f32,
    font_descent: f32,
}

#[derive(Clone, Copy, Debug)]
struct ResolvedTextMetrics {
    line_height: f32,
    ascent: f32,
    descent: f32,
    baseline_offset: f32,
    font_scale: f32,
    font_size: f32,
}

impl ResolvedTextMetrics {
    fn new(line_height: f32, ascent: f32, descent: f32, font_scale: f32, font_size: f32) -> Self {
        let leading = line_height - ascent - descent;

        Self {
            line_height,
            ascent,
            descent,
            baseline_offset: ascent + leading * 0.5,
            font_scale,
            font_size,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct InlineBoxLineRects {
    line_y: f32,
    content: Rect,
    padding: Rect,
    border: Rect,
    margin: Rect,
}

struct LayoutBuilder<'a> {
    document: &'a Document,
    styles: &'a ComputedStyles,
    font: Option<&'a FontFace>,
    font_faces: &'a [LoadedFontFace],
    image_sizes: &'a HashMap<NodeId, (u32, u32)>,
    options: NormalizedOptions,
    boxes: HashMap<NodeId, LayoutBox>,
    fragments: Vec<LayoutFragment>,
    // Original line positions remain stable while vertical alignment changes
    // fragment coordinates.
    fragment_line_y: Vec<f32>,
    inline_box_lines: HashMap<NodeId, Vec<InlineBoxLineRects>>,
}

impl<'a> LayoutBuilder<'a> {
    fn style(&self, id: NodeId) -> ComputedStyle {
        self.styles.get(id).cloned().unwrap_or_default()
    }

    fn inherited_font_property(&self, id: NodeId, property: &str) -> Option<String> {
        let mut current = Some(id);

        while let Some(node_id) = current {
            let Some(node) = self.document.get(node_id) else {
                break;
            };
            let parent = node.parent();

            if node.element().is_some() {
                if let Some(value) = self.style(node_id).get(property) {
                    match value.trim().to_ascii_lowercase().as_str() {
                        "inherit" | "unset" => {
                            current = parent;
                            continue;
                        }
                        "initial" => return None,
                        _ => return Some(value.trim().to_owned()),
                    }
                }
            }

            current = parent;
        }

        None
    }

    fn fonts_for_node(&self, id: NodeId) -> Vec<&'a LoadedFontFace> {
        let Some(families) = self.inherited_font_property(id, "font-family") else {
            return Vec::new();
        };

        let weight = self
            .inherited_font_property(id, "font-weight")
            .unwrap_or_else(|| "normal".to_owned());
        let style = self
            .inherited_font_property(id, "font-style")
            .unwrap_or_else(|| "normal".to_owned());

        let requested_weight = css_font_weight(&weight);
        let requested_style = css_font_style(&style);
        let mut fonts: Vec<&'a LoadedFontFace> = Vec::new();

        // Keep CSS family order. Within each family, sort every face using
        // CSS style and directional weight matching. Keeping all faces allows
        // unicode-range subsets to combine into a composite font.
        for family in parse_font_family_list(&families) {
            let mut candidates: Vec<RankedFontFace<'a>> = self
                .font_faces
                .iter()
                .enumerate()
                .filter(|(_, candidate)| candidate.family.eq_ignore_ascii_case(&family))
                .filter_map(|(index, candidate)| {
                    let range = css_font_weight_range(&candidate.weight)?;
                    let style_rank =
                        font_style_match_rank(requested_style, css_font_style(&candidate.style));
                    let (weight_group, weight_distance) =
                        font_weight_match_rank(requested_weight, range);

                    Some((
                        (
                            style_rank,
                            weight_group,
                            weight_distance,
                            font_face_declaration_rank(index),
                        ),
                        candidate,
                    ))
                })
                .collect();

            candidates.sort_by_key(|(rank, _)| *rank);

            for (_, candidate) in candidates {
                if !fonts
                    .iter()
                    .any(|existing| std::ptr::eq(*existing, candidate))
                {
                    fonts.push(candidate);
                }
            }
        }

        fonts
    }

    fn font_size_for_node(&self, id: NodeId) -> f32 {
        let mut ancestors = Vec::new();
        let mut current = Some(id);

        while let Some(node_id) = current {
            let Some(node) = self.document.get(node_id) else {
                break;
            };

            if node.element().is_some() {
                ancestors.push(node_id);
            }

            current = node.parent();
        }

        let mut font_size = self.options.font_size;

        for node_id in ancestors.iter().rev() {
            let style = self.style(*node_id);

            let Some(value) = style.get("font-size") else {
                continue;
            };

            match value.trim().to_ascii_lowercase().as_str() {
                "inherit" | "unset" => {}
                "initial" => font_size = self.options.font_size,
                value => {
                    if let Some(resolved) =
                        parse_css_length(value, font_size, self.options.font_size)
                    {
                        if resolved > 0.0 {
                            font_size = resolved;
                        }
                    }
                }
            }
        }

        font_size
    }

    /// Returns the inherited line-height and the element where it was
    /// declared. Length values are computed at that declaration element.
    fn line_height_value_for_node(&self, id: NodeId) -> (String, Option<NodeId>) {
        let mut current = Some(id);

        while let Some(node_id) = current {
            let Some(node) = self.document.get(node_id) else {
                break;
            };

            if node.element().is_some() {
                let style = self.style(node_id);

                if let Some(value) = style.get("line-height") {
                    let normalized = value.trim().to_ascii_lowercase();

                    match normalized.as_str() {
                        "inherit" | "unset" => {
                            current = node.parent();
                            continue;
                        }
                        "initial" => return ("normal".to_owned(), Some(node_id)),
                        _ => return (normalized, Some(node_id)),
                    }
                }
            }

            current = node.parent();
        }

        ("normal".to_owned(), None)
    }

    fn text_metrics_for_node(&self, id: NodeId) -> ResolvedTextMetrics {
        let font_size = self.font_size_for_node(id);
        let font_scale = font_size / self.options.font_size;

        let font_metrics = self
            .fonts_for_node(id)
            .first()
            .map(|font| font.face.metrics_at_size(font_size))
            .or_else(|| self.font.map(|font| font.metrics_at_size(font_size)));

        let ascent = font_metrics
            .map(|metrics| metrics.ascent_px)
            .unwrap_or(self.options.font_ascent * font_scale);

        let descent = font_metrics
            .map(|metrics| metrics.descent_px)
            .unwrap_or(self.options.font_descent * font_scale);

        let line_gap = font_metrics
            .map(|metrics| metrics.line_gap_px)
            .unwrap_or(0.0);

        let font_line_height = (ascent + descent + line_gap).max(ascent + descent);

        let normal_line_height = if font_metrics.is_some() {
            font_line_height
        } else {
            (self.options.line_height * font_scale).max(ascent + descent)
        };

        let (specified, owner) = self.line_height_value_for_node(id);
        let normalized = specified.trim().to_ascii_lowercase();

        let line_height = if normalized == "normal" {
            normal_line_height
        } else if let Ok(multiplier) = normalized.parse::<f32>() {
            // Unitless values inherit as multipliers, not computed lengths.
            if multiplier.is_finite() && multiplier >= 0.0 {
                font_size * multiplier
            } else {
                normal_line_height
            }
        } else {
            // Length and percentage values inherit as absolute computed values.
            let declaration_font_size = owner
                .map(|node_id| self.font_size_for_node(node_id))
                .unwrap_or(font_size);

            parse_css_length(&normalized, declaration_font_size, self.options.font_size)
                .unwrap_or(normal_line_height)
        };

        ResolvedTextMetrics::new(line_height, ascent, descent, font_scale, font_size)
    }

    fn white_space_for_node(&self, id: NodeId) -> WhiteSpaceMode {
        let mut current = Some(id);

        while let Some(node_id) = current {
            let Some(node) = self.document.get(node_id) else {
                break;
            };
            let parent = node.parent();

            if node.element().is_some() {
                let style = self.style(node_id);
                if let Some(value) = style.get("white-space") {
                    match value.trim().to_ascii_lowercase().as_str() {
                        "normal" => return WhiteSpaceMode::Normal,
                        "nowrap" => return WhiteSpaceMode::NoWrap,
                        "pre" => return WhiteSpaceMode::Pre,
                        "pre-wrap" => return WhiteSpaceMode::PreWrap,
                        "initial" => return WhiteSpaceMode::Normal,
                        // white-space is inherited; unset and inherit both
                        // continue the search through the ancestor chain.
                        "inherit" | "unset" => {}
                        _ => {}
                    }
                }
            }

            current = parent;
        }

        WhiteSpaceMode::Normal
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
                        cursor_y +=
                            self.layout_inline_nodes(parent_id, &inline_nodes, x, cursor_y, width);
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

        cursor_y += self.layout_inline_nodes(parent_id, &inline_nodes, x, cursor_y, width);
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

        // Images, videos, and canvases are replaced elements: their
        // dimensions come from CSS, HTML attributes, or intrinsic dimensions.
        let image_dimensions = self
            .document
            .get(id)
            .and_then(|node| node.element())
            .filter(|element| {
                element.tag_name.eq_ignore_ascii_case("img")
                    || element.tag_name.eq_ignore_ascii_case("video")
                    || element.tag_name.eq_ignore_ascii_case("canvas")
            })
            .map(|element| {
                self.replaced_content_size(
                    id,
                    element,
                    available_width,
                    self.options.viewport_height.unwrap_or(0.0),
                )
            });

        let mut margin = edges_from_style(&style, "margin", "margin", available_width, true);
        let margin_left_auto = margin_side_is_auto(&style, "left", available_width);
        let margin_right_auto = margin_side_is_auto(&style, "right", available_width);
        let padding = edges_from_style(&style, "padding", "padding", available_width, false);
        let border = edges_from_style(&style, "border-width", "border", available_width, false);

        let horizontal_decoration = padding.horizontal() + border.horizontal();
        let vertical_decoration = padding.vertical() + border.vertical();
        let border_y = flow_y + margin.top;

        let border_sizing = style
            .get("box-sizing")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("border-box"));

        let image_width = image_dimensions.map(|(width, _)| {
            if border_sizing {
                width + horizontal_decoration
            } else {
                width
            }
        });

        let specified_width = image_width.or_else(|| {
            style
                .get("width")
                .and_then(|value| parse_length(value, available_width))
        });

        let constraint_to_content_width = |value: f32| {
            if border_sizing {
                (value - horizontal_decoration).max(0.0)
            } else {
                value
            }
        };
        let min_width = style
            .get("min-width")
            .and_then(|value| parse_length(value, available_width))
            .map(constraint_to_content_width);
        let max_width = style
            .get("max-width")
            .and_then(|value| parse_length(value, available_width))
            .map(constraint_to_content_width);

        let mut content_width = match specified_width {
            Some(value) if border_sizing => value - horizontal_decoration,
            Some(value) => value,
            None => available_width - margin.horizontal() - horizontal_decoration,
        }
        .max(0.0);

        if let Some(max_width) = max_width {
            content_width = content_width.min(max_width);
        }
        // CSS sizing gives min-width precedence when it exceeds max-width.
        if let Some(min_width) = min_width {
            content_width = content_width.max(min_width);
        }

        // Resolve auto horizontal margins after width constraints are applied.
        // In this initial block-flow model, negative free space leaves auto
        // margins at zero and the box overflows its containing block.
        let free_space =
            available_width - content_width - horizontal_decoration - margin.left - margin.right;
        if free_space > 0.0 {
            match (margin_left_auto, margin_right_auto) {
                (true, true) => {
                    margin.left = free_space / 2.0;
                    margin.right = free_space / 2.0;
                }
                (true, false) => margin.left = free_space,
                (false, true) => margin.right = free_space,
                (false, false) => {}
            }
        }

        let border_x = containing_x + margin.left;
        let content_x = border_x + border.left + padding.left;
        let content_y = border_y + border.top + padding.top;

        let auto_height = if image_dimensions.is_some() {
            0.0
        } else {
            self.layout_children(id, content_x, content_y, content_width)
        };

        let image_height = image_dimensions.map(|(_, height)| {
            if border_sizing {
                height + vertical_decoration
            } else {
                height
            }
        });

        let specified_height = image_height.or_else(|| {
            style.get("height").and_then(|value| {
                if value.trim().ends_with('%') {
                    self.options
                        .viewport_height
                        .and_then(|height| parse_length(value, height))
                } else {
                    parse_length(value, 0.0)
                }
            })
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

    fn layout_inline_nodes(
        &mut self,
        parent_id: NodeId,
        ids: &[NodeId],
        x: f32,
        y: f32,
        width: f32,
    ) -> f32 {
        if ids.is_empty() {
            return 0.0;
        }

        let line_metrics = self.text_metrics_for_node(parent_id);

        let mut cursor = InlineCursor::new(
            x,
            y,
            width,
            self.options.character_width,
            line_metrics,
            self.fonts_for_node(parent_id),
            self.font,
        );

        let mut inline_fragments = Vec::new();

        for id in ids {
            inline_fragments.extend(self.layout_inline_node(*id, &mut cursor, 0));
        }

        let base_height = cursor.height();
        let extra_height = self.expand_inline_lines(&mut inline_fragments, cursor.metrics);

        base_height + extra_height
    }

    fn layout_inline_node(
        &mut self,
        id: NodeId,
        cursor: &mut InlineCursor<'a>,
        depth: usize,
    ) -> Vec<InlineFragment> {
        if depth >= 64 {
            return Vec::new();
        }

        let Some(kind) = self.document.get(id).map(|node| node.kind().clone()) else {
            return Vec::new();
        };

        match kind {
            NodeKind::Text(text) => {
                let start = self.fragments.len();
                let text_metrics = self.text_metrics_for_node(id);
                cursor.set_fonts(self.fonts_for_node(id));

                cursor.place_text(
                    id,
                    &text,
                    self.white_space_for_node(id),
                    text_metrics,
                    &mut self.fragments,
                );

                self.fragment_line_y
                    .extend(self.fragments[start..].iter().map(|fragment| {
                        fragment.rect.y + text_metrics.baseline_offset
                            - cursor.metrics.baseline_offset
                    }));

                let inline_fragments = self.fragments[start..]
                    .iter()
                    .filter(|fragment| fragment.node_id == id)
                    .map(|fragment| InlineFragment {
                        rect: fragment.rect,
                        line_y: fragment.rect.y + text_metrics.baseline_offset
                            - cursor.metrics.baseline_offset,
                    })
                    .collect::<Vec<_>>();

                if !inline_fragments.is_empty() {
                    let rects = inline_fragments
                        .iter()
                        .map(|fragment| fragment.rect)
                        .collect();
                    let line_ys = inline_fragments
                        .iter()
                        .map(|fragment| fragment.line_y)
                        .collect();
                    self.insert_inline_box(id, "inline", rects, line_ys);
                }

                inline_fragments
            }
            NodeKind::Element(element) => {
                let display = self.display(id);
                if display == "none" {
                    return Vec::new();
                }

                let tag_name = element.tag_name.to_ascii_lowercase();
                let has_no_children = self
                    .document
                    .get(id)
                    .is_some_and(|node| node.children().is_empty());

                if matches!(tag_name.as_str(), "img" | "video" | "canvas") {
                    return self.layout_atomic_replaced(id, &element, cursor);
                }

                if tag_name == "input"
                    || tag_name == "textarea"
                    || (tag_name == "button" && has_no_children)
                {
                    return self.layout_atomic_control(id, &element, cursor);
                }

                if element.tag_name.eq_ignore_ascii_case("br") {
                    let line_y = cursor.y;
                    let rect = cursor.hard_break(id, &mut self.fragments);
                    self.fragment_line_y.push(line_y);
                    self.insert_inline_box(id, &display, vec![rect], vec![line_y]);
                    return vec![InlineFragment { rect, line_y }];
                }

                // Block descendants split the inline run and resume it
                // below the block's own flow position.
                if is_block_display(&display) {
                    let block_y = cursor.block_start_y();
                    let block_height = self.layout_block(id, cursor.start_x, block_y, cursor.width);
                    cursor.resume_after_block(block_y + block_height);
                    return Vec::new();
                }

                let style = self.style(id);
                let margin = edges_from_style(&style, "margin", "margin", cursor.width, true);
                let padding = edges_from_style(&style, "padding", "padding", cursor.width, false);
                let border =
                    edges_from_style(&style, "border-width", "border", cursor.width, false);

                // Inline start edges consume horizontal space before the
                // element's children are positioned.
                cursor.advance_inline_start(margin.left + border.left + padding.left);

                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                let mut child_fragments = Vec::new();
                for child in children {
                    child_fragments.extend(self.layout_inline_node(child, cursor, depth + 1));
                }

                let vertical_align = self.vertical_align_value_for_node(id);
                let vertical_offset = inline_vertical_alignment_offset(
                    &vertical_align,
                    &child_fragments,
                    &margin,
                    &padding,
                    &border,
                    cursor.metrics,
                );
                self.apply_inline_vertical_offset(id, &mut child_fragments, vertical_offset);

                let border_fragments = self.insert_decorated_inline_box(
                    id,
                    &display,
                    child_fragments,
                    margin,
                    padding,
                    border,
                );

                // Inline end edges consume space after the final child.
                cursor.advance_inline_end(margin.right + border.right + padding.right);

                border_fragments
            }
            NodeKind::DocumentFragment => {
                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                let mut fragments = Vec::new();
                for child in children {
                    fragments.extend(self.layout_inline_node(child, cursor, depth + 1));
                }

                fragments
            }
            NodeKind::Document
            | NodeKind::DocumentType { .. }
            | NodeKind::Comment(_)
            | NodeKind::ProcessingInstruction { .. } => Vec::new(),
        }
    }

    fn layout_atomic_control(
        &mut self,
        id: NodeId,
        element: &katz_dom::ElementData,
        cursor: &mut InlineCursor<'a>,
    ) -> Vec<InlineFragment> {
        let tag = element.tag_name.to_ascii_lowercase();

        let attribute = |name: &str| {
            element
                .attributes
                .iter()
                .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
                .map(|attribute| attribute.value.as_str())
        };

        let input_type = if tag == "button" {
            "button".to_owned()
        } else {
            attribute("type")
                .unwrap_or("text")
                .trim()
                .to_ascii_lowercase()
        };

        if input_type == "hidden" {
            return Vec::new();
        }

        let checkable = matches!(input_type.as_str(), "checkbox" | "radio");
        let button_like = tag == "button"
            || matches!(input_type.as_str(), "button" | "submit" | "reset" | "file");

        let text_input = !matches!(
            input_type.as_str(),
            "checkbox" | "radio" | "range" | "color" | "file" | "image" | "hidden"
        );

        let mut label =
            attribute("value")
                .map(str::to_owned)
                .unwrap_or_else(|| match input_type.as_str() {
                    "submit" => "Submit".to_owned(),
                    "reset" => "Reset".to_owned(),
                    "file" => "Choose File".to_owned(),
                    _ => String::new(),
                });

        if tag == "textarea" {
            label.clear();
            if let Some(node) = self.document.get(id) {
                for child in node.children() {
                    if let Some(NodeKind::Text(text)) =
                        self.document.get(*child).map(|node| node.kind())
                    {
                        label.push_str(text);
                    }
                }
            }
        }

        // Never paint a password value as readable text.
        if input_type == "password" {
            label = "•".repeat(label.chars().count());
        }

        let glyph_width = cursor.advance_for('0', cursor.metrics).max(1.0);
        let size_attribute = if tag == "textarea" { "cols" } else { "size" };
        let size = attribute(size_attribute)
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map(|value| value.clamp(1, 100))
            .unwrap_or(20);

        let label_width = label
            .chars()
            .map(|character| cursor.advance_for(character, cursor.metrics))
            .sum::<f32>();

        let default_width = match input_type.as_str() {
            "checkbox" | "radio" => 13.0,
            "range" => 129.0,
            "color" => 50.0,
            "image" => 50.0,
            "file" => 96.0,
            "button" | "submit" | "reset" => (label_width + 16.0).max(48.0),
            _ => glyph_width * size as f32,
        };

        let default_height = if tag == "textarea" {
            let rows = attribute("rows")
                .and_then(|value| value.trim().parse::<usize>().ok())
                .map(|value| value.clamp(1, 100))
                .unwrap_or(2);
            cursor.metrics.line_height * rows as f32 + 4.0
        } else {
            match input_type.as_str() {
                "checkbox" | "radio" => 13.0,
                "range" => 16.0,
                "color" => 27.0,
                "image" => 25.0,
                _ => 21.0,
            }
        };

        let style = self.style(id);
        let content_width = style
            .get("width")
            .and_then(|value| parse_length(value, cursor.width))
            .unwrap_or(default_width)
            .max(0.0);

        let content_height = style
            .get("height")
            .and_then(|value| parse_length(value, cursor.metrics.line_height))
            .unwrap_or(default_height)
            .max(0.0);

        let margin = edges_from_style(&style, "margin", "margin", cursor.width, true);
        let padding = edges_from_style(&style, "padding", "padding", cursor.width, false);
        let border = edges_from_style(&style, "border-width", "border", cursor.width, false);

        let trailing_width = padding.right + border.right + margin.right;

        cursor.advance_inline_start(margin.left + border.left + padding.left);

        let control_fragment = cursor.place_atomic(content_width, trailing_width, content_height);

        let content_rect = control_fragment.rect;
        let line_y = control_fragment.line_y;

        let painted_value = if button_like || text_input {
            label
        } else if checkable && attribute("checked").is_some() {
            if input_type == "radio" {
                "●".to_owned()
            } else {
                "✓".to_owned()
            }
        } else {
            String::new()
        };

        if !painted_value.is_empty() && content_width > 2.0 && content_height > 0.0 {
            let maximum_text_width = (content_width - 8.0).max(0.0);
            let mut visible_text = String::new();
            let mut visible_text_width = 0.0;

            for character in painted_value.chars() {
                let advance = cursor.advance_for(character, cursor.metrics);
                if visible_text_width + advance > maximum_text_width {
                    break;
                }
                visible_text.push(character);
                visible_text_width += advance;
            }

            if !visible_text.is_empty() {
                let centered = button_like || checkable;
                let text_x = if centered {
                    content_rect.x + (content_width - visible_text_width) * 0.5
                } else {
                    content_rect.x + 4.0
                };

                let text_height = cursor.metrics.line_height.min(content_height);
                let text_y = content_rect.y + ((content_height - text_height) * 0.5).max(0.0);

                self.fragments.push(LayoutFragment {
                    node_id: id,
                    rect: Rect {
                        x: text_x,
                        y: text_y,
                        width: visible_text_width,
                        height: text_height,
                    },
                    text: visible_text,
                });
                self.fragment_line_y.push(line_y);
            }
        }

        let border_fragments = self.insert_decorated_inline_box(
            id,
            "inline-block",
            vec![control_fragment],
            margin,
            padding,
            border,
        );

        cursor.advance_inline_end(trailing_width);
        border_fragments
    }

    fn replaced_content_size(
        &self,
        id: NodeId,
        element: &katz_dom::ElementData,
        width_basis: f32,
        height_basis: f32,
    ) -> (f32, f32) {
        let attribute = |name: &str| {
            element
                .attributes
                .iter()
                .find(|attribute| attribute.name.eq_ignore_ascii_case(name))
                .map(|attribute| attribute.value.as_str())
        };

        let html_dimension = |name: &str| {
            attribute(name)
                .and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|value| *value > 0)
                .map(|value| value as f32)
        };

        let intrinsic = self
            .image_sizes
            .get(&id)
            .copied()
            .filter(|(width, height)| *width > 0 && *height > 0)
            .map(|(width, height)| (width as f32, height as f32))
            .unwrap_or((300.0, 150.0));

        let style = self.style(id);

        let explicit_width = style
            .get("width")
            .and_then(|value| parse_length(value, width_basis))
            .or_else(|| html_dimension("width"))
            .filter(|value| value.is_finite() && *value >= 0.0);

        let explicit_height = style
            .get("height")
            .and_then(|value| {
                if value.trim().ends_with('%') && height_basis <= 0.0 {
                    None
                } else {
                    parse_length(value, height_basis)
                }
            })
            .or_else(|| html_dimension("height"))
            .filter(|value| value.is_finite() && *value >= 0.0);

        let aspect_ratio = intrinsic.0 / intrinsic.1;

        let (width, height) = match (explicit_width, explicit_height) {
            (Some(width), Some(height)) => (width, height),
            (Some(width), None) => (width, width / aspect_ratio),
            (None, Some(height)) => (height * aspect_ratio, height),
            (None, None) => intrinsic,
        };

        let width = if width.is_finite() && width >= 0.0 {
            width.min(16_384.0)
        } else {
            300.0
        };

        let height = if height.is_finite() && height >= 0.0 {
            height.min(16_384.0)
        } else {
            150.0
        };

        (width, height)
    }

    fn layout_atomic_replaced(
        &mut self,
        id: NodeId,
        element: &katz_dom::ElementData,
        cursor: &mut InlineCursor<'a>,
    ) -> Vec<InlineFragment> {
        let style = self.style(id);
        let (content_width, content_height) =
            self.replaced_content_size(id, element, cursor.width, cursor.metrics.line_height);

        let margin = edges_from_style(&style, "margin", "margin", cursor.width, true);
        let padding = edges_from_style(&style, "padding", "padding", cursor.width, false);
        let border = edges_from_style(&style, "border-width", "border", cursor.width, false);

        let trailing_width = padding.right + border.right + margin.right;

        cursor.advance_inline_start(margin.left + border.left + padding.left);

        let image_fragment = cursor.place_atomic(content_width, trailing_width, content_height);

        let border_fragments = self.insert_decorated_inline_box(
            id,
            "inline-block",
            vec![image_fragment],
            margin,
            padding,
            border,
        );

        cursor.advance_inline_end(trailing_width);
        border_fragments
    }

    fn expand_inline_lines(
        &mut self,
        fragments: &mut [InlineFragment],
        line_metrics: ResolvedTextMetrics,
    ) -> f32 {
        if fragments.is_empty() {
            return 0.0;
        }

        debug_assert_eq!(
            self.fragments.len(),
            self.fragment_line_y.len(),
            "every layout fragment must retain its original line position"
        );

        let mut lines = group_inline_fragments_by_line(fragments);
        lines.sort_by(|left, right| left.0.total_cmp(&right.0));

        let base_ascent = line_metrics.baseline_offset;
        let base_descent = line_metrics.line_height - line_metrics.baseline_offset;

        let mut adjustments = Vec::with_capacity(lines.len());

        for (line_y, bounds) in lines {
            let baseline = line_y + line_metrics.baseline_offset;
            let ascent = (baseline - bounds.y).max(base_ascent);
            let descent = (bounds.bottom() - baseline).max(base_descent);
            let extra = (ascent + descent - line_metrics.line_height).max(0.0);

            adjustments.push((line_y, extra));
        }

        let mut total_extra = 0.0;

        for (original_line_y, extra) in adjustments {
            if extra <= 0.001 {
                continue;
            }

            // Earlier expansions have already moved this line and everything
            // below it. The original line key therefore needs the accumulated
            // previous expansion to find its current position.
            let current_line_y = original_line_y + total_extra;
            let next_line_y = current_line_y + line_metrics.line_height;

            // Shift actual text fragments belonging to later lines.
            for (fragment, line_y) in self
                .fragments
                .iter_mut()
                .zip(self.fragment_line_y.iter_mut())
            {
                if *line_y > current_line_y + 0.001 {
                    fragment.rect.y += extra;
                    *line_y += extra;
                }
            }

            // Shift each saved inline-box layer independently. This preserves
            // the geometry of wrapped inline boxes across expanded lines.
            for line_rects in self.inline_box_lines.values_mut() {
                for line in line_rects {
                    if line.line_y > current_line_y + 0.001 {
                        line.content.y += extra;
                        line.padding.y += extra;
                        line.border.y += extra;
                        line.margin.y += extra;
                        line.line_y += extra;
                    }
                }
            }

            // Block boxes laid out after the current line also move down.
            // Inline boxes are rebuilt from their per-line records below.
            let inline_box_lines = &self.inline_box_lines;
            for (node_id, layout) in &mut self.boxes {
                if !inline_box_lines.contains_key(node_id)
                    && layout.margin_box.y >= next_line_y - 0.001
                {
                    shift_layout_box_vertically(layout, extra);
                }
            }

            // Keep the top-level inline fragments returned by recursive
            // layout in the same coordinate system as the saved geometry.
            for fragment in fragments.iter_mut() {
                if fragment.line_y > current_line_y + 0.001 {
                    fragment.rect.y += extra;
                    fragment.line_y += extra;
                }
            }

            // Recompute aggregate boxes after shifting individual fragments.
            let updates = self
                .inline_box_lines
                .iter()
                .map(|(node_id, line_rects)| (*node_id, line_rects.clone()))
                .collect::<Vec<_>>();

            for (node_id, line_rects) in updates {
                if let Some(layout) = self.boxes.get_mut(&node_id) {
                    refresh_inline_layout_box(layout, &line_rects);
                }
            }

            total_extra += extra;
        }

        total_extra
    }

    fn vertical_align_value_for_node(&self, id: NodeId) -> String {
        let mut current = Some(id);

        while let Some(node_id) = current {
            let Some(node) = self.document.get(node_id) else {
                break;
            };

            let style = self.style(node_id);
            if let Some(value) = style.get("vertical-align") {
                let value = value.trim();

                if value.eq_ignore_ascii_case("inherit") {
                    current = node.parent();
                    continue;
                }

                if value.eq_ignore_ascii_case("initial") || value.eq_ignore_ascii_case("unset") {
                    return "baseline".to_owned();
                }

                return value.to_ascii_lowercase();
            }

            // vertical-align is not inherited by default.
            return "baseline".to_owned();
        }

        "baseline".to_owned()
    }

    fn collect_inline_descendant_ids(&self, id: NodeId, output: &mut Vec<NodeId>, depth: usize) {
        if depth >= 64 {
            return;
        }

        let Some(kind) = self.document.get(id).map(|node| node.kind().clone()) else {
            return;
        };

        match kind {
            NodeKind::Text(_) => output.push(id),
            NodeKind::DocumentFragment => {
                output.push(id);

                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                for child in children {
                    self.collect_inline_descendant_ids(child, output, depth + 1);
                }
            }
            NodeKind::Element(_) => {
                let display = self.display(id);
                if display == "none" || is_block_display(&display) {
                    // A block descendant starts a separate flow and must not
                    // move with the surrounding inline fragment.
                    return;
                }

                output.push(id);

                let children = self
                    .document
                    .get(id)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                for child in children {
                    self.collect_inline_descendant_ids(child, output, depth + 1);
                }
            }
            NodeKind::Document
            | NodeKind::DocumentType { .. }
            | NodeKind::Comment(_)
            | NodeKind::ProcessingInstruction { .. } => {}
        }
    }

    fn apply_inline_vertical_offset(
        &mut self,
        id: NodeId,
        inline_fragments: &mut [InlineFragment],
        offset: f32,
    ) {
        if !offset.is_finite() || offset.abs() < 0.001 {
            return;
        }

        // Preserve the original line_y so enclosing inline boxes still group
        // fragments by their unshifted line.
        for fragment in inline_fragments.iter_mut() {
            fragment.rect.y += offset;
        }

        let children = self
            .document
            .get(id)
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        let mut descendants = Vec::new();
        for child in children {
            self.collect_inline_descendant_ids(child, &mut descendants, 0);
        }

        // Shift the actual text fragments, not just the temporary inline
        // geometry returned to the parent.
        for fragment in &mut self.fragments {
            if descendants.contains(&fragment.node_id) {
                fragment.rect.y += offset;
            }
        }

        // Keep every already-created descendant LayoutBox in sync with its
        // shifted text and inline fragments.
        for descendant_id in descendants {
            if let Some(lines) = self.inline_box_lines.get_mut(&descendant_id) {
                for line in lines {
                    line.content.y += offset;
                    line.padding.y += offset;
                    line.border.y += offset;
                    line.margin.y += offset;
                }
            }

            if let Some(layout) = self.boxes.get_mut(&descendant_id) {
                shift_layout_box_vertically(layout, offset);
            }
        }
    }

    fn insert_decorated_inline_box(
        &mut self,
        id: NodeId,
        display: &str,
        child_fragments: Vec<InlineFragment>,
        margin: Edges,
        padding: Edges,
        border: Edges,
    ) -> Vec<InlineFragment> {
        let lines = group_inline_fragments_by_line(&child_fragments);
        if lines.is_empty() {
            return Vec::new();
        }

        let last_line = lines.len() - 1;
        let mut content_rects = Vec::with_capacity(lines.len());
        let mut padding_rects = Vec::with_capacity(lines.len());
        let mut border_rects = Vec::with_capacity(lines.len());
        let mut margin_rects = Vec::with_capacity(lines.len());
        let mut output_fragments = Vec::with_capacity(lines.len());
        let mut line_rects = Vec::with_capacity(lines.len());

        for (index, (line_y, content)) in lines.iter().enumerate() {
            let first_line = index == 0;
            let final_line = index == last_line;

            let padding_left = if first_line { padding.left } else { 0.0 };
            let padding_right = if final_line { padding.right } else { 0.0 };

            let padding_box = Rect {
                x: content.x - padding_left,
                y: content.y - padding.top,
                width: content.width + padding_left + padding_right,
                height: content.height + padding.vertical(),
            };

            let border_left = if first_line { border.left } else { 0.0 };
            let border_right = if final_line { border.right } else { 0.0 };

            let border_box = Rect {
                x: padding_box.x - border_left,
                y: padding_box.y - border.top,
                width: padding_box.width + border_left + border_right,
                height: padding_box.height + border.vertical(),
            };

            let margin_left = if first_line { margin.left } else { 0.0 };
            let margin_right = if final_line { margin.right } else { 0.0 };
            let margin_top = if first_line { margin.top } else { 0.0 };
            let margin_bottom = if final_line { margin.bottom } else { 0.0 };

            let margin_box = Rect {
                x: border_box.x - margin_left,
                y: border_box.y - margin_top,
                width: border_box.width + margin_left + margin_right,
                height: border_box.height + margin_top + margin_bottom,
            };

            content_rects.push(*content);
            padding_rects.push(padding_box);
            border_rects.push(border_box);
            margin_rects.push(margin_box);
            line_rects.push(InlineBoxLineRects {
                line_y: *line_y,
                content: *content,
                padding: padding_box,
                border: border_box,
                margin: margin_box,
            });
            output_fragments.push(InlineFragment {
                rect: border_box,
                line_y: *line_y,
            });
        }

        let Some(content_box) = union_rects(&content_rects) else {
            return Vec::new();
        };
        let Some(padding_box) = union_rects(&padding_rects) else {
            return Vec::new();
        };
        let Some(border_box) = union_rects(&border_rects) else {
            return Vec::new();
        };
        let Some(margin_box) = union_rects(&margin_rects) else {
            return Vec::new();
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
                margin_box,
                border_box,
                padding_box,
                content_box,
                margin,
                padding,
                border,
                visible,
                fragments: border_rects,
            },
        );

        self.inline_box_lines.insert(id, line_rects);

        output_fragments
    }

    fn insert_inline_box(
        &mut self,
        id: NodeId,
        display: &str,
        rects: Vec<Rect>,
        line_ys: Vec<f32>,
    ) {
        let Some(bounds) = union_rects(&rects) else {
            return;
        };

        if rects.len() != line_ys.len() {
            return;
        }

        let visible = !matches!(
            self.style(id)
                .visibility()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "hidden" | "collapse"
        );

        let line_rects = rects
            .iter()
            .copied()
            .zip(line_ys.iter().copied())
            .map(|(rect, line_y)| InlineBoxLineRects {
                line_y,
                content: rect,
                padding: rect,
                border: rect,
                margin: rect,
            })
            .collect();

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

        self.inline_box_lines.insert(id, line_rects);
    }
}

#[derive(Clone, Copy, Debug)]
struct InlineFragment {
    rect: Rect,
    /// The un-decorated line position, retained when child decorations
    /// extend the visible fragment above or below the text line.
    line_y: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WhiteSpaceMode {
    Normal,
    NoWrap,
    Pre,
    PreWrap,
}

struct InlineCursor<'font> {
    fonts: Vec<&'font LoadedFontFace>,
    fallback_font: Option<&'font FontFace>,
    start_x: f32,
    start_y: f32,
    x: f32,
    y: f32,
    width: f32,
    character_width: f32,
    line_height: f32,
    metrics: ResolvedTextMetrics,
    line_has_content: bool,
    has_output: bool,
    pending_space: bool,
    pending_space_width: f32,
}

impl<'font> InlineCursor<'font> {
    fn new(
        x: f32,
        y: f32,
        width: f32,
        character_width: f32,
        metrics: ResolvedTextMetrics,
        fonts: Vec<&'font LoadedFontFace>,
        fallback_font: Option<&'font FontFace>,
    ) -> Self {
        Self {
            fonts,
            fallback_font,
            start_x: x,
            start_y: y,
            x,
            y,
            width: width.max(1.0),
            character_width,
            line_height: metrics.line_height,
            metrics,
            line_has_content: false,
            has_output: false,
            pending_space: false,
            pending_space_width: 0.0,
        }
    }

    fn set_fonts(&mut self, fonts: Vec<&'font LoadedFontFace>) {
        self.fonts = fonts;
    }

    fn advance_for(&self, character: char, metrics: ResolvedTextMetrics) -> f32 {
        let web_font_advance = self.fonts.iter().find_map(|font| {
            if !unicode_range_contains(&font.unicode_range, character) {
                return None;
            }

            font.face
                .glyph_advance_px(character, metrics.font_size)
                .filter(|advance| advance.is_finite() && *advance >= 0.0)
        });

        web_font_advance
            .or_else(|| {
                self.fallback_font
                    .and_then(|font| font.glyph_advance_px(character, metrics.font_size))
                    .filter(|advance| advance.is_finite() && *advance >= 0.0)
            })
            .unwrap_or_else(|| glyph_advance(character, self.character_width, metrics.font_scale))
    }

    fn place_text(
        &mut self,
        node_id: NodeId,
        text: &str,
        mode: WhiteSpaceMode,
        text_metrics: ResolvedTextMetrics,
        output: &mut Vec<LayoutFragment>,
    ) {
        match mode {
            WhiteSpaceMode::Normal | WhiteSpaceMode::NoWrap => {
                let words = text.split_whitespace().collect::<Vec<_>>();

                if words.is_empty() {
                    if text.chars().last().is_some_and(char::is_whitespace) {
                        self.pending_space = true;
                        self.pending_space_width = self.advance_for(' ', text_metrics);
                    }
                    return;
                }

                let leading = text.chars().next().is_some_and(char::is_whitespace);

                for (index, word) in words.iter().enumerate() {
                    let separated = index > 0 || (index == 0 && (leading || self.pending_space));
                    self.place_word(
                        node_id,
                        word,
                        separated,
                        mode == WhiteSpaceMode::Normal,
                        text_metrics,
                        output,
                    );
                    self.pending_space = false;
                }

                self.pending_space = text.chars().last().is_some_and(char::is_whitespace);
                self.pending_space_width = if self.pending_space {
                    self.advance_for(' ', text_metrics)
                } else {
                    0.0
                };
            }
            WhiteSpaceMode::Pre | WhiteSpaceMode::PreWrap => {
                self.pending_space = false;
                self.pending_space_width = 0.0;
                let mut run = String::new();
                let mut chars = text.chars().peekable();

                while let Some(character) = chars.next() {
                    if character == '\n' || character == '\r' {
                        self.place_preserved_run(node_id, &run, mode, text_metrics, output);
                        run.clear();

                        if character == '\r' && chars.peek() == Some(&'\n') {
                            chars.next();
                        }

                        self.hard_break(node_id, output);
                    } else {
                        run.push(character);
                    }
                }

                self.place_preserved_run(node_id, &run, mode, text_metrics, output);
                self.pending_space = false;
            }
        }
    }

    fn place_preserved_run(
        &mut self,
        node_id: NodeId,
        run: &str,
        mode: WhiteSpaceMode,
        text_metrics: ResolvedTextMetrics,
        output: &mut Vec<LayoutFragment>,
    ) {
        if run.is_empty() {
            return;
        }

        if mode == WhiteSpaceMode::Pre {
            let space_width = self.advance_for(' ', text_metrics);
            let width = run
                .chars()
                .map(|character| {
                    if character == '\t' {
                        space_width * 8.0
                    } else {
                        self.advance_for(character, text_metrics)
                    }
                })
                .sum::<f32>();

            output.push(LayoutFragment {
                node_id,
                rect: Rect {
                    x: self.x,
                    y: self.y + self.metrics.baseline_offset - text_metrics.baseline_offset,
                    width,
                    height: text_metrics.line_height,
                },
                text: run.to_owned(),
            });

            self.x += width;
            self.line_has_content = true;
            self.has_output = true;
            return;
        }

        // pre-wrap preserves every character, including leading and repeated
        // spaces. Tabs use an approximate default eight-character advance.
        let right = self.start_x + self.width;
        for character in run.chars() {
            let width = if character == '\t' {
                self.advance_for(' ', text_metrics) * 8.0
            } else {
                self.advance_for(character, text_metrics)
            };

            if self.line_has_content && self.x + width > right {
                self.next_line();
            }

            output.push(LayoutFragment {
                node_id,
                rect: Rect {
                    x: self.x,
                    y: self.y + self.metrics.baseline_offset - text_metrics.baseline_offset,
                    width,
                    height: text_metrics.line_height,
                },
                text: character.to_string(),
            });

            self.x += width;
            self.line_has_content = true;
            self.has_output = true;
        }
    }

    fn place_word(
        &mut self,
        node_id: NodeId,
        word: &str,
        separated: bool,
        wrap: bool,
        text_metrics: ResolvedTextMetrics,
        output: &mut Vec<LayoutFragment>,
    ) {
        if word.is_empty() {
            return;
        }

        let word_width = word
            .chars()
            .map(|character| self.advance_for(character, text_metrics))
            .sum::<f32>();
        let space_width = if self.pending_space {
            self.pending_space_width
        } else {
            self.advance_for(' ', text_metrics)
        };
        let right = self.start_x + self.width;

        if self.line_has_content && separated {
            if wrap && self.x + space_width + word_width > right {
                self.next_line();
            } else {
                self.x += space_width;
            }
        }

        if !wrap {
            output.push(LayoutFragment {
                node_id,
                rect: Rect {
                    x: self.x,
                    y: self.y + self.metrics.baseline_offset - text_metrics.baseline_offset,
                    width: word_width,
                    height: text_metrics.line_height,
                },
                text: word.to_owned(),
            });

            self.x += word_width;
            self.line_has_content = true;
            self.has_output = true;
        } else if word_width <= self.width {
            if self.line_has_content && self.x + word_width > right {
                self.next_line();
            }

            output.push(LayoutFragment {
                node_id,
                rect: Rect {
                    x: self.x,
                    y: self.y + self.metrics.baseline_offset - text_metrics.baseline_offset,
                    width: word_width,
                    height: text_metrics.line_height,
                },
                text: word.to_owned(),
            });

            self.x += word_width;
            self.line_has_content = true;
            self.has_output = true;
        } else {
            for character in word.chars() {
                let character_width = self.advance_for(character, text_metrics);

                if self.line_has_content && self.x + character_width > right {
                    self.next_line();
                }

                output.push(LayoutFragment {
                    node_id,
                    rect: Rect {
                        x: self.x,
                        y: self.y + self.metrics.baseline_offset - text_metrics.baseline_offset,
                        width: character_width,
                        height: text_metrics.line_height,
                    },
                    text: character.to_string(),
                });

                self.x += character_width;
                self.line_has_content = true;
                self.has_output = true;
            }
        }
    }

    fn hard_break(&mut self, node_id: NodeId, output: &mut Vec<LayoutFragment>) -> Rect {
        let rect = Rect {
            x: self.x,
            y: self.y,
            width: 0.0,
            height: self.line_height,
        };

        output.push(LayoutFragment {
            node_id,
            rect,
            text: String::new(),
        });

        self.has_output = true;
        self.pending_space = false;
        self.pending_space_width = 0.0;
        self.next_line();
        rect
    }

    fn block_start_y(&self) -> f32 {
        if self.line_has_content {
            self.y + self.line_height
        } else {
            self.y
        }
    }

    fn resume_after_block(&mut self, y: f32) {
        self.x = self.start_x;
        self.y = y;
        self.line_has_content = false;
        self.pending_space = false;
        self.pending_space_width = 0.0;
        self.has_output = true;
    }

    fn place_atomic(&mut self, width: f32, trailing_width: f32, height: f32) -> InlineFragment {
        let width = finite_nonnegative(width, 0.0);
        let trailing_width = finite_nonnegative(trailing_width, 0.0);
        let height = finite_nonnegative(height, 0.0);
        let right = self.start_x + self.width;

        let pending_gap = if self.pending_space && self.line_has_content {
            self.pending_space_width
        } else {
            0.0
        };

        if self.line_has_content && self.x + pending_gap + width + trailing_width > right {
            self.next_line();
        } else {
            self.x += pending_gap;
        }

        let line_y = self.y;
        let fragment = InlineFragment {
            rect: Rect {
                x: self.x,
                y: self.y,
                width,
                height,
            },
            line_y,
        };

        self.x += width;
        self.line_has_content = true;
        self.has_output = true;
        self.pending_space = false;
        self.pending_space_width = 0.0;

        fragment
    }

    fn advance_inline_start(&mut self, amount: f32) {
        let right = self.start_x + self.width;

        // A collapsed space preceding an inline element belongs before its
        // start decoration, not inside the decorated box.
        if self.pending_space && self.line_has_content {
            if self.x + self.pending_space_width + amount > right {
                self.next_line();
            } else {
                self.x += self.pending_space_width;
            }
        }
        self.pending_space = false;
        self.pending_space_width = 0.0;

        if amount > 0.0 && self.line_has_content && self.x + amount > right {
            self.next_line();
        }

        self.x += amount;
    }

    fn advance_inline_end(&mut self, amount: f32) {
        self.x += amount;
    }

    fn next_line(&mut self) {
        self.y += self.line_height;
        self.x = self.start_x;
        self.line_has_content = false;
    }

    fn height(&self) -> f32 {
        if self.line_has_content {
            self.y - self.start_y + self.line_height
        } else if self.has_output {
            self.y - self.start_y
        } else {
            0.0
        }
    }
}

fn glyph_advance(character: char, average_width: f32, font_scale: f32) -> f32 {
    let factor = if matches!(
        character,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{E0100}'..='\u{E01EF}'
            | '\u{200D}'
    ) {
        0.0
    } else if matches!(
        character,
        '\u{2E80}'..='\u{A4CF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE30}'..='\u{FE6F}'
            | '\u{FF01}'..='\u{FF60}'
            | '\u{FFE0}'..='\u{FFE6}'
            | '\u{1F300}'..='\u{1FAFF}'
    ) {
        2.0
    } else {
        match character {
            ' ' | '\u{00A0}' => 0.5,
            'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.5,
            'f' | 't' | 'r' | 'j' | '(' | ')' | '[' | ']' => 0.65,
            'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' => 1.35,
            'A'..='Z' => 1.15,
            _ => 1.0,
        }
    };

    average_width * font_scale * factor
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

fn finite_nonnegative(value: f32, fallback: f32) -> f32 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        fallback
    }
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

fn parse_border_width_token(value: &str, reference: f32, allow_negative: bool) -> Option<f32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "thin" => Some(1.0),
        "medium" => Some(3.0),
        "thick" => Some(5.0),
        _ => parse_edge_value(value, reference, allow_negative),
    }
}

fn parse_border_width_shorthand(
    value: &str,
    reference: f32,
    allow_negative: bool,
) -> Option<Edges> {
    let tokens = value.split_ascii_whitespace().collect::<Vec<_>>();
    if !(1..=4).contains(&tokens.len()) {
        return None;
    }

    let values = tokens
        .iter()
        .map(|token| parse_border_width_token(token, reference, allow_negative))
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

fn parse_border_shorthand_width(value: &str, reference: f32, allow_negative: bool) -> Option<f32> {
    let tokens = value.split_ascii_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return None;
    }

    if tokens
        .iter()
        .any(|token| matches!(token.to_ascii_lowercase().as_str(), "none" | "hidden"))
    {
        return Some(0.0);
    }

    for token in &tokens {
        if let Some(width) = parse_border_width_token(token, reference, allow_negative) {
            return Some(width);
        }
    }

    // A border shorthand without a width uses medium.
    Some(3.0)
}

fn edges_from_style(
    style: &ComputedStyle,
    shorthand: &str,
    prefix: &str,
    reference: f32,
    allow_negative: bool,
) -> Edges {
    let defaults = if prefix == "border" {
        style
            .get(shorthand)
            .and_then(|value| parse_border_width_shorthand(value, reference, allow_negative))
            .or_else(|| {
                style
                    .get("border")
                    .and_then(|value| {
                        parse_border_shorthand_width(value, reference, allow_negative)
                    })
                    .map(|width| Edges {
                        top: width,
                        right: width,
                        bottom: width,
                        left: width,
                    })
            })
            .unwrap_or_default()
    } else {
        style
            .get(shorthand)
            .and_then(|value| parse_edge_shorthand(value, reference, allow_negative))
            .unwrap_or_default()
    };

    let side = |name: &str, fallback: f32| {
        let property = if prefix == "border" {
            format!("border-{name}-width")
        } else {
            format!("{prefix}-{name}")
        };

        if let Some(value) = style.get(&property) {
            let parsed = if prefix == "border" {
                parse_border_width_token(value, reference, allow_negative)
            } else {
                parse_edge_value(value, reference, allow_negative)
            };
            return parsed.unwrap_or(fallback);
        }

        if prefix == "border" {
            let side_shorthand = format!("border-{name}");
            if let Some(value) = style.get(&side_shorthand) {
                return parse_border_shorthand_width(value, reference, allow_negative)
                    .unwrap_or(0.0);
            }
        }

        fallback
    };

    Edges {
        top: side("top", defaults.top),
        right: side("right", defaults.right),
        bottom: side("bottom", defaults.bottom),
        left: side("left", defaults.left),
    }
}

fn margin_side_is_auto(style: &ComputedStyle, side: &str, reference: f32) -> bool {
    let property = format!("margin-{side}");
    if let Some(value) = style.get(&property) {
        if value.trim().eq_ignore_ascii_case("auto") {
            return true;
        }
        if parse_edge_value(value, reference, true).is_some() {
            return false;
        }
    }

    style
        .get("margin")
        .and_then(|value| edge_shorthand_value(value, side))
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("auto"))
}

fn edge_shorthand_value<'a>(value: &'a str, side: &str) -> Option<&'a str> {
    let tokens = value.split_ascii_whitespace().collect::<Vec<_>>();
    let index = match tokens.len() {
        1 => 0,
        2 => match side {
            "top" | "bottom" => 0,
            "right" | "left" => 1,
            _ => return None,
        },
        3 => match side {
            "top" => 0,
            "right" | "left" => 1,
            "bottom" => 2,
            _ => return None,
        },
        4 => match side {
            "top" => 0,
            "right" => 1,
            "bottom" => 2,
            "left" => 3,
            _ => return None,
        },
        _ => return None,
    };

    tokens.get(index).copied()
}

fn refresh_inline_layout_box(layout: &mut LayoutBox, line_rects: &[InlineBoxLineRects]) {
    let content = line_rects
        .iter()
        .map(|line| line.content)
        .collect::<Vec<_>>();
    let padding = line_rects
        .iter()
        .map(|line| line.padding)
        .collect::<Vec<_>>();
    let border = line_rects
        .iter()
        .map(|line| line.border)
        .collect::<Vec<_>>();
    let margin = line_rects
        .iter()
        .map(|line| line.margin)
        .collect::<Vec<_>>();

    if let Some(bounds) = union_rects(&content) {
        layout.content_box = bounds;
    }
    if let Some(bounds) = union_rects(&padding) {
        layout.padding_box = bounds;
    }
    if let Some(bounds) = union_rects(&border) {
        layout.border_box = bounds;
    }
    if let Some(bounds) = union_rects(&margin) {
        layout.margin_box = bounds;
    }

    layout.fragments = border;
}

fn shift_layout_box_vertically(layout: &mut LayoutBox, offset: f32) {
    layout.margin_box.y += offset;
    layout.border_box.y += offset;
    layout.padding_box.y += offset;
    layout.content_box.y += offset;

    for fragment in &mut layout.fragments {
        fragment.y += offset;
    }
}

fn inline_vertical_alignment_offset(
    value: &str,
    fragments: &[InlineFragment],
    margin: &Edges,
    padding: &Edges,
    border: &Edges,
    parent_metrics: ResolvedTextMetrics,
) -> f32 {
    let line_height = parent_metrics.line_height;
    let rects = fragments
        .iter()
        .map(|fragment| fragment.rect)
        .collect::<Vec<_>>();

    let Some(bounds) = union_rects(&rects) else {
        return 0.0;
    };

    let lines = group_inline_fragments_by_line(fragments);
    let Some((first_line_y, _)) = lines.first() else {
        return 0.0;
    };
    let Some((last_line_y, _)) = lines.last() else {
        return 0.0;
    };

    let outer_top = bounds.y - margin.top - padding.top - border.top;
    let outer_bottom = bounds.bottom() + margin.bottom + padding.bottom + border.bottom;

    match value.trim().to_ascii_lowercase().as_str() {
        "baseline" | "initial" | "unset" => 0.0,

        // These offsets are deliberately approximate until the engine has
        // real font ascent, descent, and glyph metrics.
        "sub" => line_height * 0.2,
        "super" => -line_height * 0.3,

        "middle" => {
            let parent_baseline = *first_line_y + parent_metrics.baseline_offset;
            let approximate_x_height = parent_metrics.ascent * 0.625;
            let target_center = parent_baseline + approximate_x_height * 0.5;
            target_center - (outer_top + outer_bottom) * 0.5
        }

        "top" => *first_line_y - outer_top,
        "bottom" => *last_line_y + line_height - outer_bottom,

        "text-top" => {
            *first_line_y + parent_metrics.baseline_offset - parent_metrics.ascent - outer_top
        }
        "text-bottom" => {
            *last_line_y + parent_metrics.baseline_offset + parent_metrics.descent - outer_bottom
        }

        // CSS positive vertical-align lengths raise the inline box. Layout
        // coordinates increase downward, so negate the parsed CSS value.
        other => parse_vertical_align_length(other, line_height)
            .map(|length| -length)
            .unwrap_or(0.0),
    }
}

fn parse_css_length(value: &str, em_size: f32, rem_size: f32) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();

    if let Some(number) = value.strip_suffix('%') {
        let number = number.trim().parse::<f32>().ok()?;
        let result = em_size * number / 100.0;
        return (result.is_finite() && result >= 0.0).then_some(result);
    }

    let units = [
        ("rem", rem_size),
        ("em", em_size),
        ("px", 1.0),
        ("pt", 96.0 / 72.0),
        ("pc", 16.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("q", 96.0 / 101.6),
    ];

    for (suffix, factor) in units {
        if let Some(number) = value.strip_suffix(suffix) {
            let number = number.trim().parse::<f32>().ok()?;
            let result = number * factor;
            return (result.is_finite() && result >= 0.0).then_some(result);
        }
    }

    let number = value.parse::<f32>().ok()?;
    (number == 0.0 && number.is_finite()).then_some(0.0)
}

fn parse_vertical_align_length(value: &str, line_height: f32) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();

    if let Some(number) = value.strip_suffix('%') {
        let number = number.trim().parse::<f32>().ok()?;
        let result = number * line_height / 100.0;
        return result.is_finite().then_some(result);
    }

    let em_size = line_height / 1.2;
    let units = [
        ("rem", em_size),
        ("em", em_size),
        ("px", 1.0),
        ("pt", 96.0 / 72.0),
        ("pc", 16.0),
        ("in", 96.0),
        ("cm", 96.0 / 2.54),
        ("mm", 96.0 / 25.4),
        ("q", 96.0 / 101.6),
    ];

    for (suffix, factor) in units {
        if let Some(number) = value.strip_suffix(suffix) {
            let number = number.trim().parse::<f32>().ok()?;
            let result = number * factor;
            return result.is_finite().then_some(result);
        }
    }

    // CSS permits a unitless zero.
    let number = value.parse::<f32>().ok()?;
    (number == 0.0 && number.is_finite()).then_some(0.0)
}

fn group_inline_fragments_by_line(fragments: &[InlineFragment]) -> Vec<(f32, Rect)> {
    let mut lines: Vec<(f32, Rect)> = Vec::new();

    for fragment in fragments {
        if let Some((line_y, rect)) = lines.last_mut() {
            if (*line_y - fragment.line_y).abs() < 0.01 {
                *rect = rect.union(fragment.rect);
                continue;
            }
        }

        lines.push((fragment.line_y, fragment.rect));
    }

    lines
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
    fn html_control_border_shorthands_produce_correct_layout_widths() {
        let (mut document, body) = basic_document();

        let default_input = append(&mut document, body, "input", vec![]);
        let borderless_input = append(
            &mut document,
            body,
            "input",
            vec![Attribute::new("style", "border:none")],
        );
        let explicit_input = append(
            &mut document,
            body,
            "input",
            vec![Attribute::new("style", "border:2px solid #ff0000")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(600.0));

        let default_border = tree.get(default_input).unwrap().border;
        assert_eq!(default_border.top, 1.0);
        assert_eq!(default_border.right, 1.0);
        assert_eq!(default_border.bottom, 1.0);
        assert_eq!(default_border.left, 1.0);

        let borderless = tree.get(borderless_input).unwrap().border;
        assert_eq!(borderless.top, 0.0);
        assert_eq!(borderless.right, 0.0);
        assert_eq!(borderless.bottom, 0.0);
        assert_eq!(borderless.left, 0.0);

        let explicit_border = tree.get(explicit_input).unwrap().border;
        assert_eq!(explicit_border.top, 2.0);
        assert_eq!(explicit_border.right, 2.0);
        assert_eq!(explicit_border.bottom, 2.0);
        assert_eq!(explicit_border.left, 2.0);
    }

    #[test]
    fn default_paragraph_spacing_separates_following_form_controls() {
        let (mut document, body) = basic_document();

        let paragraph = append(&mut document, body, "p", vec![]);
        append_text(
            &mut document,
            paragraph,
            "PASS: JavaScript and button events work",
        );

        let input = append(&mut document, body, "input", vec![]);

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(600.0));

        let paragraph_box = tree.get(paragraph).unwrap();
        let input_box = tree.get(input).unwrap();

        let paragraph_bottom = paragraph_box.border_box.y + paragraph_box.border_box.height;
        let gap = input_box.border_box.y - paragraph_bottom;

        assert_eq!(paragraph_box.margin.top, 0.0);
        assert_eq!(paragraph_box.margin.bottom, 16.0);
        assert!(
            gap >= 12.0,
            "expected paragraph spacing before input, got {gap}px"
        );
    }

    #[test]
    fn font_loader_rejects_invalid_font_data() {
        let result = FontFace::from_bytes(vec![0_u8; 64]);
        assert!(matches!(result, Err(FontError::InvalidFont)));
    }

    #[test]
    fn font_weight_matching_uses_css_search_direction() {
        assert_eq!(font_weight_match_rank(450, (500, 500)), (0, 50));
        assert_eq!(font_weight_match_rank(450, (400, 400)), (1, 50));
        assert_eq!(font_weight_match_rank(450, (700, 700)), (2, 200));

        assert_eq!(font_weight_match_rank(300, (200, 200)), (0, 100));
        assert_eq!(font_weight_match_rank(300, (400, 400)), (1, 100));

        assert_eq!(font_weight_match_rank(700, (800, 800)), (0, 100));
        assert_eq!(font_weight_match_rank(700, (600, 600)), (1, 100));

        assert_eq!(css_font_weight_range("100 900"), Some((100, 900)));
        assert_eq!(css_font_weight_range("700 400"), Some((400, 700)));
        assert_eq!(css_font_weight_range("bold"), Some((700, 700)));
        assert_eq!(css_font_weight_range("bolder"), None);
    }

    #[test]
    fn font_style_matching_prefers_requested_style() {
        assert_eq!(font_style_match_rank("normal", "normal"), 0);
        assert_eq!(font_style_match_rank("normal", "oblique"), 1);
        assert_eq!(font_style_match_rank("normal", "italic"), 2);

        assert_eq!(font_style_match_rank("italic", "italic"), 0);
        assert_eq!(font_style_match_rank("italic", "oblique"), 1);
        assert_eq!(font_style_match_rank("italic", "normal"), 2);

        assert_eq!(font_style_match_rank("oblique", "oblique"), 0);
        assert_eq!(font_style_match_rank("oblique", "italic"), 1);
    }

    #[test]
    fn later_font_face_declarations_win_equal_rank_ties() {
        let mut declaration_indices = [0, 1, 2];
        declaration_indices.sort_by_key(|index| font_face_declaration_rank(*index));

        assert_eq!(declaration_indices, [2, 1, 0]);
    }

    #[test]
    fn unicode_range_supports_points_intervals_and_wildcards() {
        assert!(unicode_range_contains("U+26", '&'));
        assert!(unicode_range_contains("U+0-7F", 'A'));
        assert!(!unicode_range_contains("U+0-7F", 'Ω'));
        assert!(unicode_range_contains("U+0-10FFFF", 'A'));
        assert!(unicode_range_contains("U+0000-007F", 'A'));

        assert!(unicode_range_contains("U+4??", 'А'));
        assert!(!unicode_range_contains("U+4??", 'A'));
        assert!(!unicode_range_contains("U+4??", 'Ω'));

        assert!(unicode_range_contains("U+???", 'A'));
        assert!(unicode_range_contains("U+1F600", '😀'));
        assert!(unicode_range_contains("U+1F300-1FAFF", '😀'));

        assert!(!unicode_range_contains("U+110000", 'A'));
        assert!(!unicode_range_contains("U+4?A", 'A'));
        assert!(!unicode_range_contains("invalid", 'A'));
    }

    #[test]
    fn woff_declared_output_size_is_rejected_before_decompression() {
        for signature in [b"wOFF", b"wOF2"] {
            let mut data = vec![0_u8; 20];
            data[..4].copy_from_slice(signature);
            data[16..20].copy_from_slice(&u32::MAX.to_be_bytes());

            assert!(
                matches!(FontFace::from_bytes(data), Err(FontError::InvalidFont)),
                "oversized decoded font declaration must be rejected"
            );
        }
    }

    #[test]
    fn woff1_fixture_decodes_to_its_declared_sfnt_size() {
        let data = include_bytes!("../testdata/fonts/loremfile-sans.woff").to_vec();
        let declared_size = u32::from_be_bytes(data[16..20].try_into().unwrap()) as usize;

        let face = FontFace::from_bytes(data).expect("valid WOFF1 fixture should decode");

        assert_eq!(face.byte_len(), declared_size);
    }

    #[test]
    fn woff1_oversized_table_length_is_rejected_before_decompression() {
        let mut data = include_bytes!("../testdata/fonts/loremfile-sans.woff").to_vec();

        // The WOFF1 table directory begins at byte 44. origLength is
        // the fourth UInt32 in each 20-byte table record.
        data[44 + 12..44 + 16].copy_from_slice(&u32::MAX.to_be_bytes());

        assert!(
            matches!(FontFace::from_bytes(data), Err(FontError::InvalidFont)),
            "an oversized table length must be rejected during preflight"
        );
    }

    #[test]
    fn woff2_fixture_decodes_when_reference_size_differs() {
        let mut data = include_bytes!("../testdata/fonts/loremfile-sans.woff2").to_vec();

        let original_face =
            FontFace::from_bytes(data.clone()).expect("valid WOFF2 fixture should decode");
        let actual_size = original_face.byte_len();
        assert!(actual_size > 1);

        // WOFF2 totalSfntSize is advisory. A correct decoder must not
        // require the reconstructed font to match this header value.
        data[16..20].copy_from_slice(&u32::MAX.to_be_bytes());

        let face = FontFace::from_bytes(data)
            .expect("WOFF2 should decode despite a differing reference size");

        assert_eq!(face.byte_len(), actual_size);
    }

    #[test]
    fn css_font_family_selects_a_loaded_face_for_inherited_text() {
        let candidates = [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        ];

        let Some(font_path) = candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No installed test font; skipping named-font assertions.");
            return;
        };

        let font = FontFace::from_path(font_path).expect("test font should parse");
        let expected =
            font.glyph_advance_px('i', 16.0).unwrap() + font.glyph_advance_px('W', 16.0).unwrap();

        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new(
                "style",
                "font-family: 'Katz Test', sans-serif",
            )],
        );
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "font-size:16px")],
        );
        append_text(&mut document, span, "iW");

        let styles = compute_styles(&document);
        let fonts = [LoadedFontFace {
            family: "Katz Test".to_owned(),
            weight: "400".to_owned(),
            style: "normal".to_owned(),
            unicode_range: "U+0-10FFFF".to_owned(),
            face: font,
        }];

        let tree =
            layout_document_with_fonts(&document, &styles, LayoutOptions::new(300.0), &fonts, None);

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.text == "iW")
            .expect("text fragment should be laid out");

        assert!(
            (fragment.rect.width - expected).abs() < 0.01,
            "expected named font advance {expected}, got {}",
            fragment.rect.width
        );
    }

    #[test]
    fn css_font_family_falls_back_per_glyph_when_primary_lacks_character() {
        let primary_candidates = [
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/lato/Lato-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        ];
        let fallback_candidates = ["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"];

        let Some(primary_path) = primary_candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No suitable primary test font; skipping glyph fallback assertions.");
            return;
        };

        let Some(fallback_path) = fallback_candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No suitable fallback test font; skipping glyph fallback assertions.");
            return;
        };

        let primary = FontFace::from_path(primary_path).expect("primary test font should parse");
        let fallback = FontFace::from_path(fallback_path).expect("fallback test font should parse");

        let candidates = ['ก', 'あ', '漢', '₪', '₹', '✓', '∑', 'Ж', 'Ω', 'א', 'Ł', 'ŋ'];
        let Some(character) = candidates.into_iter().find(|character| {
            primary.glyph_advance_px(*character, 16.0).is_none()
                && fallback.glyph_advance_px(*character, 16.0).is_some()
        }) else {
            eprintln!("No suitable missing-glyph pair in installed fonts; skipping.");
            return;
        };

        let expected = fallback
            .glyph_advance_px(character, 16.0)
            .expect("fallback font should contain the selected character");

        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new(
                "style",
                "font-family: 'Katz Primary'; font-size:16px",
            )],
        );
        let text = append_text(&mut document, paragraph, &character.to_string());

        let styles = compute_styles(&document);
        let fonts = [
            LoadedFontFace {
                family: "Katz Primary".to_owned(),
                weight: "400".to_owned(),
                style: "normal".to_owned(),
                unicode_range: "U+0000-007F".to_owned(),
                face: primary,
            },
            LoadedFontFace {
                family: "Katz Primary".to_owned(),
                weight: "400".to_owned(),
                style: "normal".to_owned(),
                unicode_range: "U+0080-10FFFF".to_owned(),
                face: fallback,
            },
        ];

        let tree =
            layout_document_with_fonts(&document, &styles, LayoutOptions::new(300.0), &fonts, None);

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .expect("fallback character should have a layout fragment");

        assert!(
            (fragment.rect.width - expected).abs() < 0.01,
            "missing glyph should use the next CSS family: expected {expected}, got {}",
            fragment.rect.width
        );
    }

    #[test]
    fn real_font_metrics_and_glyph_advances_drive_layout() {
        let candidates = [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
        ];

        let Some(font_path) = candidates
            .iter()
            .copied()
            .find(|candidate| Path::new(candidate).exists())
        else {
            eprintln!("No installed test font; skipping font assertions.");
            return;
        };

        let font = FontFace::from_path(font_path).expect("installed test font should parse");

        assert!(font.units_per_em() >= 16);

        let metrics = font.metrics_at_size(16.0);
        assert!(metrics.ascent_px > 0.0);
        assert!(metrics.descent_px > 0.0);

        let narrow = font.glyph_advance_px('i', 16.0).unwrap();
        let wide = font.glyph_advance_px('W', 16.0).unwrap();

        assert!(narrow > 0.0);
        assert!(wide > narrow);
        assert_eq!(font.glyph_advance_px('i', 16.0), Some(narrow));

        let cached_count = font
            .glyph_advances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();

        assert_eq!(cached_count, 2);

        let shared_font = font.clone();
        assert!(shared_font.glyph_advance_px('K', 16.0).is_some());

        let shared_cache_count = font
            .glyph_advances
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        assert_eq!(
            shared_cache_count, 3,
            "a cloned font should share the original glyph cache"
        );

        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "font-size:24px")],
        );
        let text = append_text(&mut document, span, "iW");

        let styles = compute_styles(&document);
        let tree = layout_document_with_font(&document, &styles, LayoutOptions::new(300.0), &font);

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        let expected =
            font.glyph_advance_px('i', 24.0).unwrap() + font.glyph_advance_px('W', 24.0).unwrap();

        assert!((fragment.rect.width - expected).abs() < 0.01);
        assert!(tree.get(paragraph).unwrap().content_box.height > 0.0);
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
    fn proportional_glyph_metrics_distinguish_narrow_and_wide_characters() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let text = append_text(&mut document, paragraph, "ill WWW");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].rect.width, 12.0);
        assert_eq!(fragments[1].rect.x, 16.0);
        assert!((fragments[1].rect.width - 32.4).abs() < 0.01);
    }

    #[test]
    fn glyph_advances_scale_with_css_font_size() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let larger = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "font-size:24px")],
        );
        let text = append_text(&mut document, larger, "WWW");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        assert!((fragment.rect.width - 48.6).abs() < 0.01);
    }

    #[test]
    fn wide_glyphs_wrap_earlier_than_narrow_glyphs() {
        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "width:40px")],
        );
        let text = append_text(&mut document, paragraph, "wwww");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 4);
        assert_eq!(fragments[0].rect.y, 0.0);
        assert_eq!(fragments[2].rect.y, 0.0);
        assert_eq!(fragments[3].rect.y, 20.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 40.0);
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
    fn max_width_centers_auto_width_block() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "max-width:200px;margin:0 auto;height:10px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.content_box.width, 200.0);
        assert_eq!(layout.border_box.x, 100.0);
        assert_eq!(layout.margin.left, 100.0);
        assert_eq!(layout.margin.right, 100.0);
    }

    #[test]
    fn min_width_wins_when_it_exceeds_max_width() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "width:100px;min-width:180px;max-width:150px;margin:0 auto;height:10px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.content_box.width, 180.0);
        assert_eq!(layout.border_box.x, 110.0);
        assert_eq!(layout.margin.left, 110.0);
        assert_eq!(layout.margin.right, 110.0);
    }

    #[test]
    fn width_constraints_respect_border_box_sizing() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "box-sizing:border-box;width:300px;max-width:180px;padding:10px;border-width:2px;margin:0 auto;height:10px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.border_box.width, 180.0);
        assert_eq!(layout.content_box.width, 156.0);
        assert_eq!(layout.border_box.x, 110.0);
    }

    #[test]
    fn auto_margins_are_zero_when_fixed_width_block_overflows() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "width:450px;margin:auto;height:10px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.border_box.width, 450.0);
        assert_eq!(layout.border_box.x, 0.0);
        assert_eq!(layout.margin.left, 0.0);
        assert_eq!(layout.margin.right, 0.0);
    }

    #[test]
    fn single_auto_horizontal_margin_absorbs_remaining_space() {
        let (mut document, body) = basic_document();
        let node = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "width:100px;margin-left:auto;margin-right:20px;height:10px",
            )],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(400.0));
        let layout = tree.get(node).unwrap();

        assert_eq!(layout.border_box.x, 280.0);
        assert_eq!(layout.margin.left, 280.0);
        assert_eq!(layout.margin.right, 20.0);
    }

    #[test]
    fn br_forces_a_new_inline_line() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let first = append_text(&mut document, paragraph, "alpha");
        let br = append(&mut document, paragraph, "br", vec![]);
        let second = append_text(&mut document, paragraph, "beta");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        assert!(tree.get(br).is_some());
        assert_eq!(
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == second)
                .unwrap()
                .rect
                .y,
            20.0
        );
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 40.0);
        assert_eq!(
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == first)
                .unwrap()
                .rect
                .y,
            0.0
        );
    }

    #[test]
    fn normal_white_space_collapses_spaces_and_newlines() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let text = append_text(&mut document, paragraph, "a \n  b");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(100.0));
        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].text, "a");
        assert_eq!(fragments[1].text, "b");
        assert_eq!(fragments[1].rect.x, 12.0);
        assert_eq!(fragments[1].rect.y, 0.0);
    }

    #[test]
    fn pre_white_space_preserves_spaces_and_explicit_newlines() {
        let (mut document, body) = basic_document();
        let pre = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "white-space:pre")],
        );
        let text = append_text(&mut document, pre, "a  b\nc");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(40.0));
        let layout = tree.get(pre).unwrap();
        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(layout.content_box.height, 40.0);
        assert_eq!(fragments.len(), 3);
        assert_eq!(fragments[0].text, "a  b");
        assert_eq!(fragments[1].text, "");
        assert_eq!(fragments[2].text, "c");
        assert_eq!(fragments[2].rect.y, 20.0);
    }

    #[test]
    fn pre_wrap_preserves_spaces_and_wraps_at_character_boundaries() {
        let (mut document, body) = basic_document();
        let pre = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "white-space:pre-wrap")],
        );
        let text = append_text(&mut document, pre, "a  bc");

        let styles = compute_styles(&document);
        let tree = layout_document(
            &document,
            &styles,
            LayoutOptions::new(24.0).with_text_metrics(8.0, 20.0),
        );
        let layout = tree.get(pre).unwrap();
        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 5);
        assert_eq!(fragments[1].text, " ");
        assert_eq!(fragments[2].text, " ");
        assert_eq!(fragments[3].text, "b");
        assert_eq!(fragments[3].rect.y, 0.0);
        assert_eq!(layout.content_box.height, 40.0);
    }

    #[test]
    fn nowrap_collapses_whitespace_without_wrapping() {
        let (mut document, body) = basic_document();
        let container = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "white-space:nowrap")],
        );
        let text = append_text(&mut document, container, "a bcde f");

        let styles = compute_styles(&document);
        let tree = layout_document(
            &document,
            &styles,
            LayoutOptions::new(24.0).with_text_metrics(8.0, 20.0),
        );
        let layout = tree.get(container).unwrap();
        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 3);
        assert_eq!(fragments[0].text, "a");
        assert_eq!(fragments[1].text, "bcde");
        assert_eq!(fragments[2].text, "f");
        assert!(fragments.iter().all(|fragment| fragment.rect.y == 0.0));
        assert_eq!(layout.content_box.height, 20.0);
    }

    #[test]
    fn white_space_inherits_through_inline_elements() {
        let (mut document, body) = basic_document();
        let parent = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("style", "white-space:pre")],
        );
        let span = append(&mut document, parent, "span", vec![]);
        let text = append_text(&mut document, span, "one\ntwo");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(100.0));
        let fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(fragments.len(), 3);
        assert_eq!(fragments[0].text, "one");
        assert_eq!(fragments[2].text, "two");
        assert_eq!(fragments[2].rect.y, 20.0);
        assert_eq!(tree.get(parent).unwrap().content_box.height, 40.0);
    }

    #[test]
    fn block_descendant_splits_inline_ancestor_and_preserves_text_order() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let span = append(&mut document, paragraph, "span", vec![]);
        let before = append_text(&mut document, span, "before");

        let block = append(
            &mut document,
            span,
            "div",
            vec![Attribute::new("style", "height:30px")],
        );
        let block_text = append_text(&mut document, block, "block content");
        let after = append_text(&mut document, span, "after");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let block_box = tree.get(block).unwrap();
        let paragraph_box = tree.get(paragraph).unwrap();
        let span_box = tree.get(span).unwrap();

        assert_eq!(block_box.border_box.y, 20.0);
        assert_eq!(block_box.border_box.height, 30.0);
        assert_eq!(paragraph_box.content_box.height, 70.0);

        let fragment_for = |node_id| {
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
        };

        assert_eq!(fragment_for(before).rect.y, 0.0);
        assert_eq!(fragment_for(block_text).rect.y, 20.0);
        assert_eq!(fragment_for(after).rect.y, 50.0);

        // The inline ancestor has two fragments, one on either side of
        // the block. Its own fragments exclude the block's text.
        assert_eq!(span_box.fragments.len(), 2);
        assert_eq!(span_box.fragments[0].y, 0.0);
        assert_eq!(span_box.fragments[1].y, 50.0);
    }

    #[test]
    fn block_descendant_inside_deeply_nested_inline_elements_is_laid_out() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let span = append(&mut document, paragraph, "span", vec![]);
        let emphasis = append(&mut document, span, "em", vec![]);
        let before = append_text(&mut document, emphasis, "before");

        let block = append(
            &mut document,
            emphasis,
            "div",
            vec![Attribute::new("style", "height:12px")],
        );
        let after = append_text(&mut document, emphasis, "after");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragment_for = |node_id| {
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
        };

        assert_eq!(tree.get(block).unwrap().border_box.y, 20.0);
        assert_eq!(fragment_for(before).rect.y, 0.0);
        assert_eq!(fragment_for(after).rect.y, 32.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 52.0);

        assert_eq!(tree.get(emphasis).unwrap().fragments.len(), 2);
        assert_eq!(tree.get(span).unwrap().fragments.len(), 2);
    }

    #[test]
    fn inline_box_decorations_expand_geometry_and_advance_following_text() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new(
                "style",
                "margin:0 3px;padding:2px 4px;border-width:1px",
            )],
        );
        append_text(&mut document, span, "hello");
        let following = append_text(&mut document, paragraph, "tail");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));
        let layout = tree.get(span).unwrap();

        assert_eq!(layout.content_box.x, 8.0);
        assert_eq!(layout.content_box.y, 0.0);
        assert_eq!(layout.content_box.width, 32.0);
        assert_eq!(layout.content_box.height, 20.0);

        assert_eq!(layout.padding_box.x, 4.0);
        assert_eq!(layout.padding_box.y, -2.0);
        assert_eq!(layout.padding_box.width, 40.0);
        assert_eq!(layout.padding_box.height, 24.0);

        assert_eq!(layout.border_box.x, 3.0);
        assert_eq!(layout.border_box.y, -3.0);
        assert_eq!(layout.border_box.width, 42.0);
        assert_eq!(layout.border_box.height, 26.0);

        assert_eq!(layout.margin_box.x, 0.0);
        assert_eq!(layout.margin_box.width, 48.0);

        let following_fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == following)
            .unwrap();
        assert_eq!(following_fragment.rect.x, 48.0);
        assert_eq!(following_fragment.rect.y, 0.0);

        // The line box now expands to contain inline border overflow.
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 26.0);
    }

    #[test]
    fn wrapped_inline_box_applies_start_and_end_edges_to_outer_fragments() {
        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "width:48px")],
        );
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new(
                "style",
                "margin:0 1px;padding:1px 2px;border-width:1px",
            )],
        );
        append_text(&mut document, span, "aa bb cc dd");

        let styles = compute_styles(&document);
        let tree = layout_document(
            &document,
            &styles,
            LayoutOptions::new(48.0).with_text_metrics(8.0, 20.0),
        );
        let layout = tree.get(span).unwrap();

        assert_eq!(layout.fragments.len(), 2);

        let first = layout.fragments[0];
        let last = layout.fragments[1];

        // Start-side padding, border, and margin appear on the first line.
        assert_eq!(first.x, 1.0);
        assert_eq!(first.y, -2.0);
        assert_eq!(first.width, 39.0);
        assert_eq!(first.height, 24.0);

        // End-side padding and border appear on the final line.
        assert_eq!(last.x, 0.0);
        assert_eq!(last.y, 22.0);
        assert_eq!(last.width, 39.0);
        assert_eq!(last.height, 24.0);

        assert_eq!(layout.padding.left, 2.0);
        assert_eq!(layout.padding.right, 2.0);
        assert_eq!(layout.border.left, 1.0);
        assert_eq!(layout.border.right, 1.0);
        assert_eq!(layout.margin.left, 1.0);
        assert_eq!(layout.margin.right, 1.0);
    }

    #[test]
    fn vertical_align_sub_and_super_shift_inline_fragments() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);

        let before = append_text(&mut document, paragraph, "a");

        let raised = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:super")],
        );
        let raised_text = append_text(&mut document, raised, "b");

        let lowered = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:sub")],
        );
        let lowered_text = append_text(&mut document, lowered, "c");

        let after = append_text(&mut document, paragraph, "d");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragment_y = |node_id: NodeId| {
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
                .rect
                .y
        };

        assert_eq!(fragment_y(before), 0.0);
        assert_eq!(fragment_y(raised_text), -6.0);
        assert_eq!(fragment_y(lowered_text), 4.0);
        assert_eq!(fragment_y(after), 0.0);

        assert_eq!(tree.get(raised).unwrap().content_box.y, -6.0);
        assert_eq!(tree.get(lowered).unwrap().content_box.y, 4.0);

        // The raised and lowered fragments expand the shared line box.
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 30.0);
    }

    #[test]
    fn vertical_align_middle_uses_approximate_parent_text_metrics() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:middle")],
        );
        let text = append_text(&mut document, span, "mid");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        // With the current approximate metrics, middle aligns the 20px
        // inline box center to the baseline plus half the estimated x-height.
        assert_eq!(fragment.rect.y, 11.0);
        assert_eq!(tree.get(span).unwrap().content_box.y, 11.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 31.0);
    }

    #[test]
    fn vertical_align_top_and_bottom_account_for_inline_decorations() {
        let (mut document, body) = basic_document();

        let top_paragraph = append(&mut document, body, "div", vec![]);
        let top_span = append(
            &mut document,
            top_paragraph,
            "span",
            vec![Attribute::new(
                "style",
                "vertical-align:top;padding-top:2px;border-width:1px",
            )],
        );
        let top_text = append_text(&mut document, top_span, "top");

        let bottom_paragraph = append(&mut document, body, "div", vec![]);
        let bottom_span = append(
            &mut document,
            bottom_paragraph,
            "span",
            vec![Attribute::new(
                "style",
                "vertical-align:bottom;padding-bottom:3px;border-width:1px",
            )],
        );
        let bottom_text = append_text(&mut document, bottom_span, "bottom");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let top_fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == top_text)
            .unwrap();
        let bottom_fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == bottom_text)
            .unwrap();

        let top_layout = tree.get(top_span).unwrap();
        let bottom_layout = tree.get(bottom_span).unwrap();

        assert_eq!(top_fragment.rect.y, 3.0);
        assert_eq!(top_layout.border_box.y, 0.0);

        // The first paragraph expands to 24px; bottom alignment then shifts
        // the second paragraph's text upward within its own line box.
        assert_eq!(bottom_fragment.rect.y, 20.0);
        assert_eq!(bottom_layout.border_box.bottom(), 44.0);
        assert_eq!(tree.get(top_paragraph).unwrap().content_box.height, 24.0);
        assert_eq!(tree.get(bottom_paragraph).unwrap().content_box.height, 25.0);
    }

    #[test]
    fn vertical_align_accepts_signed_lengths_and_percentages() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "p", vec![]);

        let lowered = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:-3px")],
        );
        let lowered_text = append_text(&mut document, lowered, "low");

        let raised = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:25%")],
        );
        let raised_text = append_text(&mut document, raised, "high");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        let fragment_y = |node_id: NodeId| {
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
                .rect
                .y
        };

        // Negative CSS length lowers; positive percentage raises.
        assert_eq!(fragment_y(lowered_text), 3.0);
        assert_eq!(fragment_y(raised_text), -5.0);
    }

    #[test]
    fn vertical_align_expansion_reflows_wrapped_inline_lines() {
        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "width:40px")],
        );
        let span = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:super")],
        );
        let text = append_text(&mut document, span, "aa bb cc dd");

        let styles = compute_styles(&document);
        let tree = layout_document(
            &document,
            &styles,
            LayoutOptions::new(40.0).with_text_metrics(8.0, 20.0),
        );

        let text_fragments = tree
            .fragments()
            .iter()
            .filter(|fragment| fragment.node_id == text)
            .collect::<Vec<_>>();

        assert_eq!(text_fragments.len(), 4);
        assert_eq!(text_fragments[0].rect.y, -6.0);
        assert_eq!(text_fragments[1].rect.y, -6.0);
        assert_eq!(text_fragments[2].rect.y, 20.0);
        assert_eq!(text_fragments[3].rect.y, 20.0);

        let span_layout = tree.get(span).unwrap();
        assert_eq!(span_layout.fragments.len(), 2);
        assert_eq!(span_layout.fragments[0].y, -6.0);
        assert_eq!(span_layout.fragments[1].y, 20.0);

        // Both wrapped lines require six additional pixels.
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 52.0);
    }

    #[test]
    fn vertical_align_expansion_moves_following_block_content() {
        let (mut document, body) = basic_document();
        let paragraph = append(&mut document, body, "div", vec![]);

        let raised = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "vertical-align:super")],
        );
        append_text(&mut document, raised, "raised");

        let following = append(&mut document, body, "div", vec![]);
        append_text(&mut document, following, "following");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(200.0));

        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 26.0);
        assert_eq!(tree.get(following).unwrap().border_box.y, 26.0);
    }

    #[test]
    fn css_line_height_supports_unitless_lengths_and_percentages() {
        let (mut document, body) = basic_document();

        let unitless = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:1.5")],
        );
        let unitless_text = append_text(&mut document, unitless, "unitless");

        let length = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:28px")],
        );
        let length_text = append_text(&mut document, length, "length");

        let percentage = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:150%")],
        );
        let percentage_text = append_text(&mut document, percentage, "percentage");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));

        let fragment = |node_id: NodeId| {
            tree.fragments()
                .iter()
                .find(|fragment| fragment.node_id == node_id)
                .unwrap()
        };

        assert_eq!(fragment(unitless_text).rect.height, 24.0);
        assert_eq!(fragment(length_text).rect.height, 28.0);
        assert_eq!(fragment(percentage_text).rect.height, 24.0);

        assert_eq!(tree.get(unitless).unwrap().content_box.height, 24.0);
        assert_eq!(tree.get(length).unwrap().content_box.height, 28.0);
        assert_eq!(tree.get(percentage).unwrap().content_box.height, 24.0);
    }

    #[test]
    fn inherited_unitless_line_height_uses_child_font_size() {
        let (mut document, body) = basic_document();

        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:1.5")],
        );

        let larger = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "font-size:24px")],
        );
        let text = append_text(&mut document, larger, "larger");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        assert_eq!(fragment.rect.height, 36.0);
        assert_eq!(fragment.rect.y, -9.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 36.0);
    }

    #[test]
    fn inherited_length_line_height_remains_an_absolute_length() {
        let (mut document, body) = basic_document();

        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:24px")],
        );

        let larger = append(
            &mut document,
            paragraph,
            "span",
            vec![Attribute::new("style", "font-size:24px")],
        );
        let text = append_text(&mut document, larger, "larger");

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        assert_eq!(fragment.rect.height, 24.0);
        assert_eq!(fragment.rect.y, -3.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 27.0);
    }

    #[test]
    fn normal_line_height_respects_configured_font_metrics() {
        let (mut document, body) = basic_document();
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "line-height:normal")],
        );
        let text = append_text(&mut document, paragraph, "metrics");

        let styles = compute_styles(&document);
        let options = LayoutOptions::new(200.0)
            .with_text_metrics(8.0, 10.0)
            .with_font_metrics(10.0, 4.0);

        let tree = layout_document(&document, &styles, options);

        let fragment = tree
            .fragments()
            .iter()
            .find(|fragment| fragment.node_id == text)
            .unwrap();

        assert_eq!(fragment.rect.height, 14.0);
        assert_eq!(tree.get(paragraph).unwrap().content_box.height, 14.0);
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

    #[test]
    fn horizontal_scroll_container_measures_overflowing_child() {
        let (mut document, body) = basic_document();
        let container = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "width:100px;height:60px;overflow-x:auto;overflow-y:hidden",
            )],
        );
        append(
            &mut document,
            container,
            "div",
            vec![Attribute::new("style", "width:250px;height:20px")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));
        let scroll = tree
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.node_index == container.index())
            .unwrap();

        assert!(scroll.content_width > scroll.scrollport.width);
        assert!(scroll.max_scroll_x > 100.0);
        assert_eq!(scroll.max_scroll_y, 0.0);
    }

    #[test]
    fn nested_horizontal_overflow_does_not_expand_outer_scroll_range() {
        let (mut document, body) = basic_document();
        let outer = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new(
                "style",
                "width:100px;height:60px;overflow-x:auto",
            )],
        );
        let inner = append(
            &mut document,
            outer,
            "div",
            vec![Attribute::new(
                "style",
                "width:100px;height:40px;overflow-x:hidden",
            )],
        );
        append(
            &mut document,
            inner,
            "div",
            vec![Attribute::new("style", "width:250px;height:20px")],
        );

        let styles = compute_styles(&document);
        let tree = layout_document(&document, &styles, LayoutOptions::new(300.0));
        let scroll = tree
            .scroll_containers(&styles)
            .into_iter()
            .find(|item| item.node_index == outer.index())
            .unwrap();

        assert_eq!(scroll.max_scroll_x, 0.0);
    }
}
#[cfg(test)]
mod image_layout_tests {
    use super::*;
    use katz_css::compute_styles;
    use katz_dom::{Attribute, Document};

    fn image_layout(
        image_attributes: Vec<Attribute>,
        intrinsic_size: Option<(u32, u32)>,
    ) -> LayoutBox {
        let mut document = Document::new();
        let image_id = document.create_element("img", image_attributes);
        document
            .insert_node_before(document.root(), image_id, None)
            .unwrap();

        let styles = compute_styles(&document);
        let mut sizes = HashMap::new();

        if let Some(size) = intrinsic_size {
            sizes.insert(image_id, size);
        }

        let layout =
            layout_document_with_image_sizes(&document, &styles, LayoutOptions::new(800.0), &sizes);

        layout
            .get(image_id)
            .cloned()
            .expect("img should have a layout box")
    }

    #[test]
    fn image_uses_decoded_intrinsic_dimensions() {
        let image = image_layout(Vec::new(), Some((320, 180)));

        assert_eq!(image.content_box.width, 320.0);
        assert_eq!(image.content_box.height, 180.0);
    }

    #[test]
    fn image_preserves_aspect_ratio_when_only_width_is_explicit() {
        let image = image_layout(
            vec![Attribute {
                name: "width".to_owned(),
                value: "160".to_owned(),
            }],
            Some((320, 180)),
        );

        assert_eq!(image.content_box.width, 160.0);
        assert!((image.content_box.height - 90.0).abs() < 0.01);
    }

    #[test]
    fn block_image_uses_html_dimensions() {
        let mut document = Document::new();
        let image_id = document.create_element(
            "img",
            vec![
                Attribute {
                    name: "style".to_owned(),
                    value: "display: block".to_owned(),
                },
                Attribute {
                    name: "width".to_owned(),
                    value: "20".to_owned(),
                },
                Attribute {
                    name: "height".to_owned(),
                    value: "10".to_owned(),
                },
            ],
        );

        let root = document.root();
        document.insert_node_before(root, image_id, None).unwrap();

        let styles = compute_styles(&document);
        let layout = layout_document_with_image_sizes(
            &document,
            &styles,
            LayoutOptions::new(80.0),
            &HashMap::new(),
        );

        let image = layout
            .get(image_id)
            .expect("block img should have a layout box");

        assert_eq!(image.display, "block");
        assert_eq!(image.content_box.width, 20.0);
        assert_eq!(image.content_box.height, 10.0);
    }

    #[test]
    fn image_uses_default_object_size_before_decode() {
        let image = image_layout(Vec::new(), None);

        assert_eq!(image.content_box.width, 300.0);
        assert_eq!(image.content_box.height, 150.0);
    }

    fn video_layout(
        video_attributes: Vec<Attribute>,
        intrinsic_size: Option<(u32, u32)>,
    ) -> LayoutBox {
        let mut document = Document::new();
        let video_id = document.create_element("video", video_attributes);
        let root = document.root();

        document.insert_node_before(root, video_id, None).unwrap();

        let styles = compute_styles(&document);
        let mut sizes = HashMap::new();

        if let Some(size) = intrinsic_size {
            sizes.insert(video_id, size);
        }

        let layout =
            layout_document_with_image_sizes(&document, &styles, LayoutOptions::new(800.0), &sizes);

        layout
            .get(video_id)
            .cloned()
            .expect("video should have a layout box")
    }

    #[test]
    fn video_uses_default_object_size_before_metadata_loads() {
        let video = video_layout(Vec::new(), None);

        assert_eq!(video.content_box.width, 300.0);
        assert_eq!(video.content_box.height, 150.0);
    }

    #[test]
    fn video_uses_html_width_and_height_attributes() {
        let video = video_layout(
            vec![
                Attribute::new("width", "640"),
                Attribute::new("height", "360"),
            ],
            None,
        );

        assert_eq!(video.content_box.width, 640.0);
        assert_eq!(video.content_box.height, 360.0);
    }

    #[test]
    fn video_uses_intrinsic_dimensions_when_available() {
        let video = video_layout(Vec::new(), Some((1280, 720)));

        assert_eq!(video.content_box.width, 1280.0);
        assert_eq!(video.content_box.height, 720.0);
    }

    #[test]
    fn block_video_uses_html_dimensions() {
        let video = video_layout(
            vec![
                Attribute::new("style", "display: block"),
                Attribute::new("width", "320"),
                Attribute::new("height", "180"),
            ],
            None,
        );

        assert_eq!(video.display, "block");
        assert_eq!(video.content_box.width, 320.0);
        assert_eq!(video.content_box.height, 180.0);
    }
}
