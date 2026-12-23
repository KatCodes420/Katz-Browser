//! A small, independent CSS parser, selector matcher, and computed-style engine.
//!
//! The initial implementation supports ordinary style rules, declarations,
//! cascade importance/specificity/source order, inline styles, and a bounded
//! selector subset. Unsupported at-rules and pseudo-classes are ignored.

use std::collections::HashMap;

use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Specificity([u32; 4]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Combinator {
    Descendant,
    Child,
    AdjacentSibling,
    GeneralSibling,
}

#[derive(Clone, Debug)]
struct AttributeSelector {
    name: String,
    operator: AttributeOperator,
    value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttributeOperator {
    Exists,
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Clone, Debug)]
struct CompoundSelector {
    tag_name: Option<String>,
    ids: Vec<String>,
    classes: Vec<String>,
    attributes: Vec<AttributeSelector>,
    pseudo_classes: Vec<PseudoClass>,
}

#[derive(Clone, Debug)]
enum PseudoClass {
    Root,
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    NthChild(NthExpression),
    NthLastChild(NthExpression),
    NthOfType(NthExpression),
    NthLastOfType(NthExpression),
    Empty,
    Not(Box<CompoundSelector>),
}

#[derive(Clone, Copy, Debug)]
struct NthExpression {
    a: i64,
    b: i64,
}

#[derive(Clone, Debug)]
struct Selector {
    compounds: Vec<CompoundSelector>,
    combinators: Vec<Combinator>,
    specificity: Specificity,
}

#[derive(Clone, Debug)]
struct StyleRule {
    selectors: Vec<Selector>,
    declarations: Vec<Declaration>,
}

/// CSS @font-face font-display loading strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontDisplay {
    #[default]
    Auto,
    Block,
    Swap,
    Fallback,
    Optional,
}

fn parse_font_display(value: &str) -> FontDisplay {
    match value.trim().to_ascii_lowercase().as_str() {
        "block" => FontDisplay::Block,
        "swap" => FontDisplay::Swap,
        "fallback" => FontDisplay::Fallback,
        "optional" => FontDisplay::Optional,
        _ => FontDisplay::Auto,
    }
}

/// A parsed CSS @font-face rule.
///
/// The source descriptor is retained as CSS text. Resource selection and
/// fetching are handled by the browser layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontFaceRule {
    pub font_family: String,
    pub src: String,
    pub font_weight: String,
    pub font_style: String,
    /// Controls how this face is displayed while its resource is loading.
    pub font_display: FontDisplay,
    /// Unicode codepoint ranges covered by this face.
    pub unicode_range: String,
    /// URL of the stylesheet containing this rule, when externally loaded.
    pub base_url: Option<String>,
}

/// Media output target used when evaluating CSS media queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediaType {
    #[default]
    Screen,
    Print,
}

/// Explicit environment for media-query evaluation.
///
/// Missing viewport width means unknown, not an assumed device width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaContext {
    pub media_type: MediaType,
    pub viewport_width_px: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Stylesheet {
    rules: Vec<StyleRule>,
    font_faces: Vec<FontFaceRule>,
}

impl Stylesheet {
    pub fn parse(source: &str) -> Self {
        parse_stylesheet(source)
    }

    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Parsed @font-face declarations in stylesheet order.
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }
}

/// Parse ordinary CSS rules using the default screen environment.
pub fn parse_stylesheet(source: &str) -> Stylesheet {
    parse_stylesheet_with_media(source, MediaContext::default())
}

/// Parse a stylesheet while evaluating @media rules against an explicit
/// media environment. Nested matching @media blocks are supported.
pub fn parse_stylesheet_with_media(source: &str, media_context: MediaContext) -> Stylesheet {
    parse_stylesheet_with_media_and_base(source, media_context, None)
}

/// Parse a stylesheet while preserving its URL as the base for relative
/// resource references in descriptors such as @font-face src.
pub fn parse_stylesheet_with_media_and_base(
    source: &str,
    media_context: MediaContext,
    base_url: Option<String>,
) -> Stylesheet {
    let source = strip_comments(source);
    let mut font_faces = Vec::new();
    let rules = parse_stylesheet_rules(
        &source,
        &media_context,
        &mut font_faces,
        base_url.as_deref(),
    );
    Stylesheet { rules, font_faces }
}

fn parse_stylesheet_rules(
    source: &str,
    media_context: &MediaContext,
    font_faces: &mut Vec<FontFaceRule>,
    base_url: Option<&str>,
) -> Vec<StyleRule> {
    let bytes = source.as_bytes();
    let mut cursor = 0;
    let mut rules = Vec::new();

    while cursor < bytes.len() {
        while cursor < bytes.len() && (bytes[cursor].is_ascii_whitespace() || bytes[cursor] == b';')
        {
            cursor += 1;
        }

        if cursor >= bytes.len() {
            break;
        }

        let Some((delimiter, is_block)) = find_rule_delimiter(bytes, cursor) else {
            break;
        };

        if !is_block {
            cursor = delimiter + 1;
            continue;
        }

        let prelude = source[cursor..delimiter].trim();
        let Some(close) = find_matching_brace(bytes, delimiter) else {
            break;
        };

        let block = &source[delimiter + 1..close];

        if prelude.eq_ignore_ascii_case("@font-face") {
            if let Some(font_face) = parse_font_face_rule(block, base_url) {
                font_faces.push(font_face);
            }
        } else if let Some(query) = media_rule_query(prelude) {
            if media_query_matches(query, media_context) {
                rules.extend(parse_stylesheet_rules(
                    block,
                    media_context,
                    font_faces,
                    base_url,
                ));
            }
        } else if let Some(condition) = supports_rule_condition(prelude) {
            if supports_condition_matches(condition) {
                rules.extend(parse_stylesheet_rules(
                    block,
                    media_context,
                    font_faces,
                    base_url,
                ));
            }
        } else if !prelude.starts_with('@') {
            let selectors = parse_selector_list(prelude);
            let declarations = parse_declarations(block);

            if !selectors.is_empty() && !declarations.is_empty() {
                rules.push(StyleRule {
                    selectors,
                    declarations,
                });
            }
        }

        cursor = close + 1;
    }

    rules
}

fn parse_font_face_rule(source: &str, base_url: Option<&str>) -> Option<FontFaceRule> {
    let declarations = parse_declarations(source);

    let descriptor = |name: &str| {
        declarations
            .iter()
            .rev()
            .find(|declaration| declaration.property.eq_ignore_ascii_case(name))
            .map(|declaration| declaration.value.trim())
    };

    let family_value = descriptor("font-family")?;
    let font_family = if family_value.starts_with('"') || family_value.starts_with('\'') {
        let quote = family_value.chars().next()?;
        if !family_value.ends_with(quote) || family_value.len() < 2 {
            return None;
        }
        family_value[1..family_value.len() - 1].trim().to_owned()
    } else {
        family_value.to_owned()
    };

    let src = descriptor("src")?.to_owned();

    if font_family.is_empty() || !src.to_ascii_lowercase().contains("url(") {
        return None;
    }

    Some(FontFaceRule {
        font_family,
        src,
        font_weight: descriptor("font-weight").unwrap_or("normal").to_owned(),
        font_style: descriptor("font-style").unwrap_or("normal").to_owned(),
        font_display: descriptor("font-display")
            .map(parse_font_display)
            .unwrap_or_default(),
        unicode_range: descriptor("unicode-range")
            .unwrap_or("U+0-10FFFF")
            .to_owned(),
        base_url: base_url.map(str::to_owned),
    })
}

fn media_rule_query(prelude: &str) -> Option<&str> {
    let prelude = prelude.trim();
    let name = prelude.get(..6)?;

    if !name.eq_ignore_ascii_case("@media") {
        return None;
    }

    let rest = prelude.get(6..)?;
    if !rest
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_whitespace() || character == '(')
    {
        return None;
    }

    Some(rest.trim())
}

fn supports_rule_condition(prelude: &str) -> Option<&str> {
    let prelude = prelude.trim();
    let name = prelude.get(..9)?;

    if !name.eq_ignore_ascii_case("@supports") {
        return None;
    }

    let rest = prelude.get(9..)?;
    if !rest
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_whitespace() || character == '(')
    {
        return None;
    }

    Some(rest.trim())
}

/// Evaluate the declaration-based subset of CSS supports conditions
/// implemented by Katz. Unsupported properties, values, and syntax return false.
pub fn supports_condition_matches(condition: &str) -> bool {
    supports_condition_matches_at_depth(condition.trim(), 0)
}

fn supports_condition_matches_at_depth(condition: &str, depth: usize) -> bool {
    if condition.is_empty() || depth >= 64 {
        return false;
    }

    let and_parts = split_top_level_keyword(condition, "and");
    let or_parts = split_top_level_keyword(condition, "or");

    // CSS requires explicit parentheses when combining `and` and `or`.
    if and_parts.len() > 1 && or_parts.len() > 1 {
        return false;
    }

    if or_parts.len() > 1 {
        if or_parts.iter().any(|part| part.trim().is_empty()) {
            return false;
        }

        return or_parts
            .iter()
            .any(|part| supports_condition_matches_at_depth(part.trim(), depth + 1));
    }

    if and_parts.len() > 1 {
        return and_parts
            .iter()
            .all(|part| supports_condition_matches_at_depth(part.trim(), depth + 1));
    }

    let condition = condition.trim();

    if condition
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("not"))
    {
        let remainder = condition.get(3..).unwrap_or("");
        if remainder
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_whitespace())
        {
            let nested = remainder.trim();

            let begins_with_not = nested
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("not"))
                && nested
                    .get(3..)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(|character| character.is_ascii_whitespace());

            if nested.is_empty() || begins_with_not || !supports_condition_is_well_formed(nested) {
                return false;
            }

            return !supports_condition_matches_at_depth(nested, depth + 1);
        }
    }

    if let Some(inner) = strip_outer_parentheses(condition) {
        if find_top_level_colon(inner).is_some() {
            return supports_declaration_matches(inner);
        }

        return supports_condition_matches_at_depth(inner.trim(), depth + 1);
    }

    false
}

fn supports_condition_is_well_formed(condition: &str) -> bool {
    strip_outer_parentheses(condition).is_some()
}

fn supports_declaration_matches(source: &str) -> bool {
    let declarations = parse_declarations(source);

    if declarations.len() != 1 {
        return false;
    }

    let declaration = &declarations[0];
    if declaration.important {
        return false;
    }

    let value = declaration.value.trim().to_ascii_lowercase();
    let css_wide_keyword = matches!(value.as_str(), "inherit" | "initial" | "unset");

    match declaration.property.as_str() {
        "display" => {
            css_wide_keyword
                || matches!(
                    value.as_str(),
                    "none"
                        | "block"
                        | "inline"
                        | "inline-block"
                        | "list-item"
                        | "table"
                        | "table-row"
                        | "table-cell"
                        | "table-row-group"
                        | "table-header-group"
                        | "table-footer-group"
                        | "table-caption"
                        | "table-column"
                        | "table-column-group"
                )
        }
        "visibility" => {
            css_wide_keyword || matches!(value.as_str(), "visible" | "hidden" | "collapse")
        }
        _ => false,
    }
}

fn strip_outer_parentheses(source: &str) -> Option<&str> {
    let bytes = source.as_bytes();

    if bytes.first().copied()? != b'(' || bytes.last().copied()? != b')' {
        return None;
    }

    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;

    for (index, byte) in bytes.iter().copied().enumerate() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
            continue;
        }

        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;

                if depth == 0 && index != bytes.len() - 1 {
                    return None;
                }
            }
            _ => {}
        }
    }

    if depth == 0 && quote.is_none() {
        Some(&source[1..source.len() - 1])
    } else {
        None
    }
}

fn split_top_level_keyword<'a>(source: &'a str, keyword: &str) -> Vec<&'a str> {
    let bytes = source.as_bytes();
    let keyword = keyword.as_bytes();

    let mut pieces = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;

    while index < bytes.len() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if bytes[index] == b'\\' {
                escaped = true;
            } else if bytes[index] == active_quote {
                quote = None;
            }

            index += 1;
            continue;
        }

        match bytes[index] {
            b'"' | b'\'' => {
                quote = Some(bytes[index]);
                index += 1;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }

        let end = index + keyword.len();

        let matches_keyword = depth == 0
            && end <= bytes.len()
            && bytes[index..end].eq_ignore_ascii_case(keyword)
            && (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && (end == bytes.len() || bytes[end].is_ascii_whitespace());

        if matches_keyword {
            pieces.push(&source[start..index]);
            index = end;
            start = end;
        } else {
            index += 1;
        }
    }

    pieces.push(&source[start..]);
    pieces
}

/// Evaluate a supported CSS media query against an explicit environment.
///
/// Supports screen, print, all, comma-separated alternatives, `and`,
/// `not`, `only`, min-width, and max-width in CSS pixels.
pub fn media_query_matches(query: &str, context: &MediaContext) -> bool {
    let query = query.trim();

    if query.is_empty() {
        return true;
    }

    split_top_level(query, ',')
        .iter()
        .any(|alternative| media_query_matches_one(alternative.trim(), context).unwrap_or(false))
}

fn media_query_matches_one(query: &str, context: &MediaContext) -> Option<bool> {
    let mut query = query.trim();
    let mut negate = false;

    if query
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("only "))
    {
        query = query.get(5..)?;
    } else if query
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("not "))
    {
        negate = true;
        query = query.get(4..)?;
    }

    let components = split_media_query_and(query);
    let first = components.first()?.trim();

    let (mut matches, feature_start) = if first.starts_with('(') {
        (true, 0)
    } else {
        let media_matches = match first.to_ascii_lowercase().as_str() {
            "all" => true,
            "screen" => context.media_type == MediaType::Screen,
            "print" => context.media_type == MediaType::Print,
            _ => return None,
        };

        (media_matches, 1)
    };

    for component in components.iter().skip(feature_start) {
        matches &= media_feature_matches(component.trim(), context)?;
    }

    Some(if negate { !matches } else { matches })
}

fn split_media_query_and(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    let mut components = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }

        let is_and = depth == 0
            && index + 3 <= bytes.len()
            && bytes[index..index + 3].eq_ignore_ascii_case(b"and")
            && (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && (index + 3 == bytes.len() || bytes[index + 3].is_ascii_whitespace());

        if is_and {
            components.push(source[start..index].trim());
            index += 3;
            start = index;
        } else {
            index += 1;
        }
    }

    components.push(source[start..].trim());
    components
}

fn media_feature_matches(component: &str, context: &MediaContext) -> Option<bool> {
    let inner = component.strip_prefix('(')?.strip_suffix(')')?.trim();

    let (feature, value) = inner.split_once(':')?;
    let required_width = parse_media_width(value)?;
    let viewport_width = context.viewport_width_px? as f64;

    match feature.trim().to_ascii_lowercase().as_str() {
        "min-width" => Some(viewport_width >= required_width),
        "max-width" => Some(viewport_width <= required_width),
        _ => None,
    }
}

fn parse_media_width(value: &str) -> Option<f64> {
    let value = value.trim();

    let numeric = if value.ends_with("px") {
        value.strip_suffix("px")?.trim()
    } else if value == "0" {
        "0"
    } else {
        return None;
    };

    let width = numeric.parse::<f64>().ok()?;

    if !width.is_finite() || width < 0.0 {
        return None;
    }

    Some(width)
}

/// Parse declarations from an inline style attribute or a rule block.
pub fn parse_style_attribute(source: &str) -> Vec<Declaration> {
    parse_declarations(source)
}

fn strip_comments(source: &str) -> String {
    let chars = source.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(source.len());
    let mut index = 0;
    let mut quote = None;
    let mut escaped = false;

    while index < chars.len() {
        let character = chars[index];

        if let Some(active_quote) = quote {
            output.push(character);

            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active_quote {
                quote = None;
            }

            index += 1;
            continue;
        }

        if character == '"' || character == '\'' {
            quote = Some(character);
            output.push(character);
            index += 1;
            continue;
        }

        if character == '/' && chars.get(index + 1).copied() == Some('*') {
            index += 2;

            while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                index += 1;
            }

            index = (index + 2).min(chars.len());
            continue;
        }

        output.push(character);
        index += 1;
    }

    output
}

fn find_rule_delimiter(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut quote = None;
    let mut escaped = false;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;

    for (index, byte) in bytes.iter().copied().enumerate().skip(start) {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
            continue;
        }

        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'(' => parentheses += 1,
            b')' => parentheses = parentheses.saturating_sub(1),
            b'[' => brackets += 1,
            b']' => brackets = brackets.saturating_sub(1),
            b'{' if parentheses == 0 && brackets == 0 => {
                return Some((index, true));
            }
            b';' if parentheses == 0 && brackets == 0 => {
                return Some((index, false));
            }
            b'}' if parentheses == 0 && brackets == 0 => {
                return Some((index, false));
            }
            _ => {}
        }
    }

    None
}

fn find_matching_brace(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut quote = None;
    let mut escaped = false;

    for (index, byte) in bytes.iter().copied().enumerate().skip(open + 1) {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
            continue;
        }

        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }

    None
}

fn split_top_level(source: &str, delimiter: char) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;

    for (index, character) in source.char_indices() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active_quote {
                quote = None;
            }
            continue;
        }

        match character {
            '"' | '\'' => quote = Some(character),
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            _ if character == delimiter && parentheses == 0 && brackets == 0 => {
                pieces.push(&source[start..index]);
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }

    pieces.push(&source[start..]);
    pieces
}

fn find_top_level_colon(source: &str) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;

    for (index, character) in source.char_indices() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active_quote {
                quote = None;
            }
            continue;
        }

        match character {
            '"' | '\'' => quote = Some(character),
            '(' => parentheses += 1,
            ')' => parentheses = parentheses.saturating_sub(1),
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            ':' if parentheses == 0 && brackets == 0 => return Some(index),
            _ => {}
        }
    }

    None
}

fn parse_declarations(source: &str) -> Vec<Declaration> {
    let source = strip_comments(source);
    let mut declarations = Vec::new();

    for part in split_top_level(&source, ';') {
        let part = part.trim();

        let Some(colon) = find_top_level_colon(part) else {
            continue;
        };

        let property = part[..colon].trim().to_ascii_lowercase();
        let mut value = part[colon + 1..].trim().to_owned();

        if property.is_empty()
            || !property
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            continue;
        }

        let lower_value = value.to_ascii_lowercase();
        let important = lower_value.trim_end().ends_with("!important");

        if important {
            if let Some(position) = lower_value.rfind("!important") {
                value.truncate(position);
                value = value.trim().to_owned();
            }
        }

        if !value.is_empty() {
            declarations.push(Declaration {
                property,
                value,
                important,
            });
        }
    }

    declarations
}

fn parse_selector_list(source: &str) -> Vec<Selector> {
    split_top_level(source, ',')
        .into_iter()
        .filter_map(parse_selector)
        .collect()
}

fn is_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'-')
}

fn is_name_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn consume_name(bytes: &[u8], position: &mut usize) -> Option<String> {
    if !bytes.get(*position).copied().is_some_and(is_name_start) {
        return None;
    }

    let start = *position;
    *position += 1;

    while bytes.get(*position).copied().is_some_and(is_name_continue) {
        *position += 1;
    }

    std::str::from_utf8(&bytes[start..*position])
        .ok()
        .map(str::to_owned)
}

fn parse_attribute_selector(input: &str) -> Option<AttributeSelector> {
    let input = input.trim();
    let operators = [
        ("~=", AttributeOperator::Includes),
        ("|=", AttributeOperator::DashMatch),
        ("^=", AttributeOperator::Prefix),
        ("$=", AttributeOperator::Suffix),
        ("*=", AttributeOperator::Substring),
        ("=", AttributeOperator::Equals),
    ];

    for (token, operator) in operators {
        if let Some(position) = input.find(token) {
            let name = input[..position].trim();
            let raw_value = input[position + token.len()..].trim();

            if name.is_empty() || raw_value.is_empty() {
                return None;
            }

            let value = raw_value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    raw_value
                        .strip_prefix('\'')
                        .and_then(|value| value.strip_suffix('\''))
                })
                .unwrap_or(raw_value)
                .to_owned();

            return Some(AttributeSelector {
                name: name.to_ascii_lowercase(),
                operator,
                value: Some(value),
            });
        }
    }

    if input.is_empty() || !input.bytes().all(is_name_continue) {
        return None;
    }

    Some(AttributeSelector {
        name: input.to_ascii_lowercase(),
        operator: AttributeOperator::Exists,
        value: None,
    })
}

fn consume_parenthesized<'a>(bytes: &'a [u8], position: &mut usize) -> Option<&'a [u8]> {
    if bytes.get(*position) != Some(&b'(') {
        return None;
    }

    *position += 1;
    let start = *position;
    let mut depth = 1usize;
    let mut quote = None;
    let mut escaped = false;

    while let Some(byte) = bytes.get(*position).copied() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }

            *position += 1;
            continue;
        }

        match byte {
            b'"' | b'\'' => quote = Some(byte),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    let end = *position;
                    *position += 1;
                    return Some(&bytes[start..end]);
                }
            }
            _ => {}
        }

        *position += 1;
    }

    None
}

fn parse_nth_expression(input: &str) -> Option<NthExpression> {
    let compact = input
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .flat_map(char::to_lowercase)
        .collect::<String>();

    match compact.as_str() {
        "odd" => return Some(NthExpression { a: 2, b: 1 }),
        "even" => return Some(NthExpression { a: 2, b: 0 }),
        _ => {}
    }

    if let Some(n_position) = compact.find('n') {
        if compact[n_position + 1..].contains('n') {
            return None;
        }

        let coefficient = &compact[..n_position];
        let offset = &compact[n_position + 1..];

        let a = match coefficient {
            "" | "+" => 1,
            "-" => -1,
            value => value.parse::<i64>().ok()?,
        };

        let b = if offset.is_empty() {
            0
        } else {
            offset.parse::<i64>().ok()?
        };

        Some(NthExpression { a, b })
    } else {
        Some(NthExpression {
            a: 0,
            b: compact.parse::<i64>().ok()?,
        })
    }
}

fn nth_expression_matches(expression: NthExpression, index: usize) -> bool {
    let index = index as i64;

    if expression.a == 0 {
        return index == expression.b;
    }

    let Some(difference) = index.checked_sub(expression.b) else {
        return false;
    };

    difference.checked_rem(expression.a) == Some(0)
        && difference
            .checked_div(expression.a)
            .is_some_and(|quotient| quotient >= 0)
}

fn parse_pseudo_class(name: &str, argument: Option<&[u8]>) -> Option<PseudoClass> {
    match name {
        "root" if argument.is_none() => Some(PseudoClass::Root),
        "first-child" if argument.is_none() => Some(PseudoClass::FirstChild),
        "last-child" if argument.is_none() => Some(PseudoClass::LastChild),
        "only-child" if argument.is_none() => Some(PseudoClass::OnlyChild),
        "first-of-type" if argument.is_none() => Some(PseudoClass::FirstOfType),
        "last-of-type" if argument.is_none() => Some(PseudoClass::LastOfType),
        "only-of-type" if argument.is_none() => Some(PseudoClass::OnlyOfType),
        "empty" if argument.is_none() => Some(PseudoClass::Empty),

        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
            let input = std::str::from_utf8(argument?).ok()?;
            let expression = parse_nth_expression(input)?;

            match name {
                "nth-child" => Some(PseudoClass::NthChild(expression)),
                "nth-last-child" => Some(PseudoClass::NthLastChild(expression)),
                "nth-of-type" => Some(PseudoClass::NthOfType(expression)),
                "nth-last-of-type" => Some(PseudoClass::NthLastOfType(expression)),
                _ => None,
            }
        }

        "not" => {
            let input = std::str::from_utf8(argument?).ok()?.trim();
            let bytes = input.as_bytes();
            let mut cursor = 0;
            let compound = parse_compound_selector(bytes, &mut cursor)?;

            if cursor != bytes.len() {
                return None;
            }

            Some(PseudoClass::Not(Box::new(compound)))
        }

        _ => None,
    }
}

fn parse_compound_selector(bytes: &[u8], position: &mut usize) -> Option<CompoundSelector> {
    let mut result = CompoundSelector {
        tag_name: None,
        ids: Vec::new(),
        classes: Vec::new(),
        attributes: Vec::new(),
        pseudo_classes: Vec::new(),
    };

    if bytes.get(*position) == Some(&b'*') {
        result.tag_name = Some("*".to_owned());
        *position += 1;
    } else if bytes.get(*position).copied().is_some_and(is_name_start) {
        result.tag_name = Some(consume_name(bytes, position)?);
    }

    while let Some(byte) = bytes.get(*position).copied() {
        match byte {
            b'#' | b'.' => {
                *position += 1;
                let name = consume_name(bytes, position)?;

                if byte == b'#' {
                    result.ids.push(name);
                } else {
                    result.classes.push(name);
                }
            }
            b'[' => {
                *position += 1;
                let start = *position;
                let mut quote = None;

                while let Some(byte) = bytes.get(*position).copied() {
                    if let Some(active_quote) = quote {
                        if byte == active_quote {
                            quote = None;
                        }
                    } else if byte == b'"' || byte == b'\'' {
                        quote = Some(byte);
                    } else if byte == b']' {
                        break;
                    }
                    *position += 1;
                }

                if bytes.get(*position) != Some(&b']') {
                    return None;
                }

                let content = std::str::from_utf8(&bytes[start..*position]).ok()?;
                result.attributes.push(parse_attribute_selector(content)?);
                *position += 1;
            }
            b':' => {
                *position += 1;
                let name = consume_name(bytes, position)?.to_ascii_lowercase();

                let argument = if bytes.get(*position) == Some(&b'(') {
                    Some(consume_parenthesized(bytes, position)?)
                } else {
                    None
                };

                result
                    .pseudo_classes
                    .push(parse_pseudo_class(&name, argument)?);
            }
            byte if byte.is_ascii_whitespace() || byte == b'>' => break,
            _ => return None,
        }
    }

    if result.tag_name.is_none()
        && result.ids.is_empty()
        && result.classes.is_empty()
        && result.attributes.is_empty()
        && result.pseudo_classes.is_empty()
    {
        return None;
    }

    Some(result)
}

fn parse_selector(source: &str) -> Option<Selector> {
    let source = source.trim();
    if source.is_empty() {
        return None;
    }

    let bytes = source.as_bytes();
    let mut position = 0;
    let mut compounds = Vec::new();
    let mut combinators = Vec::new();

    while position < bytes.len() {
        let mut had_whitespace = false;

        while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
            position += 1;
            had_whitespace = true;
        }

        if position >= bytes.len() {
            break;
        }

        if !compounds.is_empty() {
            if bytes[position] == b'>' {
                position += 1;

                while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
                    position += 1;
                }

                combinators.push(Combinator::Child);
            } else if bytes[position] == b'+' {
                position += 1;

                while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
                    position += 1;
                }

                combinators.push(Combinator::AdjacentSibling);
            } else if bytes[position] == b'~' {
                position += 1;

                while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
                    position += 1;
                }

                combinators.push(Combinator::GeneralSibling);
            } else if had_whitespace {
                combinators.push(Combinator::Descendant);
            } else {
                return None;
            }

            if position >= bytes.len() {
                return None;
            }
        }

        let start = position;
        let compound = parse_compound_selector(bytes, &mut position)?;
        if position == start {
            return None;
        }
        compounds.push(compound);
    }

    if compounds.is_empty() || combinators.len() + 1 != compounds.len() {
        return None;
    }

    let mut specificity = Specificity::default();

    for compound in &compounds {
        let contribution = compound_specificity(compound);

        for index in 0..specificity.0.len() {
            specificity.0[index] = specificity.0[index].saturating_add(contribution.0[index]);
        }
    }

    Some(Selector {
        compounds,
        combinators,
        specificity,
    })
}

fn compound_specificity(compound: &CompoundSelector) -> Specificity {
    let mut result = Specificity([
        0,
        compound.ids.len() as u32,
        (compound.classes.len() + compound.attributes.len()) as u32,
        u32::from(compound.tag_name.as_deref().is_some_and(|tag| tag != "*")),
    ]);

    for pseudo in &compound.pseudo_classes {
        match pseudo {
            PseudoClass::Not(argument) => {
                let contribution = compound_specificity(argument);

                for index in 0..result.0.len() {
                    result.0[index] = result.0[index].saturating_add(contribution.0[index]);
                }
            }
            _ => result.0[2] = result.0[2].saturating_add(1),
        }
    }

    result
}

fn attribute_value<'a>(document: &'a Document, id: NodeId, name: &str) -> Option<&'a str> {
    let element = document.get(id)?.element()?;

    element
        .attributes
        .iter()
        .find(|attribute| {
            if element.namespace == ElementNamespace::Html {
                attribute.name.eq_ignore_ascii_case(name)
            } else {
                attribute.name == name
            }
        })
        .map(|attribute| attribute.value.as_str())
}

fn matches_attribute(actual: Option<&str>, selector: &AttributeSelector) -> bool {
    let Some(actual) = actual else {
        return false;
    };

    let Some(expected) = selector.value.as_deref() else {
        return selector.operator == AttributeOperator::Exists;
    };

    match selector.operator {
        AttributeOperator::Exists => true,
        AttributeOperator::Equals => actual == expected,
        AttributeOperator::Includes => actual
            .split_ascii_whitespace()
            .any(|token| token == expected),
        AttributeOperator::DashMatch => {
            actual == expected
                || actual
                    .strip_prefix(expected)
                    .is_some_and(|tail| tail.starts_with('-'))
        }
        AttributeOperator::Prefix => actual.starts_with(expected),
        AttributeOperator::Suffix => actual.ends_with(expected),
        AttributeOperator::Substring => actual.contains(expected),
    }
}

fn element_sibling_position(document: &Document, id: NodeId) -> Option<(usize, usize)> {
    let node = document.get(id)?;
    let parent_id = node.parent()?;
    let parent = document.get(parent_id)?;

    let elements = parent
        .children()
        .iter()
        .copied()
        .filter(|child_id| {
            document
                .get(*child_id)
                .is_some_and(|child| child.element().is_some())
        })
        .collect::<Vec<_>>();

    let position = elements.iter().position(|child_id| *child_id == id)?;
    Some((position + 1, elements.len()))
}

fn element_sibling_type_position(document: &Document, id: NodeId) -> Option<(usize, usize)> {
    let node = document.get(id)?;
    let element = node.element()?;
    let parent_id = node.parent()?;
    let parent = document.get(parent_id)?;

    let mut position = 0;
    let mut count = 0;

    for sibling_id in parent.children() {
        let Some(sibling) = document.get(*sibling_id) else {
            continue;
        };
        let Some(sibling_element) = sibling.element() else {
            continue;
        };

        let same_type = element.namespace == sibling_element.namespace
            && if element.namespace == ElementNamespace::Html {
                element
                    .tag_name
                    .eq_ignore_ascii_case(&sibling_element.tag_name)
            } else {
                element.tag_name == sibling_element.tag_name
            };

        if same_type {
            count += 1;

            if *sibling_id == id {
                position = count;
            }
        }
    }

    (position > 0).then_some((position, count))
}

fn matches_pseudo_class(document: &Document, id: NodeId, pseudo: &PseudoClass) -> bool {
    let Some(node) = document.get(id) else {
        return false;
    };

    match pseudo {
        PseudoClass::Root => node
            .parent()
            .and_then(|parent| document.get(parent))
            .is_some_and(|parent| matches!(parent.kind(), NodeKind::Document)),

        PseudoClass::FirstChild => {
            element_sibling_position(document, id).is_some_and(|(position, _)| position == 1)
        }

        PseudoClass::LastChild => element_sibling_position(document, id)
            .is_some_and(|(position, count)| position == count),

        PseudoClass::OnlyChild => {
            element_sibling_position(document, id).is_some_and(|(_, count)| count == 1)
        }

        PseudoClass::FirstOfType => {
            element_sibling_type_position(document, id).is_some_and(|(position, _)| position == 1)
        }

        PseudoClass::LastOfType => element_sibling_type_position(document, id)
            .is_some_and(|(position, count)| position == count),

        PseudoClass::OnlyOfType => {
            element_sibling_type_position(document, id).is_some_and(|(_, count)| count == 1)
        }

        PseudoClass::NthChild(expression) => element_sibling_position(document, id)
            .is_some_and(|(position, _)| nth_expression_matches(*expression, position)),

        PseudoClass::NthLastChild(expression) => element_sibling_position(document, id)
            .is_some_and(|(position, count)| {
                nth_expression_matches(*expression, count - position + 1)
            }),

        PseudoClass::NthOfType(expression) => element_sibling_type_position(document, id)
            .is_some_and(|(position, _)| nth_expression_matches(*expression, position)),

        PseudoClass::NthLastOfType(expression) => element_sibling_type_position(document, id)
            .is_some_and(|(position, count)| {
                nth_expression_matches(*expression, count - position + 1)
            }),

        PseudoClass::Empty => node.children().iter().all(|child_id| {
            document
                .get(*child_id)
                .is_some_and(|child| match child.kind() {
                    NodeKind::Element(_) => false,
                    NodeKind::Text(text) => text.is_empty(),
                    _ => true,
                })
        }),

        PseudoClass::Not(argument) => !matches_compound(document, id, argument),
    }
}

fn matches_compound(document: &Document, id: NodeId, selector: &CompoundSelector) -> bool {
    let Some(element) = document.get(id).and_then(|node| node.element()) else {
        return false;
    };

    if let Some(tag) = selector.tag_name.as_deref() {
        if tag != "*" {
            let tag_matches = if element.namespace == ElementNamespace::Html {
                element.tag_name.eq_ignore_ascii_case(tag)
            } else {
                element.tag_name == tag
            };

            if !tag_matches {
                return false;
            }
        }
    }

    if !selector.ids.is_empty() {
        let Some(actual_id) = attribute_value(document, id, "id") else {
            return false;
        };

        if !selector.ids.iter().all(|expected| actual_id == expected) {
            return false;
        }
    }

    if !selector.classes.is_empty() {
        let Some(actual_classes) = attribute_value(document, id, "class") else {
            return false;
        };

        if !selector.classes.iter().all(|expected| {
            actual_classes
                .split_ascii_whitespace()
                .any(|actual| actual == expected)
        }) {
            return false;
        }
    }

    selector.attributes.iter().all(|attribute| {
        matches_attribute(attribute_value(document, id, &attribute.name), attribute)
    }) && selector
        .pseudo_classes
        .iter()
        .all(|pseudo| matches_pseudo_class(document, id, pseudo))
}

fn previous_element_siblings(document: &Document, id: NodeId) -> Vec<NodeId> {
    let Some(node) = document.get(id) else {
        return Vec::new();
    };
    let Some(parent_id) = node.parent() else {
        return Vec::new();
    };
    let Some(parent) = document.get(parent_id) else {
        return Vec::new();
    };

    let mut siblings = Vec::new();

    for sibling_id in parent.children() {
        if *sibling_id == id {
            break;
        }

        if document
            .get(*sibling_id)
            .is_some_and(|sibling| sibling.element().is_some())
        {
            siblings.push(*sibling_id);
        }
    }

    siblings.reverse();
    siblings
}

fn matches_selector_at(
    document: &Document,
    id: NodeId,
    selector: &Selector,
    compound_index: usize,
) -> bool {
    if !matches_compound(document, id, &selector.compounds[compound_index]) {
        return false;
    }

    if compound_index == 0 {
        return true;
    }

    let Some(node) = document.get(id) else {
        return false;
    };

    match selector.combinators[compound_index - 1] {
        Combinator::Child => node.parent().is_some_and(|parent| {
            matches_selector_at(document, parent, selector, compound_index - 1)
        }),
        Combinator::Descendant => {
            let mut ancestor = node.parent();

            while let Some(parent) = ancestor {
                if matches_selector_at(document, parent, selector, compound_index - 1) {
                    return true;
                }

                ancestor = document
                    .get(parent)
                    .and_then(|parent_node| parent_node.parent());
            }

            false
        }
        Combinator::AdjacentSibling => {
            previous_element_siblings(document, id)
                .first()
                .is_some_and(|sibling| {
                    matches_selector_at(document, *sibling, selector, compound_index - 1)
                })
        }
        Combinator::GeneralSibling => previous_element_siblings(document, id)
            .into_iter()
            .any(|sibling| matches_selector_at(document, sibling, selector, compound_index - 1)),
    }
}

fn matching_specificity(document: &Document, id: NodeId, rule: &StyleRule) -> Option<Specificity> {
    rule.selectors
        .iter()
        .filter(|selector| {
            matches_selector_at(document, id, selector, selector.compounds.len() - 1)
        })
        .map(|selector| selector.specificity)
        .max()
}

#[derive(Clone, Debug)]
struct CascadeWinner {
    important: bool,
    specificity: Specificity,
    order: usize,
    value: String,
}

fn consider_declaration(
    winners: &mut HashMap<String, CascadeWinner>,
    declaration: &Declaration,
    specificity: Specificity,
    order: usize,
) {
    let candidate = CascadeWinner {
        important: declaration.important,
        specificity,
        order,
        value: declaration.value.clone(),
    };

    let replace = winners.get(&declaration.property).is_none_or(|current| {
        (candidate.important, candidate.specificity, candidate.order)
            > (current.important, current.specificity, current.order)
    });

    if replace {
        winners.insert(declaration.property.clone(), candidate);
    }
}

#[derive(Clone, Debug, Default)]
pub struct ComputedStyle {
    values: HashMap<String, String>,
}

impl ComputedStyle {
    pub fn get(&self, property: &str) -> Option<&str> {
        self.values
            .get(&property.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Iterate over computed CSS property names and values.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn display(&self) -> Option<&str> {
        self.get("display")
    }

    /// Return the computed overflow-x and overflow-y values.
    ///
    /// CSS couples the two axes: when one axis is neither visible nor clip,
    /// visible on the other axis computes to auto and clip computes to hidden.
    pub fn overflow_axes(&self) -> (String, String) {
        let shorthand = self.get("overflow").unwrap_or("visible");

        let mut overflow_x = self
            .get("overflow-x")
            .unwrap_or(shorthand)
            .trim()
            .to_ascii_lowercase();

        let mut overflow_y = self
            .get("overflow-y")
            .unwrap_or(shorthand)
            .trim()
            .to_ascii_lowercase();

        if !matches!(overflow_x.as_str(), "visible" | "clip") {
            match overflow_y.as_str() {
                "visible" => overflow_y = "auto".to_owned(),
                "clip" => overflow_y = "hidden".to_owned(),
                _ => {}
            }
        } else if !matches!(overflow_y.as_str(), "visible" | "clip") {
            match overflow_x.as_str() {
                "visible" => overflow_x = "auto".to_owned(),
                "clip" => overflow_x = "hidden".to_owned(),
                _ => {}
            }
        }

        (overflow_x, overflow_y)
    }

    pub fn visibility(&self) -> &str {
        self.get("visibility").unwrap_or("visible")
    }
}

#[derive(Clone, Debug, Default)]
pub struct ComputedStyles {
    entries: HashMap<NodeId, ComputedStyle>,
    font_faces: Vec<FontFaceRule>,
}

impl ComputedStyles {
    pub fn get(&self, id: NodeId) -> Option<&ComputedStyle> {
        self.entries.get(&id)
    }

    /// Font faces collected from the document's applicable stylesheets.
    pub fn font_faces(&self) -> &[FontFaceRule] {
        &self.font_faces
    }

    /// Check visibility on the node and all display:none ancestors.
    pub fn is_visible(&self, document: &Document, id: NodeId) -> bool {
        let Some(style) = self.entries.get(&id) else {
            return false;
        };

        if matches!(
            style.visibility().to_ascii_lowercase().as_str(),
            "hidden" | "collapse"
        ) {
            return false;
        }

        self.is_displayed(document, id)
    }

    /// Check display-tree participation and the HTML hidden attribute,
    /// independently of visibility. Descendants can override visibility.
    pub fn is_displayed(&self, document: &Document, id: NodeId) -> bool {
        let mut current = Some(id);

        while let Some(current_id) = current {
            let Some(node) = document.get(current_id) else {
                return false;
            };

            if self
                .entries
                .get(&current_id)
                .and_then(ComputedStyle::display)
                .is_some_and(|display| display.eq_ignore_ascii_case("none"))
            {
                return false;
            }

            current = node.parent();
        }

        true
    }
}

/// Compute styles using the default screen environment with unknown width.
pub fn compute_styles(document: &Document) -> ComputedStyles {
    compute_styles_for_media(document, MediaContext::default())
}

/// Compute styles using an explicit media environment.
pub fn compute_styles_for_media(
    document: &Document,
    media_context: MediaContext,
) -> ComputedStyles {
    compute_styles_with_external_stylesheets_and_media(document, &[], media_context)
}

/// Compute styles using externally fetched stylesheets with default media.
pub fn compute_styles_with_external_stylesheets(
    document: &Document,
    external_stylesheets: &[(NodeId, String)],
) -> ComputedStyles {
    compute_styles_with_external_stylesheets_and_media(
        document,
        external_stylesheets,
        MediaContext::default(),
    )
}

/// Compute styles using external sheets and an explicit media environment.
/// External sheet rules retain their matching link element's document order.
pub fn compute_styles_with_external_stylesheets_and_media(
    document: &Document,
    external_stylesheets: &[(NodeId, String)],
    media_context: MediaContext,
) -> ComputedStyles {
    let external_with_bases = external_stylesheets
        .iter()
        .map(|(node_id, source)| (*node_id, source.clone(), None))
        .collect::<Vec<_>>();

    compute_styles_with_external_stylesheets_and_media_and_bases(
        document,
        &external_with_bases,
        media_context,
    )
}

/// Compute styles using external sheets and their final response URLs.
/// Those URLs become the bases for relative @font-face resource references.
pub fn compute_styles_with_external_stylesheets_and_media_and_bases(
    document: &Document,
    external_stylesheets: &[(NodeId, String, Option<String>)],
    media_context: MediaContext,
) -> ComputedStyles {
    let stylesheets = collect_stylesheets(document, external_stylesheets, &media_context);

    let font_faces = stylesheets
        .iter()
        .flat_map(|stylesheet| stylesheet.font_faces.iter().cloned())
        .collect::<Vec<_>>();

    let rules = stylesheets
        .into_iter()
        .flat_map(|stylesheet| stylesheet.rules)
        .collect::<Vec<_>>();

    let mut computed = ComputedStyles {
        font_faces,
        ..ComputedStyles::default()
    };
    compute_node(
        document,
        document.root(),
        "visible",
        None,
        "black",
        &rules,
        &mut computed,
    );

    computed
}

fn collect_stylesheets(
    document: &Document,
    external_stylesheets: &[(NodeId, String, Option<String>)],
    media_context: &MediaContext,
) -> Vec<Stylesheet> {
    let mut sheets = Vec::new();
    let mut pending = vec![document.root()];

    while let Some(id) = pending.pop() {
        let Some(node) = document.get(id) else {
            continue;
        };

        if let Some(element) = node.element() {
            if element.namespace == ElementNamespace::Html {
                let disabled = attribute_value(document, id, "disabled").is_some();
                let media = attribute_value(document, id, "media").unwrap_or("").trim();

                if !disabled && media_query_matches(media, media_context) {
                    if element.tag_name.eq_ignore_ascii_case("style") {
                        let mut source = String::new();
                        let mut style_pending =
                            node.children().iter().rev().copied().collect::<Vec<_>>();

                        while let Some(style_child) = style_pending.pop() {
                            let Some(style_node) = document.get(style_child) else {
                                continue;
                            };

                            match style_node.kind() {
                                NodeKind::Text(text) => source.push_str(text),
                                NodeKind::Element(_) => {
                                    style_pending
                                        .extend(style_node.children().iter().rev().copied());
                                }
                                _ => {}
                            }
                        }

                        sheets.push(parse_stylesheet_with_media(&source, *media_context));
                    } else if element.tag_name.eq_ignore_ascii_case("link") {
                        let is_stylesheet = attribute_value(document, id, "rel")
                            .unwrap_or("")
                            .split_ascii_whitespace()
                            .any(|token| token.eq_ignore_ascii_case("stylesheet"));

                        if is_stylesheet {
                            if let Some((_, source, base_url)) = external_stylesheets
                                .iter()
                                .find(|(stylesheet_id, _, _)| *stylesheet_id == id)
                            {
                                sheets.push(parse_stylesheet_with_media_and_base(
                                    source,
                                    *media_context,
                                    base_url.clone(),
                                ));
                            }
                        }
                    }
                }
            }
        }

        pending.extend(node.children().iter().rev().copied());
    }

    sheets
}

fn default_display(document: &Document, id: NodeId) -> String {
    let Some(element) = document.get(id).and_then(|node| node.element()) else {
        return "inline".to_owned();
    };

    if element.namespace != ElementNamespace::Html {
        return "inline".to_owned();
    }

    if attribute_value(document, id, "hidden").is_some() {
        return "none".to_owned();
    }

    if element.tag_name.eq_ignore_ascii_case("input")
        && attribute_value(document, id, "type")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("hidden"))
    {
        return "none".to_owned();
    }

    match element.tag_name.to_ascii_lowercase().as_str() {
        "head" | "title" | "meta" | "link" | "base" | "script" | "style" | "template"
        | "noscript" => "none",

        "html" | "body" | "address" | "article" | "aside" | "blockquote" | "details" | "dialog"
        | "div" | "dl" | "dt" | "dd" | "fieldset" | "figcaption" | "figure" | "footer" | "form"
        | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "hgroup" | "hr" | "main" | "nav"
        | "ol" | "p" | "pre" | "section" | "summary" | "ul" | "menu" => "block",

        "li" => "list-item",

        "table" => "table",
        "thead" => "table-header-group",
        "tbody" => "table-row-group",
        "tfoot" => "table-footer-group",
        "tr" => "table-row",
        "td" | "th" => "table-cell",
        "caption" => "table-caption",
        "colgroup" => "table-column-group",
        "col" => "table-column",

        "input" | "button" | "select" | "textarea" => "inline-block",

        _ => "inline",
    }
    .to_owned()
}

fn apply_html_control_defaults(document: &Document, id: NodeId, style: &mut ComputedStyle) {
    let Some(element) = document.get(id).and_then(|node| node.element()) else {
        return;
    };

    if element.namespace != ElementNamespace::Html {
        return;
    }

    let tag = element.tag_name.to_ascii_lowercase();
    if !matches!(tag.as_str(), "button" | "input" | "textarea") {
        return;
    }

    let input_type = attribute_value(document, id, "type")
        .unwrap_or("text")
        .trim()
        .to_ascii_lowercase();

    if input_type == "hidden" {
        return;
    }

    let checkable = matches!(input_type.as_str(), "checkbox" | "radio");
    let button_like =
        tag == "button" || matches!(input_type.as_str(), "button" | "submit" | "reset" | "file");

    let background = if button_like { "#efefef" } else { "#ffffff" };

    let padding = if checkable {
        "0"
    } else if button_like {
        "2px 8px"
    } else {
        "2px 4px"
    };

    let radius = if input_type == "radio" && tag == "input" {
        "50%"
    } else if checkable {
        "2px"
    } else if button_like {
        "3px"
    } else {
        "2px"
    };

    // These are fallback user-agent values. Existing author declarations
    // have already been applied and therefore retain precedence.
    for (property, value) in [
        ("background", background),
        ("border", "1px solid #767676"),
        ("padding", padding),
        ("border-radius", radius),
    ] {
        style
            .values
            .entry(property.to_owned())
            .or_insert_with(|| value.to_owned());
    }
}

fn apply_html_block_defaults(document: &Document, id: NodeId, style: &mut ComputedStyle) {
    let Some(element) = document.get(id).and_then(|node| node.element()) else {
        return;
    };

    if element.namespace != ElementNamespace::Html {
        return;
    }

    // Default browser paragraph spacing, approximately 1em at the
    // engine's current 16px default font size.
    if element.tag_name.eq_ignore_ascii_case("p")
        && !style.values.contains_key("margin")
        && !style.values.contains_key("margin-bottom")
    {
        style
            .values
            .insert("margin-bottom".to_owned(), "16px".to_owned());
    }
}

fn compute_node(
    document: &Document,
    id: NodeId,
    inherited_visibility: &str,
    inherited_display: Option<&str>,
    inherited_color: &str,
    rules: &[StyleRule],
    output: &mut ComputedStyles,
) {
    let Some(node) = document.get(id) else {
        return;
    };

    let mut style = ComputedStyle::default();
    style
        .values
        .insert("visibility".to_owned(), inherited_visibility.to_owned());
    style
        .values
        .insert("color".to_owned(), inherited_color.to_owned());

    let mut display_for_children = inherited_display.map(str::to_owned);

    if node.element().is_some() {
        let mut winners = HashMap::new();
        let mut source_order = 0usize;

        for rule in rules {
            let specificity = matching_specificity(document, id, rule);

            for declaration in &rule.declarations {
                if let Some(specificity) = specificity {
                    consider_declaration(&mut winners, declaration, specificity, source_order);
                }

                source_order += 1;
            }
        }

        if let Some(inline_style) = attribute_value(document, id, "style") {
            let inline_specificity = Specificity([1, 0, 0, 0]);

            for declaration in parse_declarations(inline_style) {
                consider_declaration(&mut winners, &declaration, inline_specificity, source_order);

                source_order += 1;
            }
        }

        let visibility_winner = winners.remove("visibility");
        let visibility = match visibility_winner {
            Some(winner) => match winner.value.trim().to_ascii_lowercase().as_str() {
                "inherit" | "unset" => inherited_visibility.to_owned(),
                "initial" => "visible".to_owned(),
                _ => winner.value,
            },
            None => inherited_visibility.to_owned(),
        };

        style.values.insert("visibility".to_owned(), visibility);

        // CSS display is not inherited. The default below represents a
        // small HTML user-agent stylesheet, not CSS property inheritance.
        let initial_display = default_display(document, id);
        let display_winner = winners.remove("display");

        let display = match display_winner {
            Some(winner) => match winner.value.trim().to_ascii_lowercase().as_str() {
                "inherit" => inherited_display
                    .map(str::to_owned)
                    .unwrap_or_else(|| "inline".to_owned()),

                // display is non-inherited; initial and unset therefore
                // resolve to its initial value, inline.
                "initial" | "unset" => "inline".to_owned(),

                _ => winner.value,
            },

            None => initial_display,
        };

        style.values.insert("display".to_owned(), display.clone());
        display_for_children = Some(display);

        // CSS color is inherited. Resolve CSS-wide keywords before exposing
        // the computed style to layout and painting.
        let color = match winners.remove("color") {
            Some(winner) => match winner.value.trim().to_ascii_lowercase().as_str() {
                "inherit" | "unset" | "currentcolor" => inherited_color.to_owned(),
                "initial" => "black".to_owned(),
                _ => winner.value,
            },
            None => inherited_color.to_owned(),
        };
        style.values.insert("color".to_owned(), color);

        for (property, winner) in winners {
            style.values.insert(property, winner.value);
        }

        apply_html_control_defaults(document, id, &mut style);
        apply_html_block_defaults(document, id, &mut style);
    }

    output.entries.insert(id, style.clone());

    let child_visibility = style.visibility().to_owned();
    let child_color = style.get("color").unwrap_or("black").to_owned();

    for child in node.children() {
        compute_node(
            document,
            *child,
            &child_visibility,
            display_for_children.as_deref(),
            &child_color,
            rules,
            output,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use katz_dom::{Attribute, Document};

    fn append(
        document: &mut Document,
        parent: NodeId,
        tag: &str,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        let id = document.create_element(tag, attributes);
        document
            .insert_node_before(parent, id, None)
            .expect("DOM append should succeed");
        id
    }

    fn set_style_text(document: &mut Document, parent: NodeId, css: &str) {
        let style = append(document, parent, "style", Vec::new());
        let text = document.create_text(css);
        document
            .insert_node_before(style, text, None)
            .expect("style text should be inserted");
    }

    #[test]
    fn font_face_rules_are_retained_with_descriptors_and_media() {
        let source = r#"
            @font-face {
                font-family: "Katz Sans";
                src: url("/fonts/katz-regular.ttf") format("truetype");
                font-weight: 400;
                font-style: normal;
                unicode-range: U+0000-00FF, U+20??;
            }

            @media screen {
                @font-face {
                    font-family: 'Katz Display';
                    src: url("/fonts/katz-display.ttf");
                    font-weight: 700;
                    font-style: italic;
                }
            }

            @media print {
                @font-face {
                    font-family: "Print Only";
                    src: url("/fonts/print.ttf");
                }
            }
        "#;

        let stylesheet = parse_stylesheet_with_media(
            source,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(1024),
            },
        );

        assert_eq!(stylesheet.font_faces().len(), 2);

        let regular = &stylesheet.font_faces()[0];
        assert_eq!(regular.font_family, "Katz Sans");
        assert_eq!(
            regular.src,
            r#"url("/fonts/katz-regular.ttf") format("truetype")"#
        );
        assert_eq!(regular.font_weight, "400");
        assert_eq!(regular.font_style, "normal");
        assert_eq!(regular.unicode_range, "U+0000-00FF, U+20??");

        let display = &stylesheet.font_faces()[1];
        assert_eq!(display.font_family, "Katz Display");
        assert_eq!(display.font_weight, "700");
        assert_eq!(display.font_style, "italic");
        assert_eq!(display.unicode_range, "U+0-10FFFF");
    }

    #[test]
    fn font_display_descriptor_recognizes_all_keywords_and_defaults_to_auto() {
        let source = r#"
            @font-face {
                font-family: "Default";
                src: url("/default.woff2");
            }
            @font-face {
                font-family: "Block";
                src: url("/block.woff2");
                font-display: block;
            }
            @font-face {
                font-family: "Swap";
                src: url("/swap.woff2");
                font-display: SWAP;
            }
            @font-face {
                font-family: "Fallback";
                src: url("/fallback.woff2");
                font-display: fallback;
            }
            @font-face {
                font-family: "Optional";
                src: url("/optional.woff2");
                font-display: optional;
            }
            @font-face {
                font-family: "Invalid";
                src: url("/invalid.woff2");
                font-display: instant;
            }
        "#;

        let stylesheet = parse_stylesheet_with_media(
            source,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(1024),
            },
        );

        let faces = stylesheet.font_faces();
        assert_eq!(faces.len(), 6);

        assert_eq!(faces[0].font_display, FontDisplay::Auto);
        assert_eq!(faces[1].font_display, FontDisplay::Block);
        assert_eq!(faces[2].font_display, FontDisplay::Swap);
        assert_eq!(faces[3].font_display, FontDisplay::Fallback);
        assert_eq!(faces[4].font_display, FontDisplay::Optional);
        assert_eq!(faces[5].font_display, FontDisplay::Auto);
    }

    #[test]
    fn font_face_retains_external_stylesheet_base_url() {
        let stylesheet = parse_stylesheet_with_media_and_base(
            r#"
                @media screen {
                    @font-face {
                        font-family: "Katz Remote";
                        src: url("../fonts/remote.ttf");
                    }
                }
            "#,
            MediaContext::default(),
            Some("https://example.test/css/site.css".to_owned()),
        );

        assert_eq!(stylesheet.font_faces().len(), 1);
        assert_eq!(
            stylesheet.font_faces()[0].base_url.as_deref(),
            Some("https://example.test/css/site.css")
        );
    }

    #[test]
    fn computed_styles_expose_font_faces_from_style_elements() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());

        set_style_text(
            &mut document,
            body,
            r#"
                @font-face {
                    font-family: "Katz UI";
                    src: url("/assets/katz-ui.ttf");
                }
                p { font-family: "Katz UI"; }
            "#,
        );

        let styles = compute_styles(&document);
        assert_eq!(styles.font_faces().len(), 1);
        assert_eq!(styles.font_faces()[0].font_family, "Katz UI");
        assert_eq!(styles.font_faces()[0].font_weight, "normal");
        assert_eq!(styles.font_faces()[0].font_style, "normal");
    }

    #[test]
    fn media_queries_match_type_width_lists_and_nested_rules() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(&mut document, body, "p", Vec::new());

        set_style_text(
            &mut document,
            body,
            r#"
                p { --base: yes; }

                @media screen {
                    p { --screen: yes; }
                }

                @media print {
                    p { --print: yes; }
                }

                @media screen and (min-width: 600px) {
                    p { --wide: yes; }
                }

                @media screen and (max-width: 500px) {
                    p { --narrow: yes; }
                }

                @media screen and (min-width: 600px), print {
                    p { --combined: yes; }
                }

                @media screen {
                    @media (min-width: 600px) {
                        p { --nested: yes; }
                    }
                }
            "#,
        );

        let screen_unknown = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: None,
            },
        );
        let style = screen_unknown.get(paragraph).unwrap();

        assert_eq!(style.get("--base"), Some("yes"));
        assert_eq!(style.get("--screen"), Some("yes"));
        assert_eq!(style.get("--print"), None);
        assert_eq!(style.get("--wide"), None);
        assert_eq!(style.get("--narrow"), None);
        assert_eq!(style.get("--combined"), None);
        assert_eq!(style.get("--nested"), None);

        let wide_screen = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(800),
            },
        );
        let style = wide_screen.get(paragraph).unwrap();

        assert_eq!(style.get("--screen"), Some("yes"));
        assert_eq!(style.get("--wide"), Some("yes"));
        assert_eq!(style.get("--narrow"), None);
        assert_eq!(style.get("--combined"), Some("yes"));
        assert_eq!(style.get("--nested"), Some("yes"));

        let narrow_screen = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(400),
            },
        );
        let style = narrow_screen.get(paragraph).unwrap();

        assert_eq!(style.get("--wide"), None);
        assert_eq!(style.get("--narrow"), Some("yes"));
        assert_eq!(style.get("--nested"), None);

        let print = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Print,
                viewport_width_px: None,
            },
        );
        let style = print.get(paragraph).unwrap();

        assert_eq!(style.get("--screen"), None);
        assert_eq!(style.get("--print"), Some("yes"));
        assert_eq!(style.get("--wide"), None);
        assert_eq!(style.get("--combined"), Some("yes"));
        assert_eq!(style.get("--nested"), None);
    }

    #[test]
    fn supports_conditions_match_only_recognized_declarations() {
        assert!(supports_condition_matches("(display: block)"));
        assert!(supports_condition_matches("(display: none)"));
        assert!(supports_condition_matches("(visibility: hidden)"));
        assert!(supports_condition_matches("(display: inherit)"));

        assert!(!supports_condition_matches("(display: grid)"));
        assert!(!supports_condition_matches("(color: red)"));
        assert!(!supports_condition_matches("selector(p)"));
        assert!(!supports_condition_matches("display: block"));
        assert!(!supports_condition_matches("(display: block"));
        assert!(!supports_condition_matches(
            "(display: block) and (visibility: hidden) or (display: none)"
        ));

        assert!(supports_condition_matches("not (display: grid)"));
        assert!(!supports_condition_matches("not (display: block)"));

        assert!(supports_condition_matches(
            "(display: block) and (visibility: hidden)"
        ));
        assert!(!supports_condition_matches(
            "(display: grid) and (visibility: hidden)"
        ));
        assert!(supports_condition_matches(
            "(display: grid) or (visibility: hidden)"
        ));
        assert!(supports_condition_matches(
            "((display: block) and (visibility: hidden))"
        ));
    }

    #[test]
    fn supports_rules_apply_conditionally_and_nest_with_media_rules() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(&mut document, body, "p", Vec::new());

        set_style_text(
            &mut document,
            body,
            r#"
                @supports (display: block) {
                    p { --display-supported: yes; }

                    @supports (visibility: hidden) {
                        p { --nested-supported: yes; }
                    }

                    @supports (display: grid) {
                        p { --nested-unsupported: yes; }
                    }

                    @media screen {
                        p { --screen-inside-supports: yes; }
                    }

                    @media print {
                        p { --print-inside-supports: yes; }
                    }
                }

                @supports (display: grid) {
                    p { --unsupported: yes; }
                }

                @supports not (display: grid) {
                    p { --not-supported: yes; }
                }

                @supports (display: grid) or (visibility: hidden) {
                    p { --or-supported: yes; }
                }

                @supports (display: block) and (visibility: hidden) {
                    p { --and-supported: yes; }
                }

                @supports (color: red) {
                    p { --unknown-property: yes; }
                }
            "#,
        );

        let styles = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: Some(1024),
            },
        );

        let style = styles.get(paragraph).unwrap();

        assert_eq!(style.get("--display-supported"), Some("yes"));
        assert_eq!(style.get("--nested-supported"), Some("yes"));
        assert_eq!(style.get("--nested-unsupported"), None);
        assert_eq!(style.get("--screen-inside-supports"), Some("yes"));
        assert_eq!(style.get("--print-inside-supports"), None);
        assert_eq!(style.get("--unsupported"), None);
        assert_eq!(style.get("--not-supported"), Some("yes"));
        assert_eq!(style.get("--or-supported"), Some("yes"));
        assert_eq!(style.get("--and-supported"), Some("yes"));
        assert_eq!(style.get("--unknown-property"), None);
    }

    #[test]
    fn style_element_media_attribute_uses_media_context() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(&mut document, body, "p", Vec::new());

        let style = append(
            &mut document,
            body,
            "style",
            vec![Attribute::new("media", "print")],
        );
        let text = document.create_text("p { --print-style: yes; }");
        document
            .insert_node_before(style, text, None)
            .expect("style text should be inserted");

        let screen = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Screen,
                viewport_width_px: None,
            },
        );
        assert_eq!(screen.get(paragraph).unwrap().get("--print-style"), None);

        let print = compute_styles_for_media(
            &document,
            MediaContext {
                media_type: MediaType::Print,
                viewport_width_px: None,
            },
        );
        assert_eq!(
            print.get(paragraph).unwrap().get("--print-style"),
            Some("yes")
        );
    }

    #[test]
    fn parses_rules_declarations_and_important_flags() {
        let sheet = Stylesheet::parse(
            r#"
                /* comment */
                p, .note {
                    display: none;
                    color: rgb(1, 2, 3);
                    visibility: hidden !important;
                }
            "#,
        );

        assert_eq!(sheet.rule_count(), 1);
        let declarations = &sheet.rules[0].declarations;
        assert_eq!(declarations.len(), 3);
        assert_eq!(declarations[0].property, "display");
        assert_eq!(declarations[0].value, "none");
        assert!(!declarations[0].important);
        assert_eq!(declarations[2].property, "visibility");
        assert!(declarations[2].important);
    }

    #[test]
    fn applies_selector_specificity_child_and_descendant_matching() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let main = append(
            &mut document,
            body,
            "main",
            vec![Attribute::new("class", "layout")],
        );
        let paragraph = append(
            &mut document,
            main,
            "p",
            vec![
                Attribute::new("id", "target"),
                Attribute::new("class", "note"),
                Attribute::new("data-kind", "summary"),
            ],
        );

        set_style_text(
            &mut document,
            body,
            r#"
                p { display: none; }
                main .note { display: block; }
                main.layout > p.note[data-kind="summary"] { visibility: hidden; }
                #target { display: inline-block; }
            "#,
        );

        let styles = compute_styles(&document);
        let computed = styles.get(paragraph).unwrap();

        assert_eq!(computed.display(), Some("inline-block"));
        assert_eq!(computed.visibility(), "hidden");
        assert!(!styles.is_visible(&document, paragraph));
    }

    #[test]
    fn important_declarations_override_normal_inline_styles() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![
                Attribute::new("id", "target"),
                Attribute::new("style", "display: none"),
            ],
        );

        set_style_text(
            &mut document,
            body,
            "#target { display: block !important; }",
        );

        let styles = compute_styles(&document);
        assert_eq!(styles.get(paragraph).unwrap().display(), Some("block"));
        assert!(styles.is_visible(&document, paragraph));
    }

    #[test]
    fn visibility_inherits_but_descendants_can_override_it() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let parent = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("class", "parent")],
        );
        let child = append(
            &mut document,
            parent,
            "span",
            vec![Attribute::new("class", "child")],
        );

        set_style_text(
            &mut document,
            body,
            ".parent { visibility: hidden; } .child { visibility: visible; }",
        );

        let styles = compute_styles(&document);
        assert_eq!(styles.get(parent).unwrap().visibility(), "hidden");
        assert_eq!(styles.get(child).unwrap().visibility(), "visible");
        assert!(!styles.is_visible(&document, parent));
        assert!(styles.is_visible(&document, child));
    }

    #[test]
    fn display_none_on_an_ancestor_hides_descendants() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let parent = append(
            &mut document,
            body,
            "section",
            vec![Attribute::new("class", "hidden-parent")],
        );
        let child = append(&mut document, parent, "p", Vec::new());

        set_style_text(
            &mut document,
            body,
            ".hidden-parent { display: none; } p { display: block; }",
        );

        let styles = compute_styles(&document);
        assert_eq!(styles.get(parent).unwrap().display(), Some("none"));
        assert_eq!(styles.get(child).unwrap().display(), Some("block"));
        assert!(!styles.is_visible(&document, child));
    }

    #[test]
    fn display_does_not_inherit_and_html_elements_have_default_displays() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let parent = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("class", "parent")],
        );
        let child = append(&mut document, parent, "span", Vec::new());
        let paragraph = append(&mut document, body, "p", Vec::new());

        set_style_text(&mut document, body, ".parent { display: flex; }");

        let styles = compute_styles(&document);

        assert_eq!(styles.get(parent).unwrap().display(), Some("flex"));
        assert_eq!(styles.get(child).unwrap().display(), Some("inline"));
        assert_eq!(styles.get(paragraph).unwrap().display(), Some("block"));
    }

    #[test]
    fn later_declarations_in_the_same_rule_win() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("class", "target")],
        );

        set_style_text(
            &mut document,
            body,
            ".target { display: none; display: block; }",
        );

        let styles = compute_styles(&document);

        assert_eq!(styles.get(paragraph).unwrap().display(), Some("block"));
        assert!(styles.is_visible(&document, paragraph));
    }

    #[test]
    fn author_css_can_override_the_hidden_attribute_default() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(&mut document, body, "p", vec![Attribute::new("hidden", "")]);

        let styles = compute_styles(&document);
        assert_eq!(styles.get(paragraph).unwrap().display(), Some("none"));
        assert!(!styles.is_displayed(&document, paragraph));

        set_style_text(&mut document, body, "[hidden] { display: block; }");

        let styles = compute_styles(&document);
        assert_eq!(styles.get(paragraph).unwrap().display(), Some("block"));
        assert!(styles.is_displayed(&document, paragraph));
    }

    #[test]
    fn structural_pseudo_classes_match_element_children() {
        let mut document = Document::new();
        let root = document.root();
        let html = append(&mut document, root, "html", Vec::new());
        let body = append(&mut document, html, "body", Vec::new());
        let list = append(&mut document, body, "ul", Vec::new());

        let first = append(&mut document, list, "li", Vec::new());
        let second = append(&mut document, list, "li", Vec::new());
        let third = append(&mut document, list, "li", Vec::new());
        let fourth = append(&mut document, list, "li", Vec::new());

        let empty = append(&mut document, body, "div", Vec::new());
        let comment = document.create_comment("comments do not make :empty false");
        document.insert_node_before(empty, comment, None).unwrap();

        let only_parent = append(&mut document, body, "section", Vec::new());
        let only_child = append(&mut document, only_parent, "p", Vec::new());

        set_style_text(
            &mut document,
            body,
            r#"
                :root { --root-match: yes; }
                li:first-child { --first: yes; }
                li:last-child { --last: yes; }
                li:nth-child(2n + 1) { --odd: yes; }
                li:nth-child(even) { --even: yes; }
                li:nth-last-child(2) { --second-from-end: yes; }
                li:first-child + li { --adjacent: yes; }
                li:first-child ~ li { --following: yes; }
                div:empty { --empty: yes; }
                p:only-child { --only: yes; }
            "#,
        );

        let styles = compute_styles(&document);

        assert_eq!(styles.get(html).unwrap().get("--root-match"), Some("yes"));
        assert_eq!(styles.get(first).unwrap().get("--first"), Some("yes"));
        assert_eq!(styles.get(first).unwrap().get("--odd"), Some("yes"));
        assert_eq!(styles.get(second).unwrap().get("--even"), Some("yes"));
        assert_eq!(styles.get(second).unwrap().get("--adjacent"), Some("yes"));
        assert_eq!(styles.get(third).unwrap().get("--adjacent"), None);
        assert_eq!(styles.get(second).unwrap().get("--following"), Some("yes"));
        assert_eq!(styles.get(third).unwrap().get("--following"), Some("yes"));
        assert_eq!(styles.get(fourth).unwrap().get("--following"), Some("yes"));
        assert_eq!(
            styles.get(third).unwrap().get("--second-from-end"),
            Some("yes")
        );
        assert_eq!(styles.get(fourth).unwrap().get("--last"), Some("yes"));
        assert_eq!(styles.get(empty).unwrap().get("--empty"), Some("yes"));
        assert_eq!(styles.get(only_child).unwrap().get("--only"), Some("yes"));
    }

    #[test]
    fn type_aware_structural_pseudo_classes_match_mixed_siblings() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());

        let mixed = append(&mut document, body, "section", Vec::new());

        append(&mut document, mixed, "h2", Vec::new());
        let first_paragraph = append(&mut document, mixed, "p", Vec::new());
        append(&mut document, mixed, "span", Vec::new());
        let second_paragraph = append(&mut document, mixed, "p", Vec::new());
        let third_paragraph = append(&mut document, mixed, "p", Vec::new());

        let only_group = append(&mut document, body, "section", Vec::new());
        append(&mut document, only_group, "span", Vec::new());
        let only_paragraph = append(&mut document, only_group, "p", Vec::new());

        set_style_text(
            &mut document,
            body,
            r#"
                p:first-of-type { --first-type: yes; }
                p:last-of-type { --last-type: yes; }
                p:only-of-type { --only-type: yes; }
                p:nth-of-type(2n) { --even-type: yes; }
                p:nth-last-of-type(2) { --second-from-end-type: yes; }
            "#,
        );

        let styles = compute_styles(&document);

        let first = styles.get(first_paragraph).unwrap();
        assert_eq!(first.get("--first-type"), Some("yes"));
        assert_eq!(first.get("--even-type"), None);
        assert_eq!(first.get("--last-type"), None);

        let second = styles.get(second_paragraph).unwrap();
        assert_eq!(second.get("--even-type"), Some("yes"));
        assert_eq!(second.get("--second-from-end-type"), Some("yes"));
        assert_eq!(second.get("--first-type"), None);
        assert_eq!(second.get("--last-type"), None);

        let third = styles.get(third_paragraph).unwrap();
        assert_eq!(third.get("--last-type"), Some("yes"));
        assert_eq!(third.get("--even-type"), None);
        assert_eq!(third.get("--second-from-end-type"), None);

        let only = styles.get(only_paragraph).unwrap();
        assert_eq!(only.get("--only-type"), Some("yes"));
        assert_eq!(only.get("--first-type"), Some("yes"));
        assert_eq!(only.get("--last-type"), Some("yes"));
    }

    #[test]
    fn not_pseudo_class_matches_and_uses_argument_specificity() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());

        let ordinary = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("class", "item")],
        );
        let muted = append(
            &mut document,
            body,
            "div",
            vec![Attribute::new("class", "item muted")],
        );
        let special = append(
            &mut document,
            body,
            "div",
            vec![
                Attribute::new("class", "item"),
                Attribute::new("id", "special"),
            ],
        );

        set_style_text(
            &mut document,
            body,
            r#"
                div { --winner: type; }
                .item { --winner: class; }
                div:not(.muted) { --winner: not-muted; }
                div:not(#special) { --winner: not-id; }
            "#,
        );

        let styles = compute_styles(&document);

        assert_eq!(
            styles.get(ordinary).unwrap().get("--winner"),
            Some("not-id")
        );
        assert_eq!(styles.get(muted).unwrap().get("--winner"), Some("not-id"));
        assert_eq!(
            styles.get(special).unwrap().get("--winner"),
            Some("not-muted")
        );

        let mut cursor = 0;
        let parsed = parse_compound_selector(b"div:not(#special)", &mut cursor).unwrap();

        assert_eq!(compound_specificity(&parsed), Specificity([0, 1, 0, 1]));
    }

    #[test]
    fn inline_important_style_wins_over_author_important_rule() {
        let mut document = Document::new();
        let root = document.root();
        let body = append(&mut document, root, "body", Vec::new());
        let paragraph = append(
            &mut document,
            body,
            "p",
            vec![Attribute::new("style", "display: none !important")],
        );

        set_style_text(&mut document, body, "p { display: block !important; }");

        let styles = compute_styles(&document);
        assert_eq!(styles.get(paragraph).unwrap().display(), Some("none"));
        assert!(!styles.is_visible(&document, paragraph));
    }

    #[test]
    fn computed_overflow_axes_follow_css_axis_coupling_rules() {
        let cases = [
            ("overflow-x: auto; overflow-y: visible", "auto", "auto"),
            ("overflow-x: clip; overflow-y: visible", "clip", "visible"),
            ("overflow-x: clip; overflow-y: auto", "hidden", "auto"),
            ("overflow-x: visible; overflow-y: scroll", "auto", "scroll"),
            ("overflow: scroll", "scroll", "scroll"),
        ];

        let mut document = Document::new();
        let root = document.root();
        let mut nodes = Vec::new();

        for (declaration, _, _) in cases {
            nodes.push(append(
                &mut document,
                root,
                "div",
                vec![Attribute::new("style", declaration)],
            ));
        }

        let styles = compute_styles(&document);

        for (index, (_, expected_x, expected_y)) in cases.iter().enumerate() {
            let style = styles.get(nodes[index]).unwrap();

            assert_eq!(
                style.overflow_axes(),
                (expected_x.to_string(), expected_y.to_string()),
                "incorrect computed overflow axes for case: {}",
                cases[index].0,
            );
        }
    }
}
