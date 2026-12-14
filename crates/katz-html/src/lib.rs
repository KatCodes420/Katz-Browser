//! Initial HTML tokenizer and tree builder for Katz Browser.
//!
//! This is an incremental implementation, not yet a complete
//! WHATWG HTML parsing algorithm.

mod entities;

use katz_dom::{Attribute, Document, NodeId};

#[derive(Debug)]
enum Token {
    Doctype(String),
    StartTag {
        name: String,
        attributes: Vec<Attribute>,
        self_closing: bool,
    },
    EndTag(String),
    Comment(String),
    Text(String),
}

pub fn parse(input: &str) -> Document {
    let tokens = tokenize(input);
    let mut document = Document::new();
    let root = document.root();

    let mut structure: Option<(NodeId, NodeId, NodeId)> = None;
    let mut open_elements = vec![root];
    let mut in_body = false;

    for token in tokens {
        match token {
            Token::Doctype(name) => {
                if structure.is_none() {
                    let id = document.create_document_type(name);
                    append(&mut document, root, id);
                }
            }

            Token::Comment(text) => {
                let parent = match structure {
                    None => root,
                    Some(_) => *open_elements.last().unwrap_or(&root),
                };

                let id = document.create_comment(text);
                append(&mut document, parent, id);
            }

            Token::Text(text) => {
                if structure.is_none() && text.trim().is_empty() {
                    continue;
                }

                let (html, head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                // Non-whitespace text directly inside the head starts
                // the body. Text inside title/style/script stays there.
                if !in_body && open_elements.last() == Some(&head) && !text.trim().is_empty() {
                    open_elements = vec![root, html, body];
                    in_body = true;
                }

                if !text.is_empty() {
                    let parent = *open_elements.last().unwrap_or(&body);
                    let id = document.create_text(text);
                    append(&mut document, parent, id);
                }
            }

            Token::StartTag {
                name,
                attributes,
                self_closing,
            } => {
                // HTML ignores the self-closing flag on ordinary HTML
                // elements. Preserve it for future foreign-content support.
                let _self_closing_flag = self_closing;

                let (html, head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                match name.as_str() {
                    "html" => continue,

                    "head" if !in_body => {
                        open_elements = vec![root, html, head];
                        continue;
                    }

                    "head" => continue,

                    "body" => {
                        in_body = true;
                        open_elements = vec![root, html, body];
                        continue;
                    }

                    _ => {}
                }

                if !in_body && open_elements.last() == Some(&head) && is_head_element(&name) {
                    let id = document.create_element(&name, attributes);
                    append(&mut document, head, id);

                    if !is_void_element(&name) {
                        open_elements.push(id);
                    }
                } else {
                    if !in_body {
                        open_elements = vec![root, html, body];
                        in_body = true;
                    }

                    let parent = *open_elements.last().unwrap_or(&body);
                    let id = document.create_element(&name, attributes);
                    append(&mut document, parent, id);

                    // In HTML syntax, the self-closing flag does not
                    // close ordinary non-void HTML elements.
                    if !is_void_element(&name) {
                        open_elements.push(id);
                    }
                }
            }

            Token::EndTag(name) => {
                let (html, _head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                match name.as_str() {
                    "head" => {
                        in_body = true;
                        open_elements = vec![root, html, body];
                        continue;
                    }

                    "body" | "html" => {
                        in_body = true;
                        open_elements = vec![root, html, body];
                        continue;
                    }

                    _ => {}
                }

                let matching = open_elements.iter().rposition(|id| {
                    document
                        .get(*id)
                        .and_then(|node| node.element())
                        .is_some_and(|element| element.tag_name == name)
                });

                if let Some(position) = matching {
                    if position >= 3 {
                        open_elements.truncate(position);
                    }
                }
            }
        }
    }

    // Even an empty document receives its required document elements.
    ensure_document_structure(&mut document, root, &mut structure, &mut open_elements);

    document
}

fn ensure_document_structure(
    document: &mut Document,
    root: NodeId,
    structure: &mut Option<(NodeId, NodeId, NodeId)>,
    open_elements: &mut Vec<NodeId>,
) -> (NodeId, NodeId, NodeId) {
    if let Some(existing) = *structure {
        return existing;
    }

    let html = document.create_element("html", Vec::new());
    append(document, root, html);

    let head = document.create_element("head", Vec::new());
    let body = document.create_element("body", Vec::new());

    append(document, html, head);
    append(document, html, body);

    let result = (html, head, body);

    *structure = Some(result);
    *open_elements = vec![root, html, head];

    result
}

fn is_head_element(name: &str) -> bool {
    matches!(
        name,
        "base"
            | "basefont"
            | "bgsound"
            | "link"
            | "meta"
            | "title"
            | "noscript"
            | "noframes"
            | "style"
            | "script"
            | "template"
    )
}

fn append(document: &mut Document, parent: NodeId, child: NodeId) {
    document
        .append_child(parent, child)
        .expect("HTML tree builder generated an invalid DOM operation");
}

fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

#[derive(Clone, Copy, Debug)]
enum TextMode {
    Rcdata,
    RawText,
    ScriptData,
}

fn tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut cursor = 0;
    let mut tokens = Vec::new();
    let mut text_mode: Option<(String, TextMode)> = None;

    while cursor < chars.len() {
        // Handle text elements until their appropriate closing tag.
        if let Some((tag_name, mode)) = text_mode.clone() {
            match find_appropriate_end_tag(&chars, cursor, &tag_name) {
                Some(end) if end > cursor => {
                    let raw: String = chars[cursor..end].iter().collect();

                    let text = match mode {
                        TextMode::Rcdata => decode_entities(&raw, false),
                        TextMode::RawText | TextMode::ScriptData => raw,
                    };

                    if !text.is_empty() {
                        tokens.push(Token::Text(text));
                    }

                    cursor = end;
                    text_mode = None;
                    continue;
                }

                Some(_) => {
                    text_mode = None;
                }

                None => {
                    let raw: String = chars[cursor..].iter().collect();

                    let text = match mode {
                        TextMode::Rcdata => decode_entities(&raw, false),
                        TextMode::RawText | TextMode::ScriptData => raw,
                    };

                    if !text.is_empty() {
                        tokens.push(Token::Text(text));
                    }

                    cursor = chars.len();
                    continue;
                }
            }
        }

        if chars[cursor] != '<' {
            let start = cursor;

            while cursor < chars.len() && chars[cursor] != '<' {
                cursor += 1;
            }

            let text: String = chars[start..cursor].iter().collect();
            tokens.push(Token::Text(decode_entities(&text, false)));
            continue;
        }

        if starts_with(&chars, cursor, "<!--") {
            cursor += 4;
            let start = cursor;

            while cursor + 2 < chars.len() && !starts_with(&chars, cursor, "-->") {
                cursor += 1;
            }

            let text: String = chars[start..cursor].iter().collect();

            if cursor + 2 < chars.len() {
                cursor += 3;
            } else {
                cursor = chars.len();
            }

            tokens.push(Token::Comment(text));
            continue;
        }

        if starts_with_ascii_case(&chars, cursor, "<!") {
            cursor += 2;
            let start = cursor;

            while cursor < chars.len() && chars[cursor] != '>' {
                cursor += 1;
            }

            let body: String = chars[start..cursor].iter().collect();
            let trimmed = body.trim();

            if trimmed
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("doctype"))
            {
                let name = trimmed[7..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("html")
                    .to_ascii_lowercase();

                tokens.push(Token::Doctype(name));
            } else {
                tokens.push(Token::Comment(body));
            }

            if cursor < chars.len() {
                cursor += 1;
            }

            continue;
        }

        if starts_with(&chars, cursor, "<?") {
            cursor += 2;
            let start = cursor;

            while cursor < chars.len() && chars[cursor] != '>' {
                cursor += 1;
            }

            let text: String = chars[start..cursor].iter().collect();
            tokens.push(Token::Comment(text));

            if cursor < chars.len() {
                cursor += 1;
            }

            continue;
        }

        if starts_with(&chars, cursor, "</") {
            let mut next = cursor + 2;

            while next < chars.len() && chars[next].is_ascii_whitespace() {
                next += 1;
            }

            let start = next;

            while next < chars.len()
                && !chars[next].is_ascii_whitespace()
                && !matches!(chars[next], '>' | '/')
            {
                next += 1;
            }

            if next == start {
                tokens.push(Token::Text("<".into()));
                cursor += 1;
                continue;
            }

            let name: String = chars[start..next]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();

            while next < chars.len() && chars[next] != '>' {
                next += 1;
            }

            if next < chars.len() {
                next += 1;
            }

            tokens.push(Token::EndTag(name));
            cursor = next;
            continue;
        }

        if let Some((token, next)) = parse_start_tag(&chars, cursor) {
            if let Token::StartTag { name, .. } = &token {
                text_mode = match name.as_str() {
                    "title" | "textarea" => Some((name.clone(), TextMode::Rcdata)),

                    "style" | "xmp" | "iframe" | "noembed" | "noframes" => {
                        Some((name.clone(), TextMode::RawText))
                    }

                    "script" => Some((name.clone(), TextMode::ScriptData)),

                    _ => None,
                };
            }

            tokens.push(token);
            cursor = next;
        } else {
            tokens.push(Token::Text("<".into()));
            cursor += 1;
        }
    }

    tokens
}

fn find_appropriate_end_tag(chars: &[char], from: usize, tag_name: &str) -> Option<usize> {
    let name: Vec<char> = tag_name.chars().collect();

    if name.is_empty() {
        return None;
    }

    let mut cursor = from;

    while cursor + 2 + name.len() <= chars.len() {
        if chars[cursor] == '<'
            && chars[cursor + 1] == '/'
            && chars[cursor + 2..cursor + 2 + name.len()]
                .iter()
                .zip(name.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let after_name = cursor + 2 + name.len();

            if after_name == chars.len()
                || matches!(
                    chars[after_name],
                    '>' | '/' | '\t' | '\n' | '\u{000C}' | '\r' | ' '
                )
            {
                return Some(cursor);
            }
        }

        cursor += 1;
    }

    None
}

fn parse_start_tag(chars: &[char], start: usize) -> Option<(Token, usize)> {
    let mut cursor = start + 1;
    let name_start = cursor;

    while cursor < chars.len()
        && !chars[cursor].is_ascii_whitespace()
        && !matches!(chars[cursor], '>' | '/' | '=')
    {
        cursor += 1;
    }

    if cursor == name_start {
        return None;
    }

    let name: String = chars[name_start..cursor]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();

    let mut attributes = Vec::new();
    let mut self_closing = false;

    while cursor < chars.len() {
        while cursor < chars.len() && chars[cursor].is_ascii_whitespace() {
            cursor += 1;
        }

        if cursor >= chars.len() {
            break;
        }

        if chars[cursor] == '>' {
            cursor += 1;
            break;
        }

        if chars[cursor] == '/' && cursor + 1 < chars.len() && chars[cursor + 1] == '>' {
            self_closing = true;
            cursor += 2;
            break;
        }

        let attr_start = cursor;

        while cursor < chars.len()
            && !chars[cursor].is_ascii_whitespace()
            && !matches!(chars[cursor], '=' | '>' | '/')
        {
            cursor += 1;
        }

        if cursor == attr_start {
            cursor += 1;
            continue;
        }

        let attr_name: String = chars[attr_start..cursor]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();

        while cursor < chars.len() && chars[cursor].is_ascii_whitespace() {
            cursor += 1;
        }

        let mut value = String::new();

        if cursor < chars.len() && chars[cursor] == '=' {
            cursor += 1;

            while cursor < chars.len() && chars[cursor].is_ascii_whitespace() {
                cursor += 1;
            }

            if cursor < chars.len() && matches!(chars[cursor], '"' | '\'') {
                let quote = chars[cursor];
                cursor += 1;
                let value_start = cursor;

                while cursor < chars.len() && chars[cursor] != quote {
                    cursor += 1;
                }

                value = chars[value_start..cursor].iter().collect();

                if cursor < chars.len() {
                    cursor += 1;
                }
            } else {
                let value_start = cursor;

                while cursor < chars.len()
                    && !chars[cursor].is_ascii_whitespace()
                    && chars[cursor] != '>'
                {
                    cursor += 1;
                }

                value = chars[value_start..cursor].iter().collect();
            }
        }

        if !attributes.iter().any(|a: &Attribute| a.name == attr_name) {
            attributes.push(Attribute::new(attr_name, decode_entities(&value, true)));
        }
    }

    Some((
        Token::StartTag {
            name,
            attributes,
            self_closing,
        },
        cursor,
    ))
}

fn starts_with(chars: &[char], position: usize, needle: &str) -> bool {
    let needle: Vec<char> = needle.chars().collect();

    position + needle.len() <= chars.len() && chars[position..position + needle.len()] == needle[..]
}

fn starts_with_ascii_case(chars: &[char], position: usize, needle: &str) -> bool {
    let needle: Vec<char> = needle.chars().collect();

    position + needle.len() <= chars.len()
        && chars[position..position + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn decode_entities(input: &str, in_attribute: bool) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;

    while cursor < bytes.len() {
        if bytes[cursor] != b'&' {
            let ch = input[cursor..]
                .chars()
                .next()
                .expect("cursor always points into valid UTF-8");

            output.push(ch);
            cursor += ch.len_utf8();
            continue;
        }

        if let Some((end, character)) = consume_numeric_reference(bytes, cursor) {
            output.push(character);
            cursor = end;
            continue;
        }

        if let Some((end, replacement)) = find_named_reference(bytes, cursor) {
            let has_semicolon = bytes.get(end.saturating_sub(1)) == Some(&b';');

            let ambiguous_attribute_reference = in_attribute
                && !has_semicolon
                && bytes
                    .get(end)
                    .is_some_and(|next| *next == b'=' || next.is_ascii_alphanumeric());

            if ambiguous_attribute_reference {
                output.push('&');
                cursor += 1;
                continue;
            }

            output.push_str(replacement);
            cursor = end;
            continue;
        }

        output.push('&');
        cursor += 1;
    }

    output
}

fn find_named_reference(bytes: &[u8], start: usize) -> Option<(usize, &'static str)> {
    let name_start = start + 1;

    let limit = name_start
        .saturating_add(entities::MAX_NAMED_REFERENCE_LEN)
        .min(bytes.len());

    let mut scan_end = name_start;

    while scan_end < limit && (bytes[scan_end].is_ascii_alphanumeric() || bytes[scan_end] == b';') {
        scan_end += 1;
    }

    // Longest match wins. The generated table is sorted by name.
    for end in (name_start + 1..=scan_end).rev() {
        let candidate = &bytes[name_start..end];

        if let Ok(index) = entities::NAMED_CHARACTER_REFERENCES
            .binary_search_by(|(name, _)| name.as_bytes().cmp(candidate))
        {
            return Some((end, entities::NAMED_CHARACTER_REFERENCES[index].1));
        }
    }

    None
}

fn consume_numeric_reference(bytes: &[u8], start: usize) -> Option<(usize, char)> {
    if bytes.get(start + 1) != Some(&b'#') {
        return None;
    }

    let mut cursor = start + 2;
    let mut radix = 10u64;

    if matches!(bytes.get(cursor), Some(b'x' | b'X')) {
        radix = 16;
        cursor += 1;
    }

    let digits_start = cursor;
    let mut codepoint = 0u64;

    while cursor < bytes.len() {
        let digit = match bytes[cursor] {
            b'0'..=b'9' => (bytes[cursor] - b'0') as u64,
            b'a'..=b'f' if radix == 16 => (bytes[cursor] - b'a' + 10) as u64,
            b'A'..=b'F' if radix == 16 => (bytes[cursor] - b'A' + 10) as u64,
            _ => break,
        };

        codepoint = codepoint.saturating_mul(radix).saturating_add(digit);

        cursor += 1;
    }

    if cursor == digits_start {
        return None;
    }

    // A semicolon is optional for numeric references.
    if bytes.get(cursor) == Some(&b';') {
        cursor += 1;
    }

    Some((cursor, numeric_reference_character(codepoint)))
}

fn numeric_reference_character(codepoint: u64) -> char {
    // HTML's Windows-1252 compatibility replacements.
    let codepoint = match codepoint {
        0x80 => 0x20AC,
        0x82 => 0x201A,
        0x83 => 0x0192,
        0x84 => 0x201E,
        0x85 => 0x2026,
        0x86 => 0x2020,
        0x87 => 0x2021,
        0x88 => 0x02C6,
        0x89 => 0x2030,
        0x8A => 0x0160,
        0x8B => 0x2039,
        0x8C => 0x0152,
        0x8E => 0x017D,
        0x91 => 0x2018,
        0x92 => 0x2019,
        0x93 => 0x201C,
        0x94 => 0x201D,
        0x95 => 0x2022,
        0x96 => 0x2013,
        0x97 => 0x2014,
        0x98 => 0x02DC,
        0x99 => 0x2122,
        0x9A => 0x0161,
        0x9B => 0x203A,
        0x9C => 0x0153,
        0x9E => 0x017E,
        0x9F => 0x0178,
        other => other,
    };

    if codepoint == 0 || codepoint > 0x10FFFF || (0xD800..=0xDFFF).contains(&codepoint) {
        return '\u{FFFD}';
    }

    char::from_u32(codepoint as u32).unwrap_or('\u{FFFD}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use katz_dom::NodeKind;

    fn first_element(document: &Document, parent: NodeId, tag_name: &str) -> NodeId {
        fn search(document: &Document, parent: NodeId, tag_name: &str) -> Option<NodeId> {
            for child in document.get(parent)?.children() {
                let node = document.get(*child)?;

                if node
                    .element()
                    .is_some_and(|element| element.tag_name == tag_name)
                {
                    return Some(*child);
                }

                if let Some(found) = search(document, *child, tag_name) {
                    return Some(found);
                }
            }

            None
        }

        search(document, parent, tag_name).expect("Expected element was not found")
    }

    #[test]
    fn parses_nested_elements_and_text() {
        let document = parse("<html><body><p>Hello Katz</p></body></html>");

        let html = first_element(&document, document.root(), "html");
        let body = first_element(&document, html, "body");
        let paragraph = first_element(&document, body, "p");

        let text_id = document.get(paragraph).unwrap().children()[0];

        assert_eq!(
            document.get(text_id).unwrap().kind(),
            &NodeKind::Text("Hello Katz".into())
        );
    }

    #[test]
    fn parses_attributes() {
        let document = parse(r#"<div class="greeting" id='welcome'></div>"#);

        let div = first_element(&document, document.root(), "div");
        let element = document.get(div).unwrap().element().unwrap();

        assert_eq!(element.tag_name, "div");
        assert_eq!(element.attributes.len(), 2);
        assert_eq!(element.attributes[0].name, "class");
        assert_eq!(element.attributes[0].value, "greeting");
    }

    #[test]
    fn decodes_character_references() {
        let document = parse("<p>A &amp; B &lt; C</p>");

        let paragraph = first_element(&document, document.root(), "p");
        let text = document.get(paragraph).unwrap().children()[0];

        assert_eq!(
            document.get(text).unwrap().kind(),
            &NodeKind::Text("A & B < C".into())
        );
    }

    #[test]
    fn parses_void_elements() {
        let document = parse("<div>Before<br>After</div>");

        let div = first_element(&document, document.root(), "div");
        let children = document.get(div).unwrap().children();

        assert_eq!(children.len(), 3);

        let br = children[1];

        assert_eq!(document.get(br).unwrap().element().unwrap().tag_name, "br");
    }

    #[test]
    fn parses_doctype_and_comments() {
        let document = parse("<!DOCTYPE html><!-- Katz --><html></html>");

        let children = document.get(document.root()).unwrap().children();

        assert_eq!(
            document.get(children[0]).unwrap().kind(),
            &NodeKind::DocumentType {
                name: "html".into()
            }
        );

        assert_eq!(
            document.get(children[1]).unwrap().kind(),
            &NodeKind::Comment(" Katz ".into())
        );
    }
}
