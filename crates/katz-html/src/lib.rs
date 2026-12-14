//! Initial HTML tokenizer and tree builder for Katz Browser.
//!
//! This is an incremental implementation, not yet a complete
//! WHATWG HTML parsing algorithm.

mod entities;

use katz_dom::{Attribute, Document, NodeId};

#[derive(Debug)]
enum Token {
    Doctype {
        name: String,
        public_identifier: Option<String>,
        system_identifier: Option<String>,
        force_quirks: bool,
    },
    StartTag {
        name: String,
        attributes: Vec<Attribute>,
        self_closing: bool,
    },
    EndTag(String),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
    Text(String),
}

pub fn parse(input: &str) -> Document {
    let tokens = tokenize(input);
    let mut document = Document::new();
    let root = document.root();

    let mut structure: Option<(NodeId, NodeId, NodeId)> = None;
    let mut open_elements = vec![root];
    let mut active_formatting_elements: Vec<Option<NodeId>> = Vec::new();
    let mut in_body = false;
    let mut after_body = false;
    let mut after_after_body = false;
    let mut after_head = false;
    let mut before_head = true;

    for token in tokens {
        match token {
            Token::Doctype {
                name,
                public_identifier,
                system_identifier,
                force_quirks,
            } => {
                if structure.is_none() {
                    let id = document.create_document_type_with_identifiers(
                        name,
                        public_identifier,
                        system_identifier,
                        force_quirks,
                    );
                    append(&mut document, root, id);
                }
            }

            Token::Comment(text) => {
                // In the "before head" insertion mode, comments belong
                // directly under html, before the implied head element.
                if let Some((html, head, body)) = structure {
                    if before_head && !in_body {
                        let id = document.create_comment(text);
                        append(&mut document, html, id);
                        document
                            .move_child_before(html, id, Some(head))
                            .expect("Could not place comment before head");
                        continue;
                    }

                    if after_head {
                        let id = document.create_comment(text);
                        append(&mut document, html, id);
                        document
                            .move_child_before(html, id, Some(body))
                            .expect("Could not place comment after head");
                        continue;
                    }
                }

                let parent = match structure {
                    None => root,
                    Some(_) if after_after_body => root,
                    Some((html, _, _)) if after_body => html,
                    Some(_) => *open_elements.last().unwrap_or(&root),
                };

                let id = document.create_comment(text);
                append(&mut document, parent, id);
            }

            Token::ProcessingInstruction { target, data } => {
                if let Some((html, head, body)) = structure {
                    if before_head && !in_body {
                        let id = document.create_processing_instruction(target, data);
                        append(&mut document, html, id);
                        document
                            .move_child_before(html, id, Some(head))
                            .expect("Could not place processing instruction before head");
                        continue;
                    }

                    if after_head {
                        let id = document.create_processing_instruction(target, data);
                        append(&mut document, html, id);
                        document
                            .move_child_before(html, id, Some(body))
                            .expect("Could not place processing instruction after head");
                        continue;
                    }
                }

                let parent = match structure {
                    None => root,
                    Some(_) if after_after_body => root,
                    Some((html, _, _)) if after_body => html,
                    Some(_) => *open_elements.last().unwrap_or(&root),
                };

                let id = document.create_processing_instruction(target, data);
                append(&mut document, parent, id);
            }

            Token::Text(text) => {
                let text = if structure.is_none() {
                    let remaining = text.trim_start_matches(|character| {
                        matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
                    });

                    if remaining.is_empty() {
                        continue;
                    }

                    remaining.to_string()
                } else {
                    text
                };

                let (html, head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                // In the "in column group" insertion mode, a non-whitespace
                // character token closes the colgroup and is reprocessed
                // using the table insertion mode.
                if !is_html_whitespace(&text)
                    && last_table_position(&document, &open_elements).is_some()
                    && open_elements
                        .last()
                        .and_then(|id| element_tag(&document, *id))
                        == Some("colgroup")
                {
                    open_elements.pop();
                }

                if (after_body || after_after_body)
                    && !text
                        .chars()
                        .all(|character| matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
                {
                    after_body = false;
                    after_after_body = false;
                    open_elements = vec![root, html, body];
                }

                // Non-whitespace text directly inside the head starts
                // the body. Text inside title/style/script stays there.
                // In the head insertion mode, leading HTML whitespace
                // belongs in the head even when followed by body content.
                if !in_body && open_elements.last() == Some(&head) {
                    let leading_whitespace_len = text
                        .char_indices()
                        .find_map(|(index, character)| {
                            (!matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
                                .then_some(index)
                        })
                        .unwrap_or(text.len());

                    if leading_whitespace_len > 0 {
                        document
                            .append_text_child(head, &text[..leading_whitespace_len])
                            .expect("Invalid head text insertion");
                    }

                    // A whitespace-only token stays entirely in the head.
                    if leading_whitespace_len == text.len() {
                        continue;
                    }

                    // Reprocess the remaining non-whitespace content in body.
                    open_elements = vec![root, html, body];
                    in_body = true;

                    document
                        .append_text_child(body, &text[leading_whitespace_len..])
                        .expect("Invalid body text insertion");
                } else if !text.is_empty() {
                    let whitespace_in_table =
                        current_node_is_table_target(&document, &open_elements)
                            && is_html_whitespace(&text);

                    if in_body
                        && !is_text_mode_element(&document, &open_elements)
                        && !whitespace_in_table
                    {
                        reconstruct_active_formatting_elements(
                            &mut document,
                            &mut open_elements,
                            &mut active_formatting_elements,
                        );
                    }

                    insert_text_at_appropriate_place(&mut document, &open_elements, &text);
                }
            }

            Token::StartTag {
                name,
                attributes,
                self_closing,
            } => {
                let current_is_foreign_content = current_node_uses_foreign_content_for_start_tag(
                    &document,
                    &open_elements,
                    &name,
                );

                let name = if name == "image" && !current_is_foreign_content {
                    "img".to_string()
                } else {
                    name
                };

                if name == "head" || is_head_element(&name) {
                    before_head = false;
                }

                // HTML ignores the self-closing flag on ordinary HTML
                // elements. Preserve it for future foreign-content support.
                let _self_closing_flag = self_closing;

                let (html, head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                // SVG and MathML foreign-content handling.
                let current_is_foreign_content = current_node_uses_foreign_content_for_start_tag(
                    &document,
                    &open_elements,
                    &name,
                );

                if current_is_foreign_content {
                    if is_foreign_breakout_start_tag(&name, &attributes) {
                        while current_node_namespace(&document, &open_elements)
                            .is_some_and(|namespace| namespace != katz_dom::ElementNamespace::Html)
                            && !current_node_is_foreign_integration_point(&document, &open_elements)
                            && !current_node_is_synthetic_fragment_context(
                                &document,
                                &open_elements,
                            )
                        {
                            open_elements.pop();
                        }
                    } else {
                        let namespace = current_node_namespace(&document, &open_elements)
                            .expect("Foreign-content insertion requires a foreign current node");

                        let adjusted_name = if namespace == katz_dom::ElementNamespace::Svg {
                            adjust_svg_tag_name(&name)
                        } else {
                            name.clone()
                        };

                        let id = document.create_element_in_namespace(
                            namespace,
                            adjusted_name,
                            attributes,
                        );

                        insert_node_at_appropriate_place(&mut document, &open_elements, id);

                        if !self_closing {
                            open_elements.push(id);
                        }

                        continue;
                    }
                }

                if (after_body || after_after_body) && name != "html" {
                    after_body = false;
                    after_after_body = false;
                    open_elements = vec![root, html, body];
                }

                if name == "frameset" {
                    if current_element_is(&document, &open_elements, "frameset") {
                        let frameset = document.create_element("frameset", attributes);
                        insert_node_at_appropriate_place(&mut document, &open_elements, frameset);
                        open_elements.push(frameset);
                        continue;
                    }

                    if (!in_body || after_head)
                        && document
                            .get(body)
                            .is_some_and(|node| node.children().is_empty())
                    {
                        document
                            .remove_child(html, body)
                            .expect("Could not remove the empty body for frameset");

                        let frameset = document.create_element("frameset", attributes);
                        append(&mut document, html, frameset);

                        open_elements = vec![root, html, frameset];
                        in_body = true;
                        before_head = false;
                        after_head = false;
                    }

                    continue;
                }

                // In frameset mode, ordinary body content is ignored.
                if current_element_is(&document, &open_elements, "frameset")
                    && !matches!(name.as_str(), "frame" | "frameset" | "noframes")
                {
                    continue;
                }

                if after_head && is_head_element(&name) && is_void_element(&name) {
                    let id = document.create_element(&name, attributes);
                    append(&mut document, head, id);
                    continue;
                }

                if after_head {
                    after_head = false;
                }

                match name.as_str() {
                    "html" => continue,

                    "head" if !in_body => {
                        open_elements = vec![root, html, head];
                        continue;
                    }

                    "head" => continue,

                    "body"
                        if current_node_is_synthetic_fragment_context(
                            &document,
                            &open_elements,
                        ) =>
                    {
                        continue;
                    }

                    "body" => {
                        before_head = false;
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
                        before_head = false;
                    }

                    // Column-group elements are ignored in the "in body"
                    // insertion mode unless a table is open.
                    if matches!(name.as_str(), "col" | "colgroup")
                        && last_table_position(&document, &open_elements).is_none()
                    {
                        continue;
                    }

                    if handle_table_start_tag(
                        &mut document,
                        &mut open_elements,
                        &mut active_formatting_elements,
                        &name,
                        &attributes,
                    ) {
                        continue;
                    }

                    if name == "li" {
                        close_previous_list_item(&document, &mut open_elements);
                    }

                    if start_tag_closes_paragraph(&name) {
                        close_paragraph_if_in_button_scope(&document, &mut open_elements);
                    }

                    if matches!(name.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                        close_current_heading(&document, &mut open_elements);
                    }

                    if name == "select" && has_element_in_scope(&document, &open_elements, "select")
                    {
                        if let Some(position) = open_elements
                            .iter()
                            .rposition(|id| element_tag(&document, *id) == Some("select"))
                        {
                            // Pop through the existing select. The nested
                            // select start tag itself is ignored.
                            open_elements.truncate(position);
                        }

                        continue;
                    }

                    if name == "input"
                        && has_synthetic_fragment_context(&document, &open_elements, "select")
                    {
                        continue;
                    }

                    if name == "option" {
                        if has_element_in_scope(&document, &open_elements, "select") {
                            generate_implied_end_tags(
                                &document,
                                &mut open_elements,
                                Some("optgroup"),
                            );
                        } else if current_element_is(&document, &open_elements, "option") {
                            open_elements.pop();
                        }
                    } else if name == "optgroup" {
                        if has_element_in_scope(&document, &open_elements, "select") {
                            generate_implied_end_tags(&document, &mut open_elements, None);
                        } else if current_element_is(&document, &open_elements, "option") {
                            open_elements.pop();
                        }
                    }

                    if name == "a"
                        && find_active_formatting_position(
                            &document,
                            &active_formatting_elements,
                            "a",
                        )
                        .is_some()
                    {
                        let _ = run_adoption_agency_algorithm(
                            &mut document,
                            &mut open_elements,
                            &mut active_formatting_elements,
                            "a",
                        );

                        // The adoption agency algorithm may replace the
                        // original anchor with a clone. Remove that entry
                        // and its stack entry before inserting the new one.
                        if let Some(position) = find_active_formatting_position(
                            &document,
                            &active_formatting_elements,
                            "a",
                        ) {
                            if let Some(old_anchor) = active_formatting_elements.remove(position) {
                                if let Some(stack_position) =
                                    open_elements.iter().position(|id| *id == old_anchor)
                                {
                                    open_elements.remove(stack_position);
                                }
                            }
                        }
                    }

                    if should_reconstruct_before_start_tag(&name) {
                        reconstruct_active_formatting_elements(
                            &mut document,
                            &mut open_elements,
                            &mut active_formatting_elements,
                        );
                    }

                    let id = match name.as_str() {
                        "svg" => document.create_element_in_namespace(
                            katz_dom::ElementNamespace::Svg,
                            &name,
                            attributes,
                        ),
                        "math" => document.create_element_in_namespace(
                            katz_dom::ElementNamespace::MathMl,
                            &name,
                            attributes,
                        ),
                        _ => document.create_element(&name, attributes),
                    };

                    insert_node_at_appropriate_place(&mut document, &open_elements, id);

                    // Formatting elements are tracked separately from the
                    // open-elements stack so they can be reconstructed later.
                    if !is_void_element(&name) {
                        open_elements.push(id);

                        if is_formatting_element(&name) {
                            push_active_formatting_element(
                                &document,
                                &mut active_formatting_elements,
                                id,
                            );
                        }

                        if matches!(name.as_str(), "applet" | "marquee" | "object") {
                            active_formatting_elements.push(None);
                        }
                    }
                }
            }

            Token::EndTag(name) => {
                let (html, head, body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                // End tags in SVG and MathML are matched in foreign content.
                if current_node_namespace(&document, &open_elements)
                    .is_some_and(|namespace| namespace != katz_dom::ElementNamespace::Html)
                {
                    let mut matched_position = None;
                    let mut matched_synthetic_context = false;
                    let mut reached_html_namespace = false;

                    for position in (0..open_elements.len()).rev() {
                        let Some(element) = document
                            .get(open_elements[position])
                            .and_then(|node| node.element())
                        else {
                            continue;
                        };

                        if element.namespace == katz_dom::ElementNamespace::Html {
                            reached_html_namespace = true;
                            break;
                        }

                        let target_name = if element.namespace == katz_dom::ElementNamespace::Svg {
                            adjust_svg_tag_name(&name)
                        } else {
                            name.clone()
                        };

                        let is_synthetic_context = element.attributes.iter().any(|attribute| {
                            attribute.name == "data-katz-fragment-context"
                                && attribute.value.starts_with("__katz_fragment_context_")
                        });

                        if element.tag_name == target_name {
                            if is_synthetic_context {
                                matched_synthetic_context = true;
                            } else {
                                matched_position = Some(position);
                            }
                            break;
                        }
                    }

                    if let Some(position) = matched_position {
                        open_elements.truncate(position);
                        continue;
                    }

                    if matched_synthetic_context {
                        continue;
                    }

                    if !reached_html_namespace {
                        continue;
                    }

                    if matches!(name.as_str(), "p" | "br") {
                        while current_node_namespace(&document, &open_elements)
                            .is_some_and(|namespace| namespace != katz_dom::ElementNamespace::Html)
                            && !current_node_is_synthetic_fragment_context(
                                &document,
                                &open_elements,
                            )
                        {
                            open_elements.pop();
                        }
                    }
                }

                // An </html> token is ignored while a table is open.
                // Do not let the generic after-body handling reset the
                // open-elements stack and detach subsequent table content.
                if name == "html" && last_table_position(&document, &open_elements).is_some() {
                    continue;
                }

                if after_after_body {
                    if name == "html" {
                        continue;
                    }

                    after_after_body = false;
                    open_elements = vec![root, html, body];
                } else if after_body {
                    if name == "html" {
                        after_body = false;
                        after_after_body = true;
                        open_elements = vec![root, html];
                        continue;
                    }

                    after_body = false;
                    open_elements = vec![root, html, body];
                }

                // A body end tag is ignored while a table is open.
                if name == "body" && last_table_position(&document, &open_elements).is_some() {
                    continue;
                }

                // The HTML parser treats </br> as a <br> start tag.
                if name == "br" {
                    if after_body || after_after_body || !in_body {
                        after_body = false;
                        after_after_body = false;
                        in_body = true;
                        before_head = false;
                        open_elements = vec![root, html, body];
                    }

                    reconstruct_active_formatting_elements(
                        &mut document,
                        &mut open_elements,
                        &mut active_formatting_elements,
                    );

                    let br = document.create_element("br", Vec::new());
                    insert_node_at_appropriate_place(&mut document, &open_elements, br);
                    continue;
                }

                if handle_table_end_tag(
                    &document,
                    &mut open_elements,
                    &mut active_formatting_elements,
                    &name,
                ) {
                    continue;
                }

                if is_formatting_element(&name)
                    && run_adoption_agency_algorithm(
                        &mut document,
                        &mut open_elements,
                        &mut active_formatting_elements,
                        &name,
                    )
                {
                    continue;
                }

                match name.as_str() {
                    "head" => {
                        before_head = false;
                        in_body = true;
                        after_head = true;
                        open_elements = vec![root, html, body];
                        continue;
                    }

                    "body" => {
                        in_body = true;
                        after_body = true;
                        after_after_body = false;
                        open_elements = vec![root, html];
                        continue;
                    }

                    "html" => {
                        in_body = true;
                        after_body = false;
                        after_after_body = true;
                        open_elements = vec![root, html];
                        continue;
                    }

                    _ => {}
                }

                if name == "option" {
                    if current_element_is(&document, &open_elements, "option") {
                        open_elements.pop();
                    }
                    continue;
                }

                if name == "optgroup" {
                    if current_element_is(&document, &open_elements, "option")
                        && open_elements.len() >= 2
                    {
                        let previous = open_elements[open_elements.len() - 2];
                        let previous_is_optgroup = document
                            .get(previous)
                            .and_then(|node| node.element())
                            .is_some_and(|element| element.tag_name == "optgroup");

                        if previous_is_optgroup {
                            open_elements.pop();
                        }
                    }

                    if current_element_is(&document, &open_elements, "optgroup") {
                        open_elements.pop();
                    }
                    continue;
                }

                if name == "li" {
                    if find_in_list_item_scope(&document, &open_elements).is_some() {
                        generate_implied_end_tags(&document, &mut open_elements, Some("li"));

                        if let Some(position) = open_elements
                            .iter()
                            .rposition(|id| element_tag(&document, *id) == Some("li"))
                        {
                            open_elements.truncate(position);
                        }
                    }

                    continue;
                }

                if matches!(name.as_str(), "ul" | "ol") {
                    if has_element_in_scope(&document, &open_elements, &name) {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        if let Some(position) = open_elements
                            .iter()
                            .rposition(|id| element_tag(&document, *id) == Some(name.as_str()))
                        {
                            open_elements.truncate(position);
                        }
                    }

                    continue;
                }

                if name == "p" {
                    if !in_body && open_elements.last() == Some(&head) {
                        continue;
                    }

                    if !in_body {
                        open_elements = vec![root, html, body];
                        in_body = true;
                    }

                    if find_in_button_scope(&document, &open_elements, "p").is_none() {
                        let parent = *open_elements.last().unwrap_or(&body);
                        let paragraph = document.create_element("p", Vec::new());
                        append(&mut document, parent, paragraph);
                        open_elements.push(paragraph);
                    }

                    close_paragraph_if_in_button_scope(&document, &mut open_elements);
                    continue;
                }

                if matches!(
                    name.as_str(),
                    "address"
                        | "article"
                        | "aside"
                        | "blockquote"
                        | "button"
                        | "center"
                        | "details"
                        | "dir"
                        | "div"
                        | "dl"
                        | "fieldset"
                        | "figcaption"
                        | "figure"
                        | "footer"
                        | "header"
                        | "hgroup"
                        | "listing"
                        | "main"
                        | "menu"
                        | "nav"
                        | "pre"
                        | "search"
                        | "section"
                        | "summary"
                ) {
                    if has_element_in_scope(&document, &open_elements, &name) {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        if let Some(position) = open_elements
                            .iter()
                            .rposition(|id| element_tag(&document, *id) == Some(name.as_str()))
                        {
                            open_elements.truncate(position);
                        }
                    }

                    continue;
                }

                if matches!(name.as_str(), "applet" | "marquee" | "object") {
                    if has_element_in_scope(&document, &open_elements, &name) {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        if let Some(position) = open_elements
                            .iter()
                            .rposition(|id| element_tag(&document, *id) == Some(name.as_str()))
                        {
                            open_elements.truncate(position);
                        }

                        clear_active_formatting_to_last_marker(&mut active_formatting_elements);
                    }

                    continue;
                }

                handle_generic_end_tag(&document, &mut open_elements, &name);
            }
        }
    }

    // Even an empty document receives its required document elements.
    ensure_document_structure(&mut document, root, &mut structure, &mut open_elements);

    document
}

/// Parse HTML fragment contents using an HTML element as the context.
pub fn parse_fragment(input: &str, context_tag: &str) -> Document {
    parse_fragment_in_namespace(input, katz_dom::ElementNamespace::Html, context_tag)
}

/// Parse fragment contents using an explicit context namespace.
pub fn parse_fragment_in_namespace(
    input: &str,
    namespace: katz_dom::ElementNamespace,
    context_tag: &str,
) -> Document {
    let mut tag = context_tag.trim().to_ascii_lowercase();

    if tag.is_empty()
        || !tag
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
        || (namespace == katz_dom::ElementNamespace::Html && is_void_element(&tag))
    {
        tag = "div".to_owned();
    }

    if namespace == katz_dom::ElementNamespace::Svg {
        tag = adjust_svg_tag_name(&tag);
    }

    let attribute_name = "data-katz-fragment-context";
    let table_attribute_name = "data-katz-fragment-table";

    let mut marker_value = "__katz_fragment_context_0__".to_owned();
    let mut marker_index = 0usize;

    while input.contains(&marker_value) {
        marker_index += 1;
        marker_value = format!("__katz_fragment_context_{marker_index}__");
    }

    let mut table_marker_value = "__katz_fragment_table_0__".to_owned();
    let mut table_marker_index = 0usize;

    while input.contains(&table_marker_value) || table_marker_value == marker_value {
        table_marker_index += 1;
        table_marker_value = format!("__katz_fragment_table_{table_marker_index}__");
    }

    let marker = format!("{attribute_name}=\"{marker_value}\"");
    let table_marker = format!("{table_attribute_name}=\"{table_marker_value}\"");

    let (prefix, opening, closing, suffix) =
        fragment_wrapper(&tag, namespace, &marker, &table_marker);

    let wrapped = format!("{prefix}{opening}{input}{closing}{suffix}");
    let mut document = parse(&wrapped);
    let root = document.root();

    let context =
        find_fragment_context(&document, root, attribute_name, &marker_value).or_else(|| {
            if namespace == katz_dom::ElementNamespace::Html
                && matches!(tag.as_str(), "html" | "body")
            {
                find_element_by_namespace_and_tag(
                    &document,
                    root,
                    katz_dom::ElementNamespace::Html,
                    &tag,
                )
            } else {
                None
            }
        });

    let Some(context) = context else {
        return Document::new();
    };

    let mut fragment_nodes = Vec::new();

    let mut append_unique = |candidates: &[NodeId]| {
        for candidate in candidates {
            if !fragment_nodes.contains(candidate) {
                fragment_nodes.push(*candidate);
            }
        }
    };

    // Table insertion modes can foster-parent fragment nodes before the
    // synthetic table. Those nodes still belong to the fragment result.
    if let Some(table) =
        find_fragment_context(&document, root, table_attribute_name, &table_marker_value)
    {
        if let Some(parent) = document.get(table).and_then(|node| node.parent()) {
            let siblings = document
                .get(parent)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();

            if let Some(position) = siblings.iter().position(|id| *id == table) {
                let fostered = siblings[..position].to_vec();
                append_unique(&fostered);

                let following = siblings[position + 1..].to_vec();
                append_unique(&following);
            }
        }
    }

    // Normal fragment children remain under the marked context element.
    let context_children = document
        .get(context)
        .map(|node| node.children().to_vec())
        .unwrap_or_default();
    append_unique(&context_children);

    if namespace == katz_dom::ElementNamespace::Html
        && matches!(tag.as_str(), "select" | "frameset" | "html")
    {
        if let Some(parent) = document.get(context).and_then(|node| node.parent()) {
            let siblings = document
                .get(parent)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();

            if let Some(position) = siblings.iter().position(|id| *id == context) {
                let following = if tag == "html" {
                    siblings
                        .iter()
                        .copied()
                        .filter(|id| *id != context)
                        .collect::<Vec<_>>()
                } else {
                    siblings[position + 1..].to_vec()
                };

                append_unique(&following);
            }
        }
    }

    if namespace != katz_dom::ElementNamespace::Html {
        // An end tag matching the synthetic context can put later fragment
        // nodes beside that context. They are still part of the fragment.
        if let Some(parent) = document.get(context).and_then(|node| node.parent()) {
            let siblings = document
                .get(parent)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();

            if let Some(position) = siblings.iter().position(|id| *id == context) {
                let following = siblings[position + 1..].to_vec();
                append_unique(&following);
            }
        }

        // A foreign-content breakout can pop both the context and its
        // synthetic SVG/MathML wrapper. HTML nodes may then be inserted
        // beside that wrapper under body. Keep those fragment nodes too.
        let wrapper_tag = match namespace {
            katz_dom::ElementNamespace::Svg => "svg",
            katz_dom::ElementNamespace::MathMl => "math",
            katz_dom::ElementNamespace::Html => unreachable!(),
        };

        let mut ancestor = Some(context);
        let mut wrapper_root = None;

        while let Some(current) = ancestor {
            let node = document.get(current);

            if node.and_then(|node| node.element()).is_some_and(|element| {
                element.namespace == namespace && element.tag_name == wrapper_tag
            }) {
                wrapper_root = Some(current);
                break;
            }

            ancestor = node.and_then(|node| node.parent());
        }

        if let Some(wrapper) = wrapper_root {
            if let Some(parent) = document.get(wrapper).and_then(|node| node.parent()) {
                let siblings = document
                    .get(parent)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                if let Some(position) = siblings.iter().position(|id| *id == wrapper) {
                    let following = siblings[position + 1..].to_vec();
                    append_unique(&following);
                }
            }
        }
    }

    drop(append_unique);

    for child in fragment_nodes {
        document
            .move_child_before(root, child, None)
            .expect("Could not extract parsed fragment child");
    }

    // Remove the temporary full-document HTML tree.
    let root_children = document
        .get(root)
        .map(|node| node.children().to_vec())
        .unwrap_or_default();

    for child in root_children {
        let is_html_root = document
            .get(child)
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == "html"
            });

        if is_html_root {
            document
                .remove_child(root, child)
                .expect("Could not remove temporary HTML root");
        }
    }

    document
}

fn fragment_wrapper(
    tag: &str,
    namespace: katz_dom::ElementNamespace,
    marker: &str,
    table_marker: &str,
) -> (String, String, String, String) {
    use katz_dom::ElementNamespace;

    if namespace == ElementNamespace::Svg {
        if tag == "svg" {
            return (
                "<body>".to_owned(),
                format!("<svg {marker}>"),
                String::new(),
                String::new(),
            );
        }

        return (
            "<body><svg>".to_owned(),
            format!("<{tag} {marker}>"),
            String::new(),
            String::new(),
        );
    }

    if namespace == ElementNamespace::MathMl {
        if tag == "math" {
            return (
                "<body>".to_owned(),
                format!("<math {marker}>"),
                String::new(),
                String::new(),
            );
        }

        return (
            "<body><math>".to_owned(),
            format!("<{tag} {marker}>"),
            String::new(),
            String::new(),
        );
    }

    let table_open = format!("<table {table_marker}>");

    match tag {
        "td" | "th" => (
            format!("{table_open}<tbody><tr>"),
            format!("<{tag} {marker}>"),
            format!("</{tag}></tr></tbody></table>"),
            String::new(),
        ),
        "tr" => (
            format!("{table_open}<tbody>"),
            format!("<tr {marker}>"),
            "</tr></tbody></table>".to_owned(),
            String::new(),
        ),
        "tbody" | "thead" | "tfoot" => (
            table_open,
            format!("<{tag} {marker}>"),
            format!("</{tag}></table>"),
            String::new(),
        ),
        "caption" | "colgroup" => (
            table_open,
            format!("<{tag} {marker}>"),
            format!("</{tag}></table>"),
            String::new(),
        ),
        "table" => (
            String::new(),
            format!("<table {marker} {table_marker}>"),
            "</table>".to_owned(),
            String::new(),
        ),
        "select" => (
            String::new(),
            format!("<select {marker}>"),
            String::new(),
            String::new(),
        ),
        "option" | "optgroup" => (
            "<select>".to_owned(),
            format!("<{tag} {marker}>"),
            format!("</{tag}></select>"),
            String::new(),
        ),
        _ => (
            String::new(),
            format!("<{tag} {marker}>"),
            format!("</{tag}>"),
            String::new(),
        ),
    }
}

fn find_fragment_context(
    document: &Document,
    current: NodeId,
    attribute_name: &str,
    marker_value: &str,
) -> Option<NodeId> {
    let node = document.get(current)?;

    let matches = node.element().is_some_and(|element| {
        element
            .attributes
            .iter()
            .any(|attribute| attribute.name == attribute_name && attribute.value == marker_value)
    });

    if matches {
        return Some(current);
    }

    let children = node.children().to_vec();

    for child in children {
        if let Some(found) = find_fragment_context(document, child, attribute_name, marker_value) {
            return Some(found);
        }
    }

    None
}

fn find_element_by_namespace_and_tag(
    document: &Document,
    current: NodeId,
    namespace: katz_dom::ElementNamespace,
    tag_name: &str,
) -> Option<NodeId> {
    let node = document.get(current)?;

    if node
        .element()
        .is_some_and(|element| element.namespace == namespace && element.tag_name == tag_name)
    {
        return Some(current);
    }

    for child in node.children() {
        if let Some(found) =
            find_element_by_namespace_and_tag(document, *child, namespace, tag_name)
        {
            return Some(found);
        }
    }

    None
}

fn is_html_whitespace(text: &str) -> bool {
    text.chars()
        .all(|character| matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
}

fn current_node_element<'a>(
    document: &'a Document,
    open_elements: &[NodeId],
) -> Option<&'a katz_dom::ElementData> {
    open_elements
        .last()
        .and_then(|id| document.get(*id))
        .and_then(|node| node.element())
}

fn current_node_namespace(
    document: &Document,
    open_elements: &[NodeId],
) -> Option<katz_dom::ElementNamespace> {
    current_node_element(document, open_elements).map(|element| element.namespace)
}

fn current_node_is_synthetic_fragment_context(
    document: &Document,
    open_elements: &[NodeId],
) -> bool {
    current_node_element(document, open_elements).is_some_and(|element| {
        element.attributes.iter().any(|attribute| {
            attribute.name == "data-katz-fragment-context"
                && attribute.value.starts_with("__katz_fragment_context_")
        })
    })
}

fn has_synthetic_fragment_context(
    document: &Document,
    open_elements: &[NodeId],
    tag: &str,
) -> bool {
    open_elements.iter().any(|id| {
        document
            .get(*id)
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.namespace == katz_dom::ElementNamespace::Html
                    && element.tag_name == tag
                    && element.attributes.iter().any(|attribute| {
                        attribute.name == "data-katz-fragment-context"
                            && attribute.value.starts_with("__katz_fragment_context_")
                    })
            })
    })
}

fn is_svg_html_integration_point(document: &Document, open_elements: &[NodeId]) -> bool {
    current_node_element(document, open_elements).is_some_and(|element| {
        element.namespace == katz_dom::ElementNamespace::Svg
            && matches!(
                element.tag_name.as_str(),
                "foreignObject" | "desc" | "title"
            )
    })
}

fn is_mathml_text_integration_point_element(element: &katz_dom::ElementData) -> bool {
    element.namespace == katz_dom::ElementNamespace::MathMl
        && matches!(
            element.tag_name.as_str(),
            "mi" | "mo" | "mn" | "ms" | "mtext"
        )
}

fn is_mathml_annotation_xml_html_integration_point(element: &katz_dom::ElementData) -> bool {
    element.namespace == katz_dom::ElementNamespace::MathMl
        && element.tag_name == "annotation-xml"
        && element.attributes.iter().any(|attribute| {
            attribute.name == "encoding"
                && (attribute.value.eq_ignore_ascii_case("text/html")
                    || attribute
                        .value
                        .eq_ignore_ascii_case("application/xhtml+xml"))
        })
}

fn current_node_is_foreign_integration_point(
    document: &Document,
    open_elements: &[NodeId],
) -> bool {
    is_svg_html_integration_point(document, open_elements)
        || current_node_element(document, open_elements).is_some_and(|element| {
            is_mathml_text_integration_point_element(element)
                || is_mathml_annotation_xml_html_integration_point(element)
        })
}

fn current_node_uses_foreign_content_for_start_tag(
    document: &Document,
    open_elements: &[NodeId],
    name: &str,
) -> bool {
    let Some(element) = current_node_element(document, open_elements) else {
        return false;
    };

    match element.namespace {
        katz_dom::ElementNamespace::Html => false,
        katz_dom::ElementNamespace::Svg => !is_svg_html_integration_point(document, open_elements),
        katz_dom::ElementNamespace::MathMl => {
            if is_mathml_text_integration_point_element(element) {
                matches!(name, "mglyph" | "malignmark")
            } else if element.tag_name == "annotation-xml" && name == "svg" {
                // The SVG start tag is handled using the HTML insertion rules.
                false
            } else {
                !is_mathml_annotation_xml_html_integration_point(element)
            }
        }
    }
}

fn adjust_svg_tag_name(name: &str) -> String {
    match name {
        "altglyph" => "altGlyph",
        "altglyphdef" => "altGlyphDef",
        "altglyphitem" => "altGlyphItem",
        "animatecolor" => "animateColor",
        "animatemotion" => "animateMotion",
        "animatetransform" => "animateTransform",
        "clippath" => "clipPath",
        "feblend" => "feBlend",
        "fecolormatrix" => "feColorMatrix",
        "fecomponenttransfer" => "feComponentTransfer",
        "fecomposite" => "feComposite",
        "feconvolvematrix" => "feConvolveMatrix",
        "fediffuselighting" => "feDiffuseLighting",
        "fedisplacementmap" => "feDisplacementMap",
        "fedistantlight" => "feDistantLight",
        "fedropshadow" => "feDropShadow",
        "feflood" => "feFlood",
        "fefunca" => "feFuncA",
        "fefuncb" => "feFuncB",
        "fefuncg" => "feFuncG",
        "fefuncr" => "feFuncR",
        "fegaussianblur" => "feGaussianBlur",
        "feimage" => "feImage",
        "femerge" => "feMerge",
        "femergenode" => "feMergeNode",
        "femorphology" => "feMorphology",
        "feoffset" => "feOffset",
        "fepointlight" => "fePointLight",
        "fespecularlighting" => "feSpecularLighting",
        "fespotlight" => "feSpotLight",
        "fetile" => "feTile",
        "feturbulence" => "feTurbulence",
        "foreignobject" => "foreignObject",
        "glyphref" => "glyphRef",
        "lineargradient" => "linearGradient",
        "radialgradient" => "radialGradient",
        "textpath" => "textPath",
        _ => name,
    }
    .to_owned()
}

fn is_foreign_breakout_start_tag(name: &str, attributes: &[Attribute]) -> bool {
    matches!(
        name,
        "b" | "big"
            | "blockquote"
            | "body"
            | "br"
            | "center"
            | "code"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "em"
            | "embed"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "hr"
            | "i"
            | "img"
            | "li"
            | "listing"
            | "menu"
            | "meta"
            | "nobr"
            | "ol"
            | "p"
            | "pre"
            | "ruby"
            | "s"
            | "small"
            | "span"
            | "strong"
            | "strike"
            | "sub"
            | "sup"
            | "table"
            | "tt"
            | "u"
            | "ul"
            | "var"
    ) || (name == "font"
        && attributes
            .iter()
            .any(|attribute| matches!(attribute.name.as_str(), "color" | "face" | "size")))
}

fn current_node_is_table_target(document: &Document, open_elements: &[NodeId]) -> bool {
    open_elements
        .last()
        .and_then(|id| element_tag(document, *id))
        .is_some_and(|tag| matches!(tag, "table" | "tbody" | "tfoot" | "thead" | "tr"))
}

fn foster_parent_location(
    document: &Document,
    open_elements: &[NodeId],
) -> Option<(NodeId, Option<NodeId>)> {
    let table_position = last_table_position(document, open_elements)?;
    let table = open_elements[table_position];

    if let Some(parent) = document.get(table).and_then(|node| node.parent()) {
        return Some((parent, Some(table)));
    }

    // Fallback for a table without a DOM parent.
    if table_position > 0 {
        return Some((open_elements[table_position - 1], None));
    }

    None
}

fn insert_node_at_appropriate_place(
    document: &mut Document,
    open_elements: &[NodeId],
    child: NodeId,
) {
    if current_node_is_table_target(document, open_elements) {
        if let Some((parent, before)) = foster_parent_location(document, open_elements) {
            if let Some(reference) = before {
                document
                    .move_child_before(parent, child, Some(reference))
                    .expect("Could not insert foster-parented node before table");
            } else {
                append(document, parent, child);
            }

            return;
        }
    }

    let parent = *open_elements
        .last()
        .expect("The open-elements stack must not be empty");

    append(document, parent, child);
}

fn insert_text_at_appropriate_place(document: &mut Document, open_elements: &[NodeId], text: &str) {
    if !is_html_whitespace(text) && current_node_is_table_target(document, open_elements) {
        if let Some((parent, before)) = foster_parent_location(document, open_elements) {
            document
                .insert_text_before(parent, before, text)
                .expect("Could not insert foster-parented table text");

            return;
        }
    }

    let parent = *open_elements
        .last()
        .expect("The open-elements stack must not be empty");

    document
        .append_text_child(parent, text)
        .expect("HTML tree builder generated an invalid text insertion");
}

fn element_tag(document: &Document, id: NodeId) -> Option<&str> {
    document
        .get(id)
        .and_then(|node| node.element())
        .filter(|element| element.namespace == katz_dom::ElementNamespace::Html)
        .map(|element| element.tag_name.as_str())
}

fn last_table_position(document: &Document, open_elements: &[NodeId]) -> Option<usize> {
    open_elements
        .iter()
        .rposition(|id| element_tag(document, *id) == Some("table"))
}

fn clear_active_formatting_to_last_marker(active_formatting_elements: &mut Vec<Option<NodeId>>) {
    if let Some(position) = active_formatting_elements.iter().rposition(Option::is_none) {
        active_formatting_elements.truncate(position);
    }
}

fn close_table_cell(
    document: &Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
) -> bool {
    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    let Some(cell_position) = open_elements
        .iter()
        .enumerate()
        .skip(table_position + 1)
        .filter(|(_, id)| matches!(element_tag(document, **id), Some("td" | "th")))
        .map(|(position, _)| position)
        .next_back()
    else {
        return false;
    };

    open_elements.truncate(cell_position);
    clear_active_formatting_to_last_marker(active_formatting_elements);
    true
}

fn close_table_row(document: &Document, open_elements: &mut Vec<NodeId>) -> bool {
    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    let Some(row_position) = open_elements
        .iter()
        .enumerate()
        .skip(table_position + 1)
        .filter(|(_, id)| element_tag(document, **id) == Some("tr"))
        .map(|(position, _)| position)
        .next_back()
    else {
        return false;
    };

    open_elements.truncate(row_position);
    true
}

fn ensure_table_section(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    table_position: usize,
) -> NodeId {
    if let Some(position) = open_elements
        .iter()
        .enumerate()
        .skip(table_position + 1)
        .find(|(_, id)| {
            matches!(
                element_tag(document, **id),
                Some("tbody" | "thead" | "tfoot")
            )
        })
        .map(|(position, _)| position)
    {
        // Reuse the section without removing an already-open row.
        // Callers close rows explicitly when a new row is required.
        return open_elements[position];
    }

    let table = open_elements[table_position];
    open_elements.truncate(table_position + 1);

    let section = document.create_element("tbody", Vec::new());
    append(document, table, section);
    open_elements.push(section);

    section
}

fn ensure_table_row(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    section: NodeId,
) -> NodeId {
    let section_position = open_elements
        .iter()
        .position(|id| *id == section)
        .expect("Table section must be on the open-elements stack");

    if let Some(position) = open_elements
        .iter()
        .enumerate()
        .skip(section_position + 1)
        .find(|(_, id)| element_tag(document, **id) == Some("tr"))
        .map(|(position, _)| position)
    {
        let row = open_elements[position];
        open_elements.truncate(position + 1);
        return row;
    }

    open_elements.truncate(section_position + 1);

    let row = document.create_element("tr", Vec::new());
    append(document, section, row);
    open_elements.push(row);

    row
}

fn handle_table_start_tag(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    name: &str,
    attributes: &[Attribute],
) -> bool {
    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    let table_is_fragment_wrapper = document
        .get(open_elements[table_position])
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.attributes.iter().any(|attribute| {
                attribute.name == "data-katz-fragment-table"
                    && attribute.value.starts_with("__katz_fragment_table_")
            })
        });

    let caption_fragment_context_is_open = open_elements.iter().any(|id| {
        document
            .get(*id)
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.namespace == katz_dom::ElementNamespace::Html
                    && element.tag_name == "caption"
                    && element.attributes.iter().any(|attribute| {
                        attribute.name == "data-katz-fragment-context"
                            && attribute.value.starts_with("__katz_fragment_context_")
                    })
            })
    });

    if table_is_fragment_wrapper {
        let colgroup_context = has_synthetic_fragment_context(document, open_elements, "colgroup");
        let tbody_context = has_synthetic_fragment_context(document, open_elements, "tbody");
        let tr_context = has_synthetic_fragment_context(document, open_elements, "tr");
        let td_context = has_synthetic_fragment_context(document, open_elements, "td");

        // The column-group context accepts column elements; other start
        // tags must not become children of the synthetic context.
        if colgroup_context && name != "col" {
            return true;
        }

        // These tags switch away from the table-body insertion mode in a
        // full parser, but must not pop the synthetic fragment context.
        if tbody_context
            && matches!(
                name,
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead"
            )
        {
            return true;
        }

        // Keep the synthetic row in place so cells become its children.
        if tr_context
            && matches!(
                name,
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr"
            )
        {
            return true;
        }

        // Keep the synthetic cell in place. A real nested table is still
        // handled normally because it has no fragment-wrapper marker.
        if td_context
            && matches!(
                name,
                "caption" | "col" | "colgroup" | "tbody" | "tfoot" | "thead" | "tr" | "td" | "th"
            )
        {
            return true;
        }
    }

    // In a caption fragment, these table-structure tokens are ignored
    // while the synthetic wrapper table remains the active table.
    if table_is_fragment_wrapper
        && caption_fragment_context_is_open
        && matches!(
            name,
            "caption" | "col" | "colgroup" | "tbody" | "thead" | "tfoot" | "tr" | "td" | "th"
        )
    {
        return true;
    }

    match name {
        "caption" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            open_elements.truncate(table_position + 1);

            let table = open_elements[table_position];
            let caption = document.create_element("caption", attributes.to_vec());
            append(document, table, caption);
            open_elements.push(caption);
            active_formatting_elements.push(None);

            true
        }

        "colgroup" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            open_elements.truncate(table_position + 1);

            let table = open_elements[table_position];
            let group = document.create_element("colgroup", attributes.to_vec());
            append(document, table, group);
            open_elements.push(group);

            true
        }

        "col" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            let group = if let Some(position) = open_elements
                .iter()
                .enumerate()
                .skip(table_position + 1)
                .find(|(_, id)| element_tag(document, **id) == Some("colgroup"))
                .map(|(position, _)| position)
            {
                open_elements.truncate(position + 1);
                open_elements[position]
            } else {
                open_elements.truncate(table_position + 1);
                let table = open_elements[table_position];
                let group = document.create_element("colgroup", Vec::new());
                append(document, table, group);
                open_elements.push(group);
                group
            };

            let column = document.create_element("col", attributes.to_vec());
            append(document, group, column);

            true
        }

        "tbody" | "thead" | "tfoot" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            open_elements.truncate(table_position + 1);

            let table = open_elements[table_position];
            let section = document.create_element(name, attributes.to_vec());
            append(document, table, section);
            open_elements.push(section);

            true
        }

        "tr" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            let section = ensure_table_section(document, open_elements, table_position);
            let row = document.create_element("tr", attributes.to_vec());
            append(document, section, row);
            open_elements.push(row);

            true
        }

        "td" | "th" => {
            close_table_cell(document, open_elements, active_formatting_elements);

            let table_position = last_table_position(document, open_elements)
                .expect("Table must remain on the stack");

            let section = ensure_table_section(document, open_elements, table_position);
            let row = ensure_table_row(document, open_elements, section);

            let cell = document.create_element(name, attributes.to_vec());
            append(document, row, cell);
            open_elements.push(cell);
            active_formatting_elements.push(None);

            true
        }

        "table" => {
            // In a table fragment context, an input table start tag must not
            // close the synthetic context element.
            let table_is_fragment_context = document
                .get(open_elements[table_position])
                .and_then(|node| node.element())
                .is_some_and(|element| {
                    element.attributes.iter().any(|attribute| {
                        attribute.name == "data-katz-fragment-context"
                            && attribute.value.starts_with("__katz_fragment_context_")
                    })
                });

            if table_is_fragment_context {
                return true;
            }

            // A table inside an open cell is nested content. Keep the
            // outer table and let the normal insertion path add the new one.
            let cell_is_open = open_elements
                .iter()
                .enumerate()
                .skip(table_position + 1)
                .any(|(_, id)| matches!(element_tag(document, *id), Some("td" | "th")));

            // Outside a cell, close the previous table and reprocess
            // this start tag using the normal insertion path.
            if !cell_is_open && !(table_is_fragment_wrapper && caption_fragment_context_is_open) {
                open_elements.truncate(table_position);
            }

            false
        }

        _ => false,
    }
}

fn handle_table_end_tag(
    document: &Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    name: &str,
) -> bool {
    // The marked caption is a fragment context, not a caption element
    // that an input </caption> token may close.
    if name == "caption"
        && open_elements.iter().any(|id| {
            document
                .get(*id)
                .and_then(|node| node.element())
                .is_some_and(|element| {
                    element.namespace == katz_dom::ElementNamespace::Html
                        && element.tag_name == "caption"
                        && element.attributes.iter().any(|attribute| {
                            attribute.name == "data-katz-fragment-context"
                                && attribute.value.starts_with("__katz_fragment_context_")
                        })
                })
        })
    {
        return true;
    }

    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    if name == "table"
        && document
            .get(open_elements[table_position])
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.attributes.iter().any(|attribute| {
                    attribute.name == "data-katz-fragment-context"
                        && attribute.value.starts_with("__katz_fragment_context_")
                })
            })
    {
        return true;
    }

    let table_is_fragment_wrapper = document
        .get(open_elements[table_position])
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.attributes.iter().any(|attribute| {
                attribute.name == "data-katz-fragment-table"
                    && attribute.value.starts_with("__katz_fragment_table_")
            })
        });

    if table_is_fragment_wrapper {
        let colgroup_context = has_synthetic_fragment_context(document, open_elements, "colgroup");
        let tbody_context = has_synthetic_fragment_context(document, open_elements, "tbody");
        let tr_context = has_synthetic_fragment_context(document, open_elements, "tr");
        let td_context = has_synthetic_fragment_context(document, open_elements, "td");
        let caption_context = has_synthetic_fragment_context(document, open_elements, "caption");

        if (caption_context && name == "table")
            || (colgroup_context && matches!(name, "colgroup" | "table"))
            || (tbody_context && matches!(name, "tbody" | "thead" | "tfoot" | "table"))
            || (tr_context && matches!(name, "tr" | "table"))
            || (td_context
                && matches!(
                    name,
                    "td" | "th" | "tr" | "tbody" | "thead" | "tfoot" | "table"
                ))
        {
            return true;
        }
    }

    match name {
        "td" | "th" => {
            let matching_cell = open_elements
                .iter()
                .enumerate()
                .skip(table_position + 1)
                .rfind(|(_, id)| element_tag(document, **id) == Some(name))
                .map(|(position, _)| position);

            if let Some(position) = matching_cell {
                open_elements.truncate(position);
                clear_active_formatting_to_last_marker(active_formatting_elements);
            }

            true
        }

        "tr" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);
            true
        }

        "tbody" | "thead" | "tfoot" => {
            close_table_cell(document, open_elements, active_formatting_elements);
            close_table_row(document, open_elements);

            if let Some(position) = open_elements
                .iter()
                .enumerate()
                .skip(table_position + 1)
                .rfind(|(_, id)| element_tag(document, **id) == Some(name))
                .map(|(position, _)| position)
            {
                open_elements.truncate(position);
            }

            true
        }

        "caption" => {
            if let Some(position) = open_elements
                .iter()
                .enumerate()
                .skip(table_position + 1)
                .rfind(|(_, id)| element_tag(document, **id) == Some("caption"))
                .map(|(position, _)| position)
            {
                open_elements.truncate(position);
                clear_active_formatting_to_last_marker(active_formatting_elements);
            }

            true
        }

        "table" => {
            close_table_cell(document, open_elements, active_formatting_elements);

            if let Some(position) = last_table_position(document, open_elements) {
                open_elements.truncate(position);
            }

            true
        }

        _ => false,
    }
}

fn is_formatting_element(name: &str) -> bool {
    matches!(
        name,
        "a" | "b"
            | "big"
            | "code"
            | "em"
            | "font"
            | "i"
            | "nobr"
            | "s"
            | "small"
            | "strike"
            | "strong"
            | "tt"
            | "u"
    )
}

fn clone_element(document: &mut Document, original: NodeId) -> NodeId {
    let element = document
        .get(original)
        .and_then(|node| node.element())
        .cloned()
        .expect("Formatting list entries must refer to elements");

    document.create_element_in_namespace(element.namespace, element.tag_name, element.attributes)
}

fn push_active_formatting_element(
    document: &Document,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    id: NodeId,
) {
    let new_element = document
        .get(id)
        .and_then(|node| node.element())
        .expect("Formatting element must exist");

    let start = active_formatting_elements
        .iter()
        .rposition(Option::is_none)
        .map_or(0, |position| position + 1);

    let mut identical = Vec::new();

    for (position, existing) in active_formatting_elements.iter().enumerate().skip(start) {
        let Some(existing_id) = *existing else {
            continue;
        };

        let is_identical = document
            .get(existing_id)
            .and_then(|node| node.element())
            .is_some_and(|element| element == new_element);

        if is_identical {
            identical.push(position);
        }
    }

    // Noah's Ark condition: retain at most three identical entries
    // between the most recent marker and the end of the list.
    if identical.len() == 3 {
        active_formatting_elements.remove(identical[0]);
    }

    active_formatting_elements.push(Some(id));
}

fn reconstruct_active_formatting_elements(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut [Option<NodeId>],
) {
    let Some(mut position) = active_formatting_elements.len().checked_sub(1) else {
        return;
    };

    let Some(last_entry) = active_formatting_elements[position] else {
        return;
    };

    if open_elements.contains(&last_entry) {
        return;
    }

    // Walk backwards to the first entry after a marker or an entry
    // that is already on the stack of open elements.
    while position > 0 {
        match active_formatting_elements[position - 1] {
            None => break,
            Some(id) if open_elements.contains(&id) => break,
            Some(_) => position -= 1,
        }
    }

    while position < active_formatting_elements.len() {
        let old_id = active_formatting_elements[position]
            .expect("Formatting reconstruction cannot cross a marker");

        let new_id = clone_element(document, old_id);
        active_formatting_elements[position] = Some(new_id);

        insert_node_at_appropriate_place(document, open_elements, new_id);
        open_elements.push(new_id);

        position += 1;
    }
}

fn is_text_mode_element(document: &Document, open_elements: &[NodeId]) -> bool {
    open_elements
        .last()
        .and_then(|id| document.get(*id))
        .and_then(|node| node.element())
        .is_some_and(|element| {
            matches!(
                element.tag_name.as_str(),
                "script"
                    | "style"
                    | "title"
                    | "textarea"
                    | "xmp"
                    | "iframe"
                    | "noembed"
                    | "noframes"
                    | "noscript"
                    | "plaintext"
            )
        })
}

fn is_special_element(document: &Document, id: NodeId) -> bool {
    document
        .get(id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            matches!(
                element.tag_name.as_str(),
                "address"
                    | "applet"
                    | "area"
                    | "article"
                    | "aside"
                    | "base"
                    | "basefont"
                    | "bgsound"
                    | "blockquote"
                    | "body"
                    | "br"
                    | "button"
                    | "caption"
                    | "center"
                    | "col"
                    | "colgroup"
                    | "dd"
                    | "details"
                    | "dir"
                    | "div"
                    | "dl"
                    | "dt"
                    | "embed"
                    | "fieldset"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "form"
                    | "frame"
                    | "frameset"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "head"
                    | "header"
                    | "hgroup"
                    | "hr"
                    | "iframe"
                    | "img"
                    | "input"
                    | "keygen"
                    | "li"
                    | "link"
                    | "listing"
                    | "main"
                    | "marquee"
                    | "menu"
                    | "meta"
                    | "nav"
                    | "noembed"
                    | "noframes"
                    | "noscript"
                    | "object"
                    | "ol"
                    | "p"
                    | "param"
                    | "plaintext"
                    | "pre"
                    | "script"
                    | "search"
                    | "section"
                    | "select"
                    | "source"
                    | "style"
                    | "summary"
                    | "table"
                    | "tbody"
                    | "td"
                    | "template"
                    | "textarea"
                    | "tfoot"
                    | "th"
                    | "thead"
                    | "title"
                    | "tr"
                    | "track"
                    | "ul"
                    | "wbr"
                    | "xmp"
            )
        })
}

fn run_adoption_agency_algorithm(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    subject: &str,
) -> bool {
    // The current node can be a same-named element that is not in the
    // active formatting list. In that case, the standard says to pop it.
    if let Some(current) = open_elements.last().copied() {
        let current_matches = document
            .get(current)
            .and_then(|node| node.element())
            .is_some_and(|element| element.tag_name == subject);

        if current_matches && !active_formatting_elements.contains(&Some(current)) {
            open_elements.pop();
            return true;
        }
    }

    // The algorithm may repeat for the same end tag, but never more
    // than eight outer iterations.
    for _ in 0..8 {
        let list_start = active_formatting_elements
            .iter()
            .rposition(Option::is_none)
            .map_or(0, |position| position + 1);

        let formatting_position =
            (list_start..active_formatting_elements.len())
                .rev()
                .find(|position| {
                    active_formatting_elements[*position].is_some_and(|id| {
                        document
                            .get(id)
                            .and_then(|node| node.element())
                            .is_some_and(|element| element.tag_name == subject)
                    })
                });

        let Some(formatting_list_position) = formatting_position else {
            // No formatting element: let the caller use generic end-tag
            // handling instead.
            return false;
        };

        let formatting_element = active_formatting_elements[formatting_list_position]
            .expect("The selected formatting entry cannot be a marker");

        let Some(formatting_stack_position) = open_elements
            .iter()
            .position(|id| *id == formatting_element)
        else {
            active_formatting_elements.remove(formatting_list_position);
            return true;
        };

        if !has_element_in_scope(document, open_elements, subject) {
            return true;
        }

        // In our root-to-current vector, entries after the formatting
        // element are lower in the conceptual open-elements stack.
        let furthest_position = ((formatting_stack_position + 1)..open_elements.len())
            .rev()
            .find(|position| is_special_element(document, open_elements[*position]));

        let Some(furthest_position) = furthest_position else {
            // No furthest block: pop the formatting element and everything
            // above it from the stack, then remove its formatting entry.
            open_elements.truncate(formatting_stack_position);
            active_formatting_elements.remove(formatting_list_position);
            return true;
        };

        let furthest_block = open_elements[furthest_position];
        let common_ancestor = open_elements[formatting_stack_position - 1];

        let mut bookmark = formatting_list_position;
        let mut cursor_position = furthest_position;
        let mut last_node = furthest_block;
        let mut inner_loop_counter = 0usize;

        loop {
            inner_loop_counter += 1;

            if cursor_position == 0 {
                break;
            }

            let node_position = cursor_position - 1;
            let node = open_elements[node_position];

            if node == formatting_element {
                break;
            }

            let mut active_position = active_formatting_elements
                .iter()
                .position(|entry| *entry == Some(node));

            // Entries removed after the third inner-loop iteration must
            // also be removed from the open-elements stack.
            if inner_loop_counter > 3 {
                if let Some(position) = active_position {
                    if position < bookmark {
                        bookmark -= 1;
                    }

                    active_formatting_elements.remove(position);
                    active_position = None;
                }
            }

            let Some(active_position) = active_position else {
                open_elements.remove(node_position);
                cursor_position = node_position;
                continue;
            };

            let new_node = clone_element(document, node);

            active_formatting_elements[active_position] = Some(new_node);
            open_elements[node_position] = new_node;

            if last_node == furthest_block {
                bookmark = active_position + 1;
            }

            document
                .move_child_before(new_node, last_node, None)
                .expect("Adoption agency could not move a node into a formatting clone");

            last_node = new_node;
            cursor_position = node_position;
        }

        // Reparent the result of the inner loop under the common ancestor.
        document
            .move_child_before(common_ancestor, last_node, None)
            .expect("Adoption agency could not reparent the furthest block");

        // Create the replacement formatting element using the original
        // element's tag name and attributes.
        let new_formatting_element = clone_element(document, formatting_element);

        let furthest_children = document
            .get(furthest_block)
            .expect("Furthest block must exist")
            .children()
            .to_vec();

        for child in furthest_children {
            document
                .move_child_before(new_formatting_element, child, None)
                .expect("Adoption agency could not move a furthest-block child");
        }

        document
            .append_child(furthest_block, new_formatting_element)
            .expect("Adoption agency could not append the replacement formatting element");

        // Replace the old formatting entry at the bookmark.
        let old_list_position = active_formatting_elements
            .iter()
            .position(|entry| *entry == Some(formatting_element))
            .expect("Original formatting entry must remain in the list");

        if old_list_position < bookmark {
            bookmark -= 1;
        }

        active_formatting_elements.remove(old_list_position);
        let insertion_position = bookmark.min(active_formatting_elements.len());

        active_formatting_elements.insert(insertion_position, Some(new_formatting_element));

        // Put the replacement immediately below the furthest block in the
        // root-to-current representation of the open-elements stack.
        let old_stack_position = open_elements
            .iter()
            .position(|id| *id == formatting_element)
            .expect("Original formatting element must remain on the stack");

        open_elements.remove(old_stack_position);

        let new_furthest_position = open_elements
            .iter()
            .position(|id| *id == furthest_block)
            .expect("Furthest block must remain on the stack");

        open_elements.insert(new_furthest_position + 1, new_formatting_element);

        // The outer loop repeats, as required by the parsing algorithm.
    }

    true
}

fn should_reconstruct_before_start_tag(name: &str) -> bool {
    !start_tag_closes_paragraph(name)
        && !matches!(
            name,
            "li" | "dd"
                | "dt"
                | "table"
                | "caption"
                | "col"
                | "colgroup"
                | "tbody"
                | "tfoot"
                | "thead"
                | "tr"
                | "td"
                | "th"
        )
}

fn find_active_formatting_position(
    document: &Document,
    active_formatting_elements: &[Option<NodeId>],
    target: &str,
) -> Option<usize> {
    let start = active_formatting_elements
        .iter()
        .rposition(Option::is_none)
        .map_or(0, |position| position + 1);

    (start..active_formatting_elements.len())
        .rev()
        .find(|position| {
            active_formatting_elements[*position].is_some_and(|id| {
                document
                    .get(id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == target)
            })
        })
}

fn handle_generic_end_tag(document: &Document, open_elements: &mut Vec<NodeId>, target: &str) {
    for position in (0..open_elements.len()).rev() {
        let id = open_elements[position];

        let Some(element) = document.get(id).and_then(|node| node.element()) else {
            continue;
        };

        if element.tag_name == target {
            generate_implied_end_tags(document, open_elements, Some(target));
            open_elements.truncate(position);
            return;
        }

        // A generic end tag cannot close an element across a special
        // element that is higher in the open-elements stack.
        if is_special_element(document, id) {
            return;
        }
    }
}

fn current_element_is(document: &Document, open_elements: &[NodeId], target: &str) -> bool {
    open_elements
        .last()
        .and_then(|id| document.get(*id))
        .and_then(|node| node.element())
        .is_some_and(|element| element.tag_name == target)
}

fn has_element_in_scope(document: &Document, open_elements: &[NodeId], target: &str) -> bool {
    for id in open_elements.iter().rev() {
        let Some(element) = document.get(*id).and_then(|node| node.element()) else {
            continue;
        };

        let name = element.tag_name.as_str();

        if name == target {
            return true;
        }

        if matches!(
            name,
            "applet"
                | "caption"
                | "html"
                | "table"
                | "td"
                | "th"
                | "marquee"
                | "object"
                | "template"
        ) {
            return false;
        }
    }

    false
}

fn generate_implied_end_tags(
    document: &Document,
    open_elements: &mut Vec<NodeId>,
    except: Option<&str>,
) {
    while let Some(name) = open_elements
        .last()
        .and_then(|id| document.get(*id))
        .and_then(|node| node.element())
        .map(|element| element.tag_name.as_str())
    {
        if except == Some(name)
            || !matches!(
                name,
                "dd" | "dt" | "li" | "optgroup" | "option" | "p" | "rb" | "rp" | "rt" | "rtc"
            )
        {
            break;
        }

        open_elements.pop();
    }
}

fn close_previous_list_item(document: &Document, open_elements: &mut Vec<NodeId>) {
    if let Some(position) = find_in_list_item_scope(document, open_elements) {
        open_elements.truncate(position);
    }
}

fn find_in_list_item_scope(document: &Document, open_elements: &[NodeId]) -> Option<usize> {
    for position in (0..open_elements.len()).rev() {
        let Some(element) = document
            .get(open_elements[position])
            .and_then(|node| node.element())
        else {
            continue;
        };

        match element.tag_name.as_str() {
            "li" => return Some(position),
            "ol" | "ul" | "html" | "template" => return None,
            _ => {}
        }
    }

    None
}

fn find_in_button_scope(
    document: &Document,
    open_elements: &[NodeId],
    target: &str,
) -> Option<usize> {
    for position in (0..open_elements.len()).rev() {
        let Some(element) = document
            .get(open_elements[position])
            .and_then(|node| node.element())
        else {
            continue;
        };

        if element.tag_name == target {
            return Some(position);
        }

        if matches!(
            element.tag_name.as_str(),
            "applet"
                | "caption"
                | "html"
                | "marquee"
                | "object"
                | "table"
                | "td"
                | "th"
                | "template"
                | "button"
        ) {
            return None;
        }
    }

    None
}

fn close_paragraph_if_in_button_scope(document: &Document, open_elements: &mut Vec<NodeId>) {
    if let Some(position) = find_in_button_scope(document, open_elements, "p") {
        // Remove the paragraph and anything nested inside it from the
        // stack. The DOM nodes themselves remain in their existing tree.
        open_elements.truncate(position);
    }
}

fn start_tag_closes_paragraph(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "center"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "listing"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "ul"
            | "xmp"
    )
}

fn close_current_heading(document: &Document, open_elements: &mut Vec<NodeId>) {
    let is_heading = open_elements
        .last()
        .and_then(|id| document.get(*id))
        .and_then(|node| node.element())
        .is_some_and(|element| {
            matches!(
                element.tag_name.as_str(),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            )
        });

    if is_heading {
        open_elements.pop();
    }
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
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "keygen"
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
    PlainText,
}

fn parse_comment(chars: &[char], start: usize) -> (String, usize) {
    let content_start = start + 4;

    // The comment-start and comment-start-dash states both
    // permit an abrupt closing of an empty comment.
    if chars.get(content_start) == Some(&'>') {
        return (String::new(), content_start + 1);
    }

    if starts_with(chars, content_start, "->") {
        return (String::new(), content_start + 2);
    }

    let comment_data = |end: usize| -> String {
        chars[content_start..end]
            .iter()
            .map(|character| {
                if *character == '\0' {
                    '\u{FFFD}'
                } else {
                    *character
                }
            })
            .collect()
    };

    let mut cursor = content_start;

    while cursor < chars.len() {
        let closing_length = if starts_with(chars, cursor, "-->") {
            Some(3)
        } else if starts_with(chars, cursor, "--!>") {
            Some(4)
        } else {
            None
        };

        if let Some(length) = closing_length {
            return (comment_data(cursor), cursor + length);
        }

        cursor += 1;
    }

    // An unterminated comment consumes the rest of the input.
    (comment_data(chars.len()), chars.len())
}

fn is_doctype_whitespace(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
}

fn skip_doctype_whitespace(chars: &[char], cursor: &mut usize) {
    while chars
        .get(*cursor)
        .is_some_and(|character| is_doctype_whitespace(*character))
    {
        *cursor += 1;
    }
}

fn make_doctype_token(
    name: String,
    public_identifier: Option<String>,
    system_identifier: Option<String>,
    force_quirks: bool,
) -> Token {
    Token::Doctype {
        name,
        public_identifier,
        system_identifier,
        force_quirks,
    }
}

fn consume_quoted_doctype_identifier(chars: &[char], cursor: usize) -> (String, usize, bool) {
    let quote = chars[cursor];
    let mut position = cursor + 1;
    let mut value = String::new();

    while position < chars.len() && chars[position] != quote {
        let character = chars[position];

        value.push(if character == '\0' {
            '\u{FFFD}'
        } else {
            character
        });

        position += 1;
    }

    let closed = position < chars.len();

    if closed {
        position += 1;
    }

    (value, position, closed)
}

fn consume_bogus_doctype(
    chars: &[char],
    mut cursor: usize,
    name: String,
    public_identifier: Option<String>,
    system_identifier: Option<String>,
    force_quirks: bool,
) -> (Token, usize) {
    while cursor < chars.len() && chars[cursor] != '>' {
        cursor += 1;
    }

    if cursor < chars.len() {
        cursor += 1;
    }

    (
        make_doctype_token(name, public_identifier, system_identifier, force_quirks),
        cursor,
    )
}

fn parse_doctype(chars: &[char], keyword_start: usize) -> (Token, usize) {
    // keyword_start points at the D in DOCTYPE.
    let mut cursor = keyword_start + 7;
    let mut name = String::new();
    let mut public_identifier = None;
    let mut system_identifier = None;

    skip_doctype_whitespace(chars, &mut cursor);

    if cursor >= chars.len() {
        return (
            make_doctype_token(name, public_identifier, system_identifier, true),
            cursor,
        );
    }

    if chars[cursor] == '>' {
        return (
            make_doctype_token(name, public_identifier, system_identifier, true),
            cursor + 1,
        );
    }

    // Before DOCTYPE name / DOCTYPE name states.
    while cursor < chars.len() && !is_doctype_whitespace(chars[cursor]) && chars[cursor] != '>' {
        let character = chars[cursor];

        name.push(if character == '\0' {
            '\u{FFFD}'
        } else {
            character.to_ascii_lowercase()
        });

        cursor += 1;
    }

    if cursor >= chars.len() {
        return (
            make_doctype_token(name, public_identifier, system_identifier, true),
            cursor,
        );
    }

    if chars[cursor] == '>' {
        return (
            make_doctype_token(name, public_identifier, system_identifier, false),
            cursor + 1,
        );
    }

    skip_doctype_whitespace(chars, &mut cursor);

    if cursor >= chars.len() {
        return (
            make_doctype_token(name, public_identifier, system_identifier, true),
            cursor,
        );
    }

    if chars[cursor] == '>' {
        return (
            make_doctype_token(name, public_identifier, system_identifier, false),
            cursor + 1,
        );
    }

    // After DOCTYPE name state.
    if starts_with_ascii_case(chars, cursor, "PUBLIC") {
        cursor += 6;
        skip_doctype_whitespace(chars, &mut cursor);

        if cursor >= chars.len() {
        } else if matches!(chars[cursor], '"' | '\'') {
            let (identifier, next, closed) = consume_quoted_doctype_identifier(chars, cursor);

            public_identifier = Some(identifier);
            cursor = next;

            if !closed {
            } else {
                skip_doctype_whitespace(chars, &mut cursor);

                if cursor >= chars.len() {
                } else if chars[cursor] == '>' {
                    return (
                        make_doctype_token(name, public_identifier, system_identifier, false),
                        cursor + 1,
                    );
                } else if matches!(chars[cursor], '"' | '\'') {
                    // A system identifier may immediately follow the
                    // public identifier, without intervening whitespace.
                    let (identifier, next, system_closed) =
                        consume_quoted_doctype_identifier(chars, cursor);

                    system_identifier = Some(identifier);
                    cursor = next;

                    if !system_closed {
                    } else {
                        skip_doctype_whitespace(chars, &mut cursor);

                        if cursor >= chars.len() {
                        } else if chars[cursor] == '>' {
                            return (
                                make_doctype_token(
                                    name,
                                    public_identifier,
                                    system_identifier,
                                    false,
                                ),
                                cursor + 1,
                            );
                        } else {
                            // Unexpected characters after a system
                            // identifier enter the bogus DOCTYPE state.
                            return consume_bogus_doctype(
                                chars,
                                cursor,
                                name,
                                public_identifier,
                                system_identifier,
                                false,
                            );
                        }
                    }
                }
            }
        }
    } else if starts_with_ascii_case(chars, cursor, "SYSTEM") {
        cursor += 6;
        skip_doctype_whitespace(chars, &mut cursor);

        if cursor >= chars.len() {
        } else if matches!(chars[cursor], '"' | '\'') {
            let (identifier, next, closed) = consume_quoted_doctype_identifier(chars, cursor);

            system_identifier = Some(identifier);
            cursor = next;

            if !closed {
            } else {
                skip_doctype_whitespace(chars, &mut cursor);

                if cursor >= chars.len() {
                } else if chars[cursor] == '>' {
                    return (
                        make_doctype_token(name, public_identifier, system_identifier, false),
                        cursor + 1,
                    );
                } else {
                    return consume_bogus_doctype(
                        chars,
                        cursor,
                        name,
                        public_identifier,
                        system_identifier,
                        false,
                    );
                }
            }
        }
    }

    consume_bogus_doctype(
        chars,
        cursor,
        name,
        public_identifier,
        system_identifier,
        true,
    )
}

fn tokenize(input: &str) -> Vec<Token> {
    let chars: Vec<char> = input.chars().collect();
    let mut cursor = 0;
    let mut tokens = Vec::new();
    let mut text_mode: Option<(String, TextMode)> = None;

    // (lowercase tag name, is SVG namespace, is HTML integration point)
    use katz_dom::ElementNamespace;

    // (lowercase tag name, namespace, HTML integration point, MathML text integration point)
    let mut foreign_stack: Vec<(String, ElementNamespace, bool, bool)> = Vec::new();

    while cursor < chars.len() {
        // Handle text elements until their appropriate closing tag.
        if let Some((tag_name, mode)) = text_mode.clone() {
            if matches!(mode, TextMode::PlainText) {
                let raw: String = chars[cursor..].iter().collect();
                if !raw.is_empty() {
                    tokens.push(Token::Text(raw.replace('\0', "\u{FFFD}")));
                }
                cursor = chars.len();
                continue;
            }

            match find_appropriate_end_tag(&chars, cursor, &tag_name) {
                Some(end) if end > cursor => {
                    let raw: String = chars[cursor..end].iter().collect();

                    let text = match mode {
                        TextMode::Rcdata => decode_entities(&raw, false),
                        TextMode::RawText | TextMode::ScriptData | TextMode::PlainText => raw,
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
                        TextMode::RawText | TextMode::ScriptData | TextMode::PlainText => raw,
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
            let (text, next) = parse_comment(&chars, cursor);
            tokens.push(Token::Comment(text));
            cursor = next;
            continue;
        }

        if starts_with_ascii_case(&chars, cursor, "<!DOCTYPE") {
            let (token, next) = parse_doctype(&chars, cursor + 2);
            tokens.push(token);
            cursor = next;
            continue;
        }

        if starts_with_ascii_case(&chars, cursor, "<!") {
            cursor += 2;
            let start = cursor;

            while cursor < chars.len() && chars[cursor] != '>' {
                cursor += 1;
            }

            let body: String = chars[start..cursor].iter().collect();
            tokens.push(Token::Comment(body));

            if cursor < chars.len() {
                cursor += 1;
            }

            continue;
        }

        if starts_with(&chars, cursor, "<?") {
            match parse_processing_instruction(&chars, cursor) {
                Some((token, next)) => {
                    tokens.push(token);
                    cursor = next;
                }
                None => {
                    // Incomplete processing instructions at EOF are ignored.
                    cursor = chars.len();
                }
            }

            continue;
        }

        if starts_with(&chars, cursor, "</") {
            let next = cursor + 2;

            // EOF immediately after "</": emit both characters as text.
            if next >= chars.len() {
                tokens.push(Token::Text("</".into()));
                cursor = chars.len();
                continue;
            }

            // "</>" is a missing-end-tag-name parse error.
            // Ignore the malformed opener.
            if chars[next] == '>' {
                cursor = next + 1;
                continue;
            }

            // A non-letter after "</" starts a bogus comment.
            if !chars[next].is_ascii_alphabetic() {
                let mut end = next;

                while end < chars.len() && chars[end] != '>' {
                    end += 1;
                }

                let text: String = chars[next..end]
                    .iter()
                    .collect::<String>()
                    .replace('\0', "\u{FFFD}");

                tokens.push(Token::Comment(text));

                cursor = if end < chars.len() { end + 1 } else { end };

                continue;
            }

            // A valid end tag starts with an ASCII letter.
            let mut end = next;

            while end < chars.len()
                && !chars[end].is_ascii_whitespace()
                && !matches!(chars[end], '>' | '/')
            {
                end += 1;
            }

            let name: String = chars[next..end]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();

            while end < chars.len() && chars[end] != '>' {
                end += 1;
            }

            if end < chars.len() {
                end += 1;
            }

            if let Some(position) = foreign_stack
                .iter()
                .rposition(|(open_name, _, _, _)| open_name == &name)
            {
                foreign_stack.truncate(position);
            }

            tokens.push(Token::EndTag(name));
            cursor = end;
            continue;
        }

        // A start tag must begin with an ASCII alphabetic character.
        // Otherwise emit '<' as text and reconsume the following character.
        if cursor + 1 >= chars.len() || !chars[cursor + 1].is_ascii_alphabetic() {
            tokens.push(Token::Text("<".into()));
            cursor += 1;
            continue;
        }

        if let Some((token, next)) = parse_start_tag(&chars, cursor) {
            if let Token::StartTag {
                name,
                attributes,
                self_closing,
                ..
            } = &token
            {
                let parent_namespace = foreign_stack
                    .last()
                    .map(|(_, namespace, _, _)| *namespace)
                    .unwrap_or(ElementNamespace::Html);

                let parent_is_html_integration_point = foreign_stack
                    .last()
                    .is_some_and(|(_, _, integration_point, _)| *integration_point);

                let parent_is_mathml_text_integration_point =
                    foreign_stack
                        .last()
                        .is_some_and(|(_, namespace, _, text_point)| {
                            *namespace == ElementNamespace::MathMl && *text_point
                        });

                let parent_is_annotation_xml =
                    foreign_stack.last().is_some_and(|(tag, namespace, _, _)| {
                        *namespace == ElementNamespace::MathMl && tag == "annotation-xml"
                    });

                let process_as_html = parent_namespace == ElementNamespace::Html
                    || parent_is_html_integration_point
                    || (parent_is_mathml_text_integration_point
                        && !matches!(name.as_str(), "mglyph" | "malignmark"))
                    || (parent_is_annotation_xml && name == "svg");

                let namespace = if process_as_html {
                    match name.as_str() {
                        "svg" => ElementNamespace::Svg,
                        "math" => ElementNamespace::MathMl,
                        _ => ElementNamespace::Html,
                    }
                } else {
                    parent_namespace
                };

                let adjusted_name = if namespace == ElementNamespace::Svg {
                    adjust_svg_tag_name(name).to_ascii_lowercase()
                } else {
                    name.clone()
                };

                // Text modes only apply to HTML-namespace elements.
                text_mode = if namespace != ElementNamespace::Html {
                    None
                } else {
                    match name.as_str() {
                        "title" | "textarea" => Some((name.clone(), TextMode::Rcdata)),

                        "style" | "xmp" | "iframe" | "noembed" | "noframes" => {
                            Some((name.clone(), TextMode::RawText))
                        }

                        "script" => Some((name.clone(), TextMode::ScriptData)),
                        "plaintext" => Some((name.clone(), TextMode::PlainText)),

                        _ => None,
                    }
                };

                let integration_point = match namespace {
                    ElementNamespace::Svg => {
                        matches!(adjusted_name.as_str(), "foreignobject" | "desc" | "title")
                    }
                    ElementNamespace::MathMl => {
                        name == "annotation-xml"
                            && attributes.iter().any(|attribute| {
                                attribute.name == "encoding"
                                    && (attribute.value.eq_ignore_ascii_case("text/html")
                                        || attribute
                                            .value
                                            .eq_ignore_ascii_case("application/xhtml+xml"))
                            })
                    }
                    ElementNamespace::Html => false,
                };

                let mathml_text_integration_point = namespace == ElementNamespace::MathMl
                    && matches!(name.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext");

                if !*self_closing && (namespace != ElementNamespace::Html || !is_void_element(name))
                {
                    foreign_stack.push((
                        adjusted_name,
                        namespace,
                        integration_point,
                        mathml_text_integration_point,
                    ));
                }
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

fn parse_processing_instruction(chars: &[char], start: usize) -> Option<(Token, usize)> {
    let mut cursor = start + 2;

    if cursor >= chars.len() {
        return None;
    }

    let target_start = cursor;

    // Processing instruction targets must start with an ASCII letter
    // or underscore.
    if !(chars[cursor].is_ascii_alphabetic() || chars[cursor] == '_') {
        return Some(bogus_processing_instruction_comment(
            chars,
            cursor,
            "?".to_owned(),
        ));
    }

    cursor += 1;

    // Consume the remainder of the target.
    while cursor < chars.len()
        && (chars[cursor].is_ascii_alphanumeric() || matches!(chars[cursor], '-' | '_'))
    {
        cursor += 1;
    }

    let target: String = chars[target_start..cursor].iter().collect();

    // EOF before the target delimiter means the PI is ignored.
    if cursor >= chars.len() {
        return None;
    }

    // XML processing-instruction targets remain comments for compatibility.
    if target.eq_ignore_ascii_case("xml") || target.eq_ignore_ascii_case("xml-stylesheet") {
        return Some(bogus_processing_instruction_comment(
            chars,
            cursor,
            format!("?{target}"),
        ));
    }

    // Only whitespace, '?' and '>' terminate a valid target.
    if !matches!(
        chars[cursor],
        '\t' | '\n' | '\u{000C}' | '\r' | ' ' | '?' | '>'
    ) {
        return Some(bogus_processing_instruction_comment(
            chars,
            cursor,
            format!("?{target}"),
        ));
    }

    // The after-target state ignores ASCII whitespace.
    while cursor < chars.len() && matches!(chars[cursor], '\t' | '\n' | '\u{000C}' | '\r' | ' ') {
        cursor += 1;
    }

    let mut data = String::new();

    // A processing instruction ends at '>' or '?>'.
    // A question mark not followed by '>' becomes data.
    while cursor < chars.len() {
        match chars[cursor] {
            '>' => {
                return Some((Token::ProcessingInstruction { target, data }, cursor + 1));
            }

            '?' if cursor + 1 < chars.len() && chars[cursor + 1] == '>' => {
                return Some((Token::ProcessingInstruction { target, data }, cursor + 2));
            }

            '?' => {
                data.push('?');
                cursor += 1;
            }

            character => {
                data.push(character);
                cursor += 1;
            }
        }
    }

    // EOF inside the PI: discard it.
    None
}

fn bogus_processing_instruction_comment(
    chars: &[char],
    mut cursor: usize,
    mut data: String,
) -> (Token, usize) {
    while cursor < chars.len() && chars[cursor] != '>' {
        let character = chars[cursor];
        data.push(if character == '\0' {
            '\u{FFFD}'
        } else {
            character
        });
        cursor += 1;
    }

    if cursor < chars.len() {
        cursor += 1;
    }

    (Token::Comment(data), cursor)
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
                name: "html".into(),
                public_identifier: None,
                system_identifier: None,
                force_quirks: false,
            }
        );

        assert_eq!(
            document.get(children[1]).unwrap().kind(),
            &NodeKind::Comment(" Katz ".into())
        );
    }
}

#[cfg(test)]
mod comment_tokenizer_tests {
    use super::{Token, tokenize};

    #[test]
    fn abrupt_empty_comments_close_immediately() {
        for input in ["<!-->", "<!--->"] {
            let tokens = tokenize(input);

            assert_eq!(tokens.len(), 1);
            assert!(matches!(
                tokens.first(),
                Some(Token::Comment(data)) if data.is_empty()
            ));
        }
    }

    #[test]
    fn abrupt_comment_closures_do_not_swallow_following_markup() {
        let tokens = tokenize("<!--><div>--<!-->");

        assert_eq!(tokens.len(), 4);
        assert!(matches!(
            tokens.first(),
            Some(Token::Comment(data)) if data.is_empty()
        ));
        assert!(matches!(
            tokens.get(1),
            Some(Token::StartTag { name, .. }) if name == "div"
        ));
        assert!(matches!(
            tokens.get(2),
            Some(Token::Text(text)) if text == "--"
        ));
        assert!(matches!(
            tokens.get(3),
            Some(Token::Comment(data)) if data.is_empty()
        ));
    }

    #[test]
    fn comment_end_bang_closes_the_comment() {
        let tokens = tokenize("FOO<!-- BAR --!>BAZ");

        assert_eq!(tokens.len(), 3);
        assert!(matches!(
            tokens.first(),
            Some(Token::Text(text)) if text == "FOO"
        ));
        assert!(matches!(
            tokens.get(1),
            Some(Token::Comment(data)) if data == " BAR "
        ));
        assert!(matches!(
            tokens.get(2),
            Some(Token::Text(text)) if text == "BAZ"
        ));
    }
}
