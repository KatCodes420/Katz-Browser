//! Initial HTML tokenizer and tree builder for Katz Browser.
//!
//! This is an incremental implementation, not yet a complete
//! WHATWG HTML parsing algorithm.

mod entities;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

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
    Cdata(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TemplateInsertionMode {
    Template,
    Body,
    Table,
    ColumnGroup,
    TableBody,
    Row,
    Cell,
}

#[derive(Clone, Debug)]
struct TemplateFrame {
    element: NodeId,
    insertion_mode: TemplateInsertionMode,
    resume_open_elements: Vec<NodeId>,
    active_formatting_marker_index: usize,
    resume_in_body: bool,
    resume_after_body: bool,
    resume_after_after_body: bool,
    resume_after_head: bool,
    resume_before_head: bool,
}

#[derive(Clone, Copy, Debug)]
struct ParserStructure {
    html: NodeId,
    head: Option<NodeId>,
    body: Option<NodeId>,
    materialize_head_body: bool,
    frameset_replaced_body: bool,
}

impl ParserStructure {
    fn head_or_html(self) -> NodeId {
        self.head.unwrap_or(self.html)
    }

    fn body_or_html(self) -> NodeId {
        self.body.unwrap_or(self.html)
    }
}

pub fn parse(input: &str) -> Document {
    parse_with_scripting(input, true)
}

/// Parse a complete HTML document with an explicit scripting setting.
pub fn parse_with_scripting(input: &str, scripting_enabled: bool) -> Document {
    parse_with_scripting_and_script_handler(input, scripting_enabled, |_, _| {})
}

/// Parse a document and invoke a callback when the parser closes an HTML script
/// element outside template contents.
pub fn parse_with_scripting_and_script_handler<F>(
    input: &str,
    scripting_enabled: bool,
    mut script_handler: F,
) -> Document
where
    F: FnMut(&mut Document, katz_dom::NodeId),
{
    parse_with_scripting_and_parser_handler(input, scripting_enabled, |document, id, _| {
        script_handler(document, id);
    })
}

/// Parse a document and provide the active parser input to each script callback.
pub fn parse_with_scripting_and_parser_handler<F>(
    input: &str,
    scripting_enabled: bool,
    script_handler: F,
) -> Document
where
    F: FnMut(&mut Document, katz_dom::NodeId, &ParserInput),
{
    parse_with_scripting_and_parser_handler_with_input(input, scripting_enabled, script_handler).0
}

/// Parse a document and also return its parser-input metadata.
pub fn parse_with_scripting_and_parser_handler_with_input<F>(
    input: &str,
    scripting_enabled: bool,
    script_handler: F,
) -> (Document, ParserInput)
where
    F: FnMut(&mut Document, katz_dom::NodeId, &ParserInput),
{
    parse_with_scripting_and_parser_handler_with_input_and_checkpoint(
        input,
        scripting_enabled,
        script_handler,
        |_, _| {},
    )
}

/// Parse a document with parser-script callbacks and token-boundary checkpoints.
///
/// The checkpoint runs before each token is processed and once more at EOF.
/// It can be used by a host to process completed asynchronous resources on the
/// parser thread while preserving the parser's in-progress document.
pub fn parse_with_scripting_and_parser_handler_with_input_and_checkpoint<F, C>(
    input: &str,
    scripting_enabled: bool,
    mut script_handler: F,
    mut parser_checkpoint: C,
) -> (Document, ParserInput)
where
    F: FnMut(&mut Document, katz_dom::NodeId, &ParserInput),
    C: FnMut(&mut Document, &ParserInput),
{
    let tokens = Tokenizer::new(input, None, scripting_enabled);
    let parser_input = tokens.parser_input();

    let document = parse_tokens_with_fragment_context_and_scripting_with_checkpoint(
        tokens,
        None,
        scripting_enabled,
        &parser_input,
        &mut script_handler,
        &mut parser_checkpoint,
    );

    (document, parser_input)
}

fn append_fragment_scaffold_element(
    document: &mut Document,
    parent: NodeId,
    namespace: katz_dom::ElementNamespace,
    tag: &str,
    attributes: Vec<katz_dom::Attribute>,
) -> NodeId {
    let element = document.create_element_in_namespace(namespace, tag, attributes);
    append(document, parent, element);
    element
}

fn is_html_element_named(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .get(id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == name
        })
}

fn has_html_attribute(document: &Document, id: NodeId, name: &str) -> bool {
    document
        .get(id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.namespace == katz_dom::ElementNamespace::Html
                && element
                    .attributes
                    .iter()
                    .any(|attribute| attribute.name == name)
        })
}

fn collect_html_descendants_named(
    document: &Document,
    parent: NodeId,
    name: &str,
    output: &mut Vec<NodeId>,
) {
    let children = document
        .get(parent)
        .map(|node| node.children().to_vec())
        .unwrap_or_default();

    for child in children {
        if is_html_element_named(document, child, name) {
            output.push(child);
        }

        collect_html_descendants_named(document, child, name, output);
    }
}

fn collect_select_options(document: &Document, select: NodeId) -> Vec<NodeId> {
    fn walk(document: &Document, parent: NodeId, optgroup_depth: usize, output: &mut Vec<NodeId>) {
        let children = document
            .get(parent)
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        for child in children {
            let element = document.get(child).and_then(|node| node.element());

            if let Some(element) = element {
                if element.namespace == katz_dom::ElementNamespace::Html {
                    match element.tag_name.as_str() {
                        "option" => {
                            output.push(child);
                            continue;
                        }
                        "select" | "hr" | "datalist" | "selectedcontent" => continue,
                        "optgroup" if optgroup_depth > 0 => continue,
                        _ => {}
                    }

                    let next_depth = if element.tag_name == "optgroup" {
                        optgroup_depth + 1
                    } else {
                        optgroup_depth
                    };

                    walk(document, child, next_depth, output);
                    continue;
                }
            }

            walk(document, child, optgroup_depth, output);
        }
    }

    let mut options = Vec::new();
    walk(document, select, 0, &mut options);
    options
}

fn option_is_disabled(document: &Document, option: NodeId, select: NodeId) -> bool {
    if has_html_attribute(document, option, "disabled") {
        return true;
    }

    let mut ancestor = document.get(option).and_then(|node| node.parent());

    while let Some(id) = ancestor {
        if id == select {
            break;
        }

        if is_html_element_named(document, id, "optgroup")
            && has_html_attribute(document, id, "disabled")
        {
            return true;
        }

        ancestor = document.get(id).and_then(|node| node.parent());
    }

    false
}

fn clone_node_for_selectedcontent(document: &mut Document, source: NodeId) -> Option<NodeId> {
    let source_node = document.get(source)?.clone();
    let source_kind = source_node.kind().clone();
    let source_children = source_node.children().to_vec();
    let source_template_contents = source_node.template_contents();

    let clone = match source_kind {
        katz_dom::NodeKind::Element(element) => {
            let excluded = match element.namespace {
                katz_dom::ElementNamespace::Html => {
                    matches!(
                        element.tag_name.as_str(),
                        "script" | "frame" | "iframe" | "embed" | "object"
                    )
                }
                katz_dom::ElementNamespace::Svg => element.tag_name == "script",
                katz_dom::ElementNamespace::MathMl => false,
            };

            if excluded {
                return None;
            }

            document.create_element_in_namespace(
                element.namespace,
                element.tag_name,
                element.attributes,
            )
        }
        katz_dom::NodeKind::Text(text) => document.create_text(text),
        katz_dom::NodeKind::Comment(text) => document.create_comment(text),
        katz_dom::NodeKind::ProcessingInstruction { target, data } => {
            document.create_processing_instruction(target, data)
        }
        katz_dom::NodeKind::DocumentType {
            name,
            public_identifier,
            system_identifier,
            force_quirks,
        } => document.create_document_type_with_identifiers(
            name,
            public_identifier,
            system_identifier,
            force_quirks,
        ),
        katz_dom::NodeKind::Document | katz_dom::NodeKind::DocumentFragment => return None,
    };

    for child in source_children {
        if let Some(child_clone) = clone_node_for_selectedcontent(document, child) {
            document
                .append_child(clone, child_clone)
                .expect("Could not append selectedcontent child clone");
        }
    }

    if let Some(source_template) = source_template_contents {
        let target_template = document
            .get(clone)
            .and_then(|node| node.template_contents());

        if let Some(target_template) = target_template {
            let template_children = document
                .get(source_template)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();

            for child in template_children {
                if let Some(child_clone) = clone_node_for_selectedcontent(document, child) {
                    document
                        .append_child(target_template, child_clone)
                        .expect("Could not append template-content clone");
                }
            }
        }
    }

    Some(clone)
}

fn update_selectedcontent_after_parse(document: &mut Document) {
    let mut selects = Vec::new();
    collect_html_descendants_named(document, document.root(), "select", &mut selects);

    for select in selects {
        let first_element_child = document
            .get(select)
            .map(|node| node.children().to_vec())
            .unwrap_or_default()
            .into_iter()
            .find(|child| {
                document
                    .get(*child)
                    .and_then(|node| node.element())
                    .is_some()
            });

        let Some(button) = first_element_child else {
            continue;
        };

        if !is_html_element_named(document, button, "button") {
            continue;
        }

        let mut selectedcontents = Vec::new();
        collect_html_descendants_named(document, button, "selectedcontent", &mut selectedcontents);

        if selectedcontents.is_empty() {
            continue;
        }

        let options = collect_select_options(document, select);
        let multiple = has_html_attribute(document, select, "multiple");

        let selected_option = if multiple {
            None
        } else {
            let explicitly_selected = options
                .iter()
                .rev()
                .copied()
                .find(|option| has_html_attribute(document, *option, "selected"));

            let display_size_is_one = document
                .get(select)
                .and_then(|node| node.element())
                .and_then(|element| {
                    element
                        .attributes
                        .iter()
                        .find(|attribute| attribute.name == "size")
                })
                .and_then(|attribute| attribute.value.parse::<usize>().ok())
                .map(|size| size == 1)
                .unwrap_or(!multiple);

            explicitly_selected.or_else(|| {
                if !display_size_is_one {
                    return None;
                }

                options
                    .iter()
                    .copied()
                    .find(|option| !option_is_disabled(document, *option, select))
            })
        };

        for selectedcontent in selectedcontents {
            let old_children = document
                .get(selectedcontent)
                .map(|node| node.children().to_vec())
                .unwrap_or_default();

            for child in old_children {
                document
                    .remove_child(selectedcontent, child)
                    .expect("Could not clear selectedcontent");
            }

            if multiple {
                for option in &options {
                    if let Some(option_clone) = clone_node_for_selectedcontent(document, *option) {
                        document
                            .append_child(selectedcontent, option_clone)
                            .expect("Could not append cloned option");
                    }
                }
            } else if let Some(option) = selected_option {
                let option_children = document
                    .get(option)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                for child in option_children {
                    if let Some(child_clone) = clone_node_for_selectedcontent(document, child) {
                        document
                            .append_child(selectedcontent, child_clone)
                            .expect("Could not append selected option content");
                    }
                }
            }
        }
    }
}

#[cfg(any(test, feature = "native-fragment-test"))]
fn parse_tokens_with_fragment_context_and_scripting(
    tokens: impl IntoIterator<Item = Token>,
    fragment_context: Option<TokenizerContext<'_>>,
    scripting_enabled: bool,
    parser_input: &ParserInput,
    script_handler: &mut dyn FnMut(&mut Document, katz_dom::NodeId, &ParserInput),
) -> Document {
    let mut parser_checkpoint = |_: &mut Document, _: &ParserInput| {};
    parse_tokens_with_fragment_context_and_scripting_with_checkpoint(
        tokens,
        fragment_context,
        scripting_enabled,
        parser_input,
        script_handler,
        &mut parser_checkpoint,
    )
}

fn parse_tokens_with_fragment_context_and_scripting_with_checkpoint(
    tokens: impl IntoIterator<Item = Token>,
    fragment_context: Option<TokenizerContext<'_>>,
    scripting_enabled: bool,
    parser_input: &ParserInput,
    script_handler: &mut dyn FnMut(&mut Document, katz_dom::NodeId, &ParserInput),
    parser_checkpoint: &mut dyn FnMut(&mut Document, &ParserInput),
) -> Document {
    let mut document = Document::new();
    let root = document.root();

    let (
        mut structure,
        mut open_elements,
        mut in_body,
        mut before_head,
        fragment_context_node,
        fragment_table_node,
    ) = if let Some(context) = fragment_context {
        // Create the parser's document environment directly. Fragment
        // input is tokenized independently; no wrapper markup is parsed.
        let html = document.create_element("html", Vec::new());
        append(&mut document, root, html);

        let html_namespace = katz_dom::ElementNamespace::Html;
        let context_is_html_root =
            context.namespace == html_namespace && context.tag_name == "html";

        let mut context_parent = html;
        let mut fragment_ancestors = Vec::new();
        let mut fragment_table_node = None;

        if context.namespace == html_namespace {
            match context.tag_name {
                "table" => {}

                "tbody" | "thead" | "tfoot" | "tr" | "td" | "th" | "caption" | "colgroup" => {
                    let table = append_fragment_scaffold_element(
                        &mut document,
                        context_parent,
                        html_namespace,
                        "table",
                        Vec::new(),
                    );
                    fragment_table_node = Some(table);
                    context_parent = table;
                    fragment_ancestors.push(table);

                    if matches!(context.tag_name, "tr" | "td" | "th") {
                        let section = append_fragment_scaffold_element(
                            &mut document,
                            context_parent,
                            html_namespace,
                            "tbody",
                            Vec::new(),
                        );
                        context_parent = section;
                        fragment_ancestors.push(section);
                    }

                    if matches!(context.tag_name, "td" | "th") {
                        let row = append_fragment_scaffold_element(
                            &mut document,
                            context_parent,
                            html_namespace,
                            "tr",
                            Vec::new(),
                        );
                        context_parent = row;
                        fragment_ancestors.push(row);
                    }
                }

                "option" | "optgroup" => {
                    let select = append_fragment_scaffold_element(
                        &mut document,
                        context_parent,
                        html_namespace,
                        "select",
                        Vec::new(),
                    );
                    context_parent = select;
                    fragment_ancestors.push(select);
                }

                _ => {}
            }
        }

        // The context and table scaffold are tracked privately by NodeId.
        let context_attributes = Vec::new();

        let context_node = if context_is_html_root {
            // For an html fragment context, the actual temporary HTML
            // root is the context. Do not nest another html element in body.
            html
        } else {
            let context_node = document.create_element_in_namespace(
                context.namespace,
                context.tag_name,
                context_attributes,
            );
            append(&mut document, context_parent, context_node);
            context_node
        };

        if context.namespace == html_namespace && context.tag_name == "table" {
            fragment_table_node = Some(context_node);
        }

        let mut fragment_open_elements = vec![root, html];

        if !context_is_html_root {
            fragment_open_elements.extend(fragment_ancestors);
            fragment_open_elements.push(context_node);
        }

        let (fragment_in_body, fragment_before_head) = if context_is_html_root {
            (false, true)
        } else {
            (true, false)
        };

        (
            Some(ParserStructure {
                html,
                head: None,
                body: None,
                materialize_head_body: context_is_html_root,
                frameset_replaced_body: false,
            }),
            fragment_open_elements,
            fragment_in_body,
            fragment_before_head,
            Some(context_node),
            fragment_table_node,
        )
    } else {
        (None, vec![root], false, true, None, None)
    };

    let mut active_formatting_elements: Vec<Option<NodeId>> = Vec::new();
    let mut form_element_pointer: Option<NodeId> = None;
    let mut frameset_ok = true;
    let mut after_body = false;
    let mut after_after_body = false;
    let mut after_frameset = false;
    let mut after_after_frameset = false;
    let mut after_head = false;
    let mut quirks_mode = true;
    let mut ignore_initial_line_feed = false;
    let mut temporary_head_element: Option<String> = None;
    let mut template_stack: Vec<TemplateFrame> = Vec::new();

    // The fragment parsing algorithm starts in template insertion mode
    // when the context element is an HTML template. The context element
    // itself is not a template start tag parsed from the input, so use the
    // document root as a sentinel that cannot match a template on the stack.
    let fragment_context_is_template = fragment_context_node
        .and_then(|id| document.get(id))
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == "template"
        });

    if fragment_context_is_template {
        template_stack.push(TemplateFrame {
            element: root,
            insertion_mode: TemplateInsertionMode::Template,
            resume_open_elements: open_elements.clone(),
            active_formatting_marker_index: active_formatting_elements.len(),
            resume_in_body: in_body,
            resume_after_body: after_body,
            resume_after_after_body: after_after_body,
            resume_after_head: after_head,
            resume_before_head: before_head,
        });
    }

    // A parser script can replace the active document. Reset every
    // tree-builder mode before the tokenizer consumes the replacement input.
    macro_rules! invoke_parser_script {
        ($script_id:expr) => {{
            let generation_before = parser_input.generation();
            script_handler(&mut document, $script_id, parser_input);

            let document_reopened = parser_input.generation() != generation_before;

            if document_reopened {
                structure = None;
                open_elements = vec![root];
                in_body = false;
                before_head = true;

                active_formatting_elements.clear();
                form_element_pointer = None;
                frameset_ok = true;

                after_body = false;
                after_after_body = false;
                after_frameset = false;
                after_after_frameset = false;
                after_head = false;

                quirks_mode = true;
                ignore_initial_line_feed = false;
                temporary_head_element = None;
                template_stack.clear();
            }

            document_reopened
        }};
    }

    for token in tokens {
        // Process completed asynchronous work between parser tokens.
        parser_checkpoint(&mut document, parser_input);

        let ignore_initial_line_feed_for_token =
            std::mem::replace(&mut ignore_initial_line_feed, false);

        match token {
            Token::Doctype {
                name,
                public_identifier,
                system_identifier,
                force_quirks,
            } => {
                let already_has_doctype = document.get(root).is_some_and(|node| {
                    node.children().iter().any(|child_id| {
                        document.get(*child_id).is_some_and(|child| {
                            matches!(child.kind(), katz_dom::NodeKind::DocumentType { .. })
                        })
                    })
                });

                if structure.is_none() && !already_has_doctype {
                    quirks_mode = doctype_uses_quirks_mode(
                        &name,
                        public_identifier.as_deref(),
                        system_identifier.as_deref(),
                        force_quirks,
                    );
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
                if let Some(parser_structure) = structure {
                    let html = parser_structure.html;

                    if before_head && !in_body {
                        let id = document.create_comment(text);
                        append(&mut document, html, id);

                        if let Some(head) = parser_structure.head {
                            document
                                .move_child_before(html, id, Some(head))
                                .expect("Could not place comment before head");
                        }
                        continue;
                    }

                    if after_head {
                        let id = document.create_comment(text);
                        append(&mut document, html, id);

                        if let Some(body) = parser_structure.body {
                            document
                                .move_child_before(html, id, Some(body))
                                .expect("Could not place comment after head");
                        }
                        continue;
                    }
                }

                let parent = match structure {
                    None if after_frameset => open_elements.get(1).copied().unwrap_or(root),
                    None => root,
                    Some(_) if after_after_frameset || after_after_body => root,
                    Some(parser_structure) if after_body => parser_structure.html,
                    Some(_) => current_insertion_target(&document, &open_elements),
                };

                let id = document.create_comment(text);
                append(&mut document, parent, id);
            }

            Token::ProcessingInstruction { target, data } => {
                if let Some(parser_structure) = structure {
                    let html = parser_structure.html;

                    if before_head && !in_body {
                        let id = document.create_processing_instruction(target, data);
                        append(&mut document, html, id);

                        if let Some(head) = parser_structure.head {
                            document
                                .move_child_before(html, id, Some(head))
                                .expect("Could not place processing instruction before head");
                        }
                        continue;
                    }

                    if after_head {
                        let id = document.create_processing_instruction(target, data);
                        append(&mut document, html, id);

                        if let Some(body) = parser_structure.body {
                            document
                                .move_child_before(html, id, Some(body))
                                .expect("Could not place processing instruction after head");
                        }
                        continue;
                    }
                }

                let parent = match structure {
                    None if after_frameset => open_elements.get(1).copied().unwrap_or(root),
                    None => root,
                    Some(_) if after_after_frameset || after_after_body => root,
                    Some(parser_structure) if after_body => parser_structure.html,
                    Some(_) => current_insertion_target(&document, &open_elements),
                };

                let id = document.create_processing_instruction(target, data);
                append(&mut document, parent, id);
            }

            Token::Cdata(text) => {
                let frameset_text = text.replace('\0', "");
                let text = if current_node_uses_foreign_content_for_character_tokens(
                    &document,
                    &open_elements,
                    fragment_context_node,
                ) {
                    text.replace('\0', "\u{FFFD}")
                } else {
                    text.replace('\0', "")
                };

                if template_stack.is_empty()
                    && !is_text_mode_element(&document, &open_elements, scripting_enabled)
                    && !is_html_whitespace(&frameset_text)
                {
                    frameset_ok = false;
                }

                if !text.is_empty() {
                    insert_text_at_appropriate_place(
                        &mut document,
                        &open_elements,
                        &text,
                        fragment_context_node,
                    );
                }
            }

            Token::Text(text) => {
                let text = if ignore_initial_line_feed_for_token {
                    text.strip_prefix('\n').unwrap_or(&text).to_owned()
                } else {
                    text
                };

                if is_in_head_noscript(&document, &open_elements, scripting_enabled)
                    && !is_html_whitespace(&text)
                {
                    open_elements.pop();
                }
                let frameset_text = text.replace('\0', "");
                let mut text = if structure.is_none() {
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

                let (html, mut head, mut body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                text = if current_node_uses_foreign_content_for_character_tokens(
                    &document,
                    &open_elements,
                    fragment_context_node,
                ) {
                    text.replace('\0', "\u{FFFD}")
                } else {
                    text.replace('\0', "")
                };

                if text.is_empty() {
                    continue;
                }

                if fragment_context_node.is_none()
                    && (after_frameset || after_after_frameset)
                    && !current_element_is(&document, &open_elements, "noframes")
                {
                    if after_frameset || after_after_frameset {
                        let whitespace: String = text
                            .chars()
                            .filter(|character| {
                                matches!(*character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
                            })
                            .collect();

                        if !whitespace.is_empty() {
                            insert_text_at_appropriate_place(
                                &mut document,
                                &open_elements,
                                &whitespace,
                                fragment_context_node,
                            );
                        }
                    }

                    continue;
                }

                if fragment_context_node.is_none()
                    && current_element_is(&document, &open_elements, "frameset")
                {
                    let whitespace: String = text
                        .chars()
                        .filter(|character| {
                            matches!(*character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
                        })
                        .collect();

                    if !whitespace.is_empty() {
                        insert_text_at_appropriate_place(
                            &mut document,
                            &open_elements,
                            &whitespace,
                            fragment_context_node,
                        );
                    }

                    continue;
                }

                // In an HTML fragment with an html context, the initial
                // insertion mode is before head. Whitespace belongs before
                // the implied head; non-whitespace advances through head
                // and is then processed using the body insertion mode.
                if !in_body
                    && before_head
                    && fragment_context_node == Some(html)
                    && open_elements.last() == Some(&html)
                {
                    let leading_whitespace_len = text
                        .char_indices()
                        .find_map(|(index, character)| {
                            (!matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
                                .then_some(index)
                        })
                        .unwrap_or(text.len());

                    if leading_whitespace_len > 0 {
                        document
                            .append_text_child(html, &text[..leading_whitespace_len])
                            .expect("Could not append whitespace before the fragment head");
                    }

                    if leading_whitespace_len == text.len() {
                        continue;
                    }

                    text = text[leading_whitespace_len..].to_owned();
                    head = ensure_fragment_head(&mut document, &mut structure)
                        .expect("HTML fragment head could not be created");
                    open_elements = vec![root, html, head];
                    before_head = false;
                }

                // In the document before-head mode, whitespace character
                // tokens are ignored. They must not become head text.
                if before_head
                    && !in_body
                    && fragment_context_node != Some(html)
                    && open_elements.last() == Some(&head)
                {
                    let remaining = text
                        .trim_start_matches(|character| {
                            matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' ')
                        })
                        .to_owned();

                    if remaining.is_empty() {
                        continue;
                    }

                    text = remaining;
                    before_head = false;
                }

                if template_stack.is_empty()
                    && !is_text_mode_element(&document, &open_elements, scripting_enabled)
                    && !is_html_whitespace(&frameset_text)
                {
                    frameset_ok = false;
                }

                // Non-whitespace text in template column-group mode is ignored.
                if !is_html_whitespace(&text)
                    && template_stack.last().is_some_and(|frame| {
                        frame.insertion_mode == TemplateInsertionMode::ColumnGroup
                    })
                {
                    continue;
                }

                // Non-whitespace text in a colgroup fragment context is
                // ignored. Do not foster-parent it or pop the context.
                if !is_html_whitespace(&text)
                    && has_synthetic_fragment_context(
                        &document,
                        &open_elements,
                        "colgroup",
                        fragment_context_node,
                    )
                {
                    continue;
                }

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
                    let leading_whitespace_len = text
                        .char_indices()
                        .find_map(|(index, character)| {
                            (!matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
                                .then_some(index)
                        })
                        .unwrap_or(text.len());

                    if leading_whitespace_len > 0 {
                        let colgroup = *open_elements
                            .last()
                            .expect("Colgroup should be on the open-elements stack");

                        document
                            .append_text_child(colgroup, &text[..leading_whitespace_len])
                            .expect("Could not insert whitespace in colgroup");
                    }

                    text = text[leading_whitespace_len..].to_owned();

                    if text.is_empty() {
                        continue;
                    }

                    open_elements.pop();
                }

                if after_body || after_after_body {
                    // Keep malformed descendants when the body is still open.
                    // If recovery left the head on top, restore the body stack.
                    if !open_elements.contains(&body) {
                        open_elements = vec![root, html, body];
                    }

                    if !is_html_whitespace(&text) {
                        after_body = false;
                        after_after_body = false;
                    }
                }

                // In the document after-head insertion mode, whitespace
                // belongs between html's head and body elements.
                if fragment_context_node.is_none()
                    && after_head
                    && !in_body
                    && open_elements.last() == Some(&html)
                {
                    let leading_whitespace_len = text
                        .char_indices()
                        .find_map(|(index, character)| {
                            (!matches!(character, '\t' | '\n' | '\u{000C}' | '\r' | ' '))
                                .then_some(index)
                        })
                        .unwrap_or(text.len());

                    if leading_whitespace_len > 0 {
                        document
                            .insert_text_before(html, Some(body), &text[..leading_whitespace_len])
                            .expect("Could not insert after-head whitespace");
                    }

                    text = text[leading_whitespace_len..].to_owned();

                    if text.is_empty() {
                        continue;
                    }

                    after_head = false;
                    in_body = true;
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
                    body = ensure_fragment_body(&mut document, &mut structure)
                        .expect("HTML fragment body could not be created");
                    open_elements = vec![root, html, body];
                    in_body = true;

                    document
                        .append_text_child(body, &text[leading_whitespace_len..])
                        .expect("Invalid body text insertion");
                } else if !text.is_empty() {
                    let whitespace_in_table = current_node_is_table_target(
                        &document,
                        &open_elements,
                        fragment_context_node,
                    ) && is_html_whitespace(&text);

                    if in_body
                        && (!is_text_mode_element(&document, &open_elements, scripting_enabled)
                            || current_element_is(&document, &open_elements, "plaintext"))
                        && !whitespace_in_table
                    {
                        reconstruct_active_formatting_elements(
                            &mut document,
                            &mut open_elements,
                            &mut active_formatting_elements,
                            fragment_context_node,
                        );
                    }

                    insert_text_at_appropriate_place(
                        &mut document,
                        &open_elements,
                        &text,
                        fragment_context_node,
                    );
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
                    fragment_context_node,
                );

                let name = if name == "image" && !current_is_foreign_content {
                    "img".to_string()
                } else {
                    name
                };

                // The self-closing flag is honored for foreign elements,
                // but ignored for ordinary HTML elements.

                let (html, mut head, mut body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                let is_html_fragment_context = fragment_context_node == Some(html)
                    && structure.is_some_and(|state| state.materialize_head_body);

                if is_in_head_noscript(&document, &open_elements, scripting_enabled) {
                    match name.as_str() {
                        "html" => {}
                        "head" | "noscript" => continue,
                        "basefont" | "bgsound" | "link" | "meta" | "noframes" | "style" => {
                            let id = document.create_element(&name, attributes);
                            insert_node_at_appropriate_place(
                                &mut document,
                                &open_elements,
                                id,
                                fragment_context_node,
                            );

                            if !is_void_element(&name) {
                                open_elements.push(id);
                            }

                            continue;
                        }
                        _ => {
                            // Leave the in-head-noscript mode and reprocess
                            // this token using the ordinary head/body rules.
                            open_elements.pop();
                        }
                    }
                }

                if fragment_context_node.is_none() && (after_frameset || after_after_frameset) {
                    match name.as_str() {
                        "html" => {}
                        "noframes" => {
                            in_body = true;
                            before_head = false;
                            after_head = false;
                            open_elements = vec![root, html];
                        }
                        _ => continue,
                    }
                }

                if is_html_fragment_context {
                    if before_head && open_elements.last() == Some(&html) && name != "html" {
                        head = ensure_fragment_head(&mut document, &mut structure)
                            .expect("HTML fragment head could not be created");

                        if name == "head" || is_head_element(&name) {
                            open_elements = vec![root, html, head];
                        } else if name == "frameset" {
                            after_head = true;
                            open_elements = vec![root, html];
                        } else {
                            body = ensure_fragment_body(&mut document, &mut structure)
                                .expect("HTML fragment body could not be created");
                            open_elements = vec![root, html, body];
                            in_body = true;
                            after_head = false;
                        }

                        before_head = false;
                    } else if after_head && is_head_element(&name) && name != "template" {
                        head = ensure_fragment_head(&mut document, &mut structure)
                            .expect("HTML fragment head could not be created");
                        open_elements = vec![root, html, head];
                        in_body = false;
                    } else if after_head
                        && !matches!(name.as_str(), "html" | "head" | "frameset" | "template")
                        && !is_head_element(&name)
                    {
                        body = ensure_fragment_body(&mut document, &mut structure)
                            .expect("HTML fragment body could not be created");
                        open_elements = vec![root, html, body];
                        in_body = true;
                        after_head = false;
                    } else if !in_body
                        && !before_head
                        && open_elements.last() == Some(&head)
                        && name != "head"
                        && name != "frameset"
                        && !is_head_element(&name)
                    {
                        body = ensure_fragment_body(&mut document, &mut structure)
                            .expect("HTML fragment body could not be created");
                        open_elements = vec![root, html, body];
                        in_body = true;
                    }
                }

                if name == "head" || is_head_element(&name) {
                    before_head = false;
                }

                // In the "in column group" insertion mode, only col,
                // html, and template start tags have dedicated handling.
                // All other start tags close the real colgroup and are
                // reprocessed using the table insertion rules. A synthetic
                // fragment context must remain on the stack.
                if !matches!(name.as_str(), "col" | "html" | "template")
                    && last_table_position(&document, &open_elements).is_some()
                    && current_element_is(&document, &open_elements, "colgroup")
                    && !has_synthetic_fragment_context(
                        &document,
                        &open_elements,
                        "colgroup",
                        fragment_context_node,
                    )
                {
                    open_elements.pop();
                }

                // SVG and MathML foreign-content handling.
                let current_is_foreign_content = current_node_uses_foreign_content_for_start_tag(
                    &document,
                    &open_elements,
                    &name,
                    fragment_context_node,
                );

                if current_is_foreign_content {
                    if is_foreign_breakout_start_tag(&name, &attributes) {
                        while current_node_namespace(
                            &document,
                            &open_elements,
                            fragment_context_node,
                        )
                        .is_some_and(|namespace| namespace != katz_dom::ElementNamespace::Html)
                            && !current_node_is_foreign_integration_point(
                                &document,
                                &open_elements,
                                fragment_context_node,
                            )
                            && !current_node_is_synthetic_fragment_context(
                                &document,
                                &open_elements,
                                fragment_context_node,
                            )
                        {
                            open_elements.pop();
                        }
                    } else {
                        let namespace = current_node_namespace(
                            &document,
                            &open_elements,
                            fragment_context_node,
                        )
                        .expect("Foreign-content insertion requires a foreign current node");

                        let adjusted_name = if namespace == katz_dom::ElementNamespace::Svg {
                            adjust_svg_tag_name(&name)
                        } else {
                            name.clone()
                        };

                        let attributes = adjust_foreign_attributes(namespace, attributes);

                        let id = document.create_element_in_namespace(
                            namespace,
                            adjusted_name,
                            attributes,
                        );

                        insert_node_at_appropriate_place(
                            &mut document,
                            &open_elements,
                            id,
                            fragment_context_node,
                        );

                        if !self_closing {
                            open_elements.push(id);
                        }

                        continue;
                    }
                }

                let disables_frameset = matches!(
                    name.as_str(),
                    "applet"
                        | "area"
                        | "body"
                        | "br"
                        | "button"
                        | "dd"
                        | "dt"
                        | "embed"
                        | "hr"
                        | "iframe"
                        | "img"
                        | "keygen"
                        | "li"
                        | "listing"
                        | "marquee"
                        | "object"
                        | "pre"
                        | "select"
                        | "table"
                        | "textarea"
                        | "wbr"
                        | "xmp"
                ) || (name == "input"
                    && !attributes.iter().any(|attribute| {
                        attribute.name == "type" && attribute.value.eq_ignore_ascii_case("hidden")
                    }));

                if template_stack.is_empty() && disables_frameset {
                    frameset_ok = false;
                }

                if template_stack.is_empty()
                    && name == "template"
                    && current_element_is(&document, &open_elements, "p")
                {
                    frameset_ok = false;
                }

                update_template_insertion_mode_for_start_tag(&mut template_stack, &name);

                if handle_template_mode_start_tag(
                    &mut document,
                    &mut open_elements,
                    &mut active_formatting_elements,
                    &mut template_stack,
                    &name,
                    &attributes,
                ) {
                    continue;
                }

                if !template_stack.is_empty() && matches!(name.as_str(), "head" | "body") {
                    continue;
                }

                if (after_body || after_after_body) && name != "html" {
                    after_body = false;
                    after_after_body = false;

                    // Preserve descendants if the body is already on the stack.
                    // Otherwise, recover from an earlier malformed head state.
                    if !open_elements.contains(&body) {
                        open_elements = vec![root, html, body];
                    }
                }

                if name == "frameset" {
                    if current_element_is(&document, &open_elements, "frameset") {
                        let frameset = document.create_element("frameset", attributes);
                        insert_node_at_appropriate_place(
                            &mut document,
                            &open_elements,
                            frameset,
                            fragment_context_node,
                        );
                        open_elements.push(frameset);
                        continue;
                    }

                    let body_node = structure.and_then(|state| state.body);
                    let body_is_empty = body_node.is_none_or(|body_id| {
                        document
                            .get(body_id)
                            .is_some_and(|node| node.children().is_empty())
                    });
                    let body_is_on_stack =
                        body_node.is_some_and(|body_id| open_elements.contains(&body_id));

                    let in_fragment_context = open_elements.iter().any(|id| {
                        is_synthetic_fragment_context_node(&document, *id, fragment_context_node)
                    });

                    let can_replace_body = if !in_body || after_head {
                        body_is_empty
                    } else {
                        frameset_ok && body_is_on_stack
                    };

                    if template_stack.is_empty()
                        && (!in_fragment_context
                            || has_synthetic_fragment_context(
                                &document,
                                &open_elements,
                                "html",
                                fragment_context_node,
                            ))
                        && can_replace_body
                    {
                        if let Some(body_node) = body_node {
                            document
                                .remove_child(html, body_node)
                                .expect("Could not remove the body for frameset");
                        }

                        if let Some(mut state) = structure {
                            state.body = None;
                            state.frameset_replaced_body = true;
                            structure = Some(state);
                        }

                        let frameset = document.create_element("frameset", attributes);
                        append(&mut document, html, frameset);

                        open_elements = vec![root, html, frameset];
                        in_body = true;
                        before_head = false;
                        after_head = false;
                        after_body = false;
                        after_after_body = false;
                        after_frameset = false;
                        after_after_frameset = false;
                    }

                    continue;
                }

                if name == "frame" && !current_element_is(&document, &open_elements, "frameset") {
                    continue;
                }

                // In frameset mode, ordinary body content is ignored.
                if current_element_is(&document, &open_elements, "frameset")
                    && !matches!(name.as_str(), "frame" | "frameset" | "noframes")
                {
                    continue;
                }

                if after_head && name == "template" {
                    insert_template_element(
                        &mut document,
                        head,
                        attributes,
                        &mut open_elements,
                        &mut active_formatting_elements,
                        &mut template_stack,
                        &mut in_body,
                        &mut after_body,
                        &mut after_after_body,
                        &mut after_head,
                        &mut before_head,
                        Some(vec![root, html, head]),
                    );
                    continue;
                }

                if after_head && is_head_element(&name) && is_void_element(&name) {
                    let id = document.create_element(&name, attributes);
                    append(&mut document, head, id);
                    continue;
                }

                // Reopen the head temporarily for non-void head elements
                // encountered after </head>.
                if fragment_context_node.is_none()
                    && after_head
                    && is_head_element(&name)
                    && !is_void_element(&name)
                    && name != "template"
                {
                    after_head = false;
                    in_body = false;
                    open_elements = vec![root, html, head];
                    temporary_head_element = Some(name.clone());
                } else if after_head && name != "head" && !is_head_element(&name) {
                    after_head = false;
                }

                match name.as_str() {
                    "html" => {
                        if template_stack.is_empty() {
                            document
                                .add_missing_attributes(html, &attributes)
                                .expect("Could not merge html attributes");
                        }
                        continue;
                    }

                    "head" if !in_body => {
                        open_elements = vec![root, html, head];
                        continue;
                    }

                    "head" => continue,

                    "body"
                        if fragment_context_node
                            .is_some_and(|context_node| context_node != html)
                            || current_node_is_synthetic_fragment_context(
                                &document,
                                &open_elements,
                                fragment_context_node,
                            ) =>
                    {
                        continue;
                    }

                    "body" => {
                        if template_stack.is_empty() {
                            document
                                .add_missing_attributes(body, &attributes)
                                .expect("Could not merge body attributes");
                        }

                        before_head = false;
                        in_body = true;
                        open_elements = vec![root, html, body];
                        continue;
                    }

                    _ => {}
                }

                if !in_body && open_elements.last() == Some(&head) && is_head_element(&name) {
                    if name == "template" {
                        insert_template_element(
                            &mut document,
                            head,
                            attributes,
                            &mut open_elements,
                            &mut active_formatting_elements,
                            &mut template_stack,
                            &mut in_body,
                            &mut after_body,
                            &mut after_after_body,
                            &mut after_head,
                            &mut before_head,
                            None,
                        );
                    } else {
                        let id = document.create_element(&name, attributes);
                        append(&mut document, head, id);

                        if !is_void_element(&name) {
                            open_elements.push(id);
                        }
                    }
                } else {
                    if !in_body {
                        open_elements = vec![root, html, body];
                        in_body = true;
                        before_head = false;
                    }

                    if name == "template" {
                        let parent = current_insertion_target(&document, &open_elements);

                        insert_template_element(
                            &mut document,
                            parent,
                            attributes,
                            &mut open_elements,
                            &mut active_formatting_elements,
                            &mut template_stack,
                            &mut in_body,
                            &mut after_body,
                            &mut after_after_body,
                            &mut after_head,
                            &mut before_head,
                            None,
                        );
                        continue;
                    }

                    // A synthetic table used to establish a thead/tfoot
                    // fragment context must not count as a real table when
                    // processing HTML tokens at a foreign integration point.
                    let section_context_uses_body_rules = fragment_context_node
                        .and_then(|id| document.get(id))
                        .and_then(|node| node.element())
                        .is_some_and(|element| {
                            matches!(element.tag_name.as_str(), "thead" | "tfoot")
                        })
                        && current_node_is_foreign_integration_point(
                            &document,
                            &open_elements,
                            fragment_context_node,
                        )
                        && last_table_position(&document, &open_elements).is_some_and(|position| {
                            is_synthetic_fragment_table(
                                &document,
                                open_elements[position],
                                fragment_context_node,
                                fragment_table_node,
                            )
                        });

                    // Table-structure tags are ignored in the in-body mode
                    // when no applicable table is open.
                    if (last_table_position(&document, &open_elements).is_none()
                        || section_context_uses_body_rules)
                        && matches!(
                            name.as_str(),
                            "caption"
                                | "col"
                                | "colgroup"
                                | "tbody"
                                | "tfoot"
                                | "thead"
                                | "tr"
                                | "td"
                                | "th"
                        )
                    {
                        continue;
                    }

                    // In table insertion mode, a form is inserted as a
                    // child of the current table target, then kept off the
                    // open-elements stack. This avoids foster-parenting it
                    // before the table.
                    if name == "form"
                        && current_node_is_table_target(
                            &document,
                            &open_elements,
                            fragment_context_node,
                        )
                        && last_table_position(&document, &open_elements).is_some()
                    {
                        if form_element_pointer.is_some() && template_stack.is_empty() {
                            continue;
                        }

                        let parent = current_insertion_target(&document, &open_elements);
                        let form = document.create_element("form", attributes);
                        append(&mut document, parent, form);
                        if template_stack.is_empty() {
                            form_element_pointer = Some(form);
                        }
                        continue;
                    }

                    if handle_table_start_tag(
                        &mut document,
                        &mut open_elements,
                        &mut active_formatting_elements,
                        &name,
                        &attributes,
                        fragment_context_node,
                        fragment_table_node,
                    ) {
                        continue;
                    }

                    if matches!(name.as_str(), "rb" | "rtc" | "rp" | "rt")
                        && has_element_in_scope(&document, &open_elements, "ruby")
                    {
                        let except = if matches!(name.as_str(), "rp" | "rt") {
                            Some("rtc")
                        } else {
                            None
                        };

                        generate_implied_end_tags(&document, &mut open_elements, except);
                    }

                    // The form pointer prevents nested forms in ordinary
                    // body content, but templates permit nested form elements.
                    if name == "form" {
                        if form_element_pointer.is_some() && template_stack.is_empty() {
                            continue;
                        }

                        close_paragraph_if_in_button_scope(&document, &mut open_elements);

                        let form = document.create_element("form", attributes);
                        insert_node_at_appropriate_place(
                            &mut document,
                            &open_elements,
                            form,
                            fragment_context_node,
                        );
                        open_elements.push(form);
                        if template_stack.is_empty() {
                            form_element_pointer = Some(form);
                        }
                        continue;
                    }

                    if name == "li" {
                        close_previous_list_item(&document, &mut open_elements);
                        close_paragraph_if_in_button_scope(&document, &mut open_elements);
                    }

                    if name == "button" && has_element_in_scope(&document, &open_elements, "button")
                    {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        while let Some(id) = open_elements.pop() {
                            if element_tag(&document, id) == Some("button") {
                                break;
                            }
                        }
                    }

                    if matches!(name.as_str(), "dd" | "dt") {
                        close_previous_definition_item(&document, &mut open_elements, &name);
                        close_paragraph_if_in_button_scope(&document, &mut open_elements);
                    }

                    if start_tag_closes_paragraph(&name)
                        && !(name == "table" && quirks_mode && fragment_context_node.is_none())
                    {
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
                        && has_synthetic_fragment_context(
                            &document,
                            &open_elements,
                            "select",
                            fragment_context_node,
                        )
                    {
                        continue;
                    }

                    // In a document parse, input inside a select pops the
                    // select and everything above it before normal insertion.
                    // A synthetic select fragment context was handled above.
                    if name == "input" && has_element_in_scope(&document, &open_elements, "select")
                    {
                        if let Some(position) = open_elements.iter().rposition(|id| {
                            document
                                .get(*id)
                                .and_then(|node| node.element())
                                .is_some_and(|element| {
                                    element.namespace == katz_dom::ElementNamespace::Html
                                        && element.tag_name == "select"
                                })
                        }) {
                            open_elements.truncate(position);
                        }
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

                    // The in-body rules for hr generate implied end tags
                    // when a select is in scope. This closes an open option
                    // and optgroup before inserting hr as a select child.
                    if name == "hr" && has_element_in_scope(&document, &open_elements, "select") {
                        generate_implied_end_tags(&document, &mut open_elements, None);
                    }

                    if name == "nobr" {
                        reconstruct_active_formatting_elements(
                            &mut document,
                            &mut open_elements,
                            &mut active_formatting_elements,
                            fragment_context_node,
                        );

                        if has_element_in_scope(&document, &open_elements, "nobr") {
                            let handled = run_adoption_agency_algorithm(
                                &mut document,
                                &mut open_elements,
                                &mut active_formatting_elements,
                                "nobr",
                            );

                            // If no matching active-formatting entry exists
                            // after the last marker, use generic end-tag
                            // handling to close the in-scope <nobr>.
                            if !handled {
                                handle_generic_end_tag(&document, &mut open_elements, "nobr");
                            }

                            reconstruct_active_formatting_elements(
                                &mut document,
                                &mut open_elements,
                                &mut active_formatting_elements,
                                fragment_context_node,
                            );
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
                            fragment_context_node,
                        );
                    }

                    let id = match name.as_str() {
                        "svg" => document.create_element_in_namespace(
                            katz_dom::ElementNamespace::Svg,
                            &name,
                            adjust_foreign_attributes(katz_dom::ElementNamespace::Svg, attributes),
                        ),
                        "math" => document.create_element_in_namespace(
                            katz_dom::ElementNamespace::MathMl,
                            &name,
                            adjust_foreign_attributes(
                                katz_dom::ElementNamespace::MathMl,
                                attributes,
                            ),
                        ),
                        _ => document.create_element(&name, attributes),
                    };

                    insert_node_at_appropriate_place(
                        &mut document,
                        &open_elements,
                        id,
                        fragment_context_node,
                    );

                    // Formatting elements are tracked separately from the
                    // open-elements stack so they can be reconstructed later.
                    let is_foreign_element = document
                        .get(id)
                        .and_then(|node| node.element())
                        .is_some_and(|element| {
                            element.namespace != katz_dom::ElementNamespace::Html
                        });

                    ignore_initial_line_feed = document
                        .get(id)
                        .and_then(|node| node.element())
                        .is_some_and(|element| {
                            element.namespace == katz_dom::ElementNamespace::Html
                                && matches!(
                                    element.tag_name.as_str(),
                                    "pre" | "listing" | "textarea"
                                )
                        });

                    if !is_void_element(&name) && !(self_closing && is_foreign_element) {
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
                let (html, mut head, mut body) = ensure_document_structure(
                    &mut document,
                    root,
                    &mut structure,
                    &mut open_elements,
                );

                let is_html_fragment_context = fragment_context_node == Some(html)
                    && structure.is_some_and(|state| state.materialize_head_body);

                if is_in_head_noscript(&document, &open_elements, scripting_enabled) {
                    match name.as_str() {
                        "noscript" => {
                            open_elements.pop();
                            continue;
                        }
                        "br" => {
                            // Leave head-noscript and reprocess </br> using the ordinary in-body end-tag rules.
                            open_elements.pop();
                        }
                        _ => continue,
                    }
                }

                if name == "frameset"
                    && current_node_is_synthetic_fragment_context(
                        &document,
                        &open_elements,
                        fragment_context_node,
                    )
                {
                    continue;
                }

                if fragment_context_node.is_none() {
                    if after_frameset {
                        if name == "html" {
                            after_frameset = false;
                            after_after_frameset = true;
                        } else if name == "noframes"
                            && current_element_is(&document, &open_elements, "noframes")
                        {
                            open_elements.pop();
                        }
                        continue;
                    }

                    if after_after_frameset {
                        if name == "noframes"
                            && current_element_is(&document, &open_elements, "noframes")
                        {
                            open_elements.pop();
                        }
                        continue;
                    }

                    if name == "frameset" {
                        if current_element_is(&document, &open_elements, "frameset") {
                            open_elements.pop();

                            if !current_element_is(&document, &open_elements, "frameset") {
                                after_frameset = true;
                            }
                        }
                        continue;
                    }
                }

                if is_html_fragment_context {
                    if before_head {
                        if name == "head" {
                            head = ensure_fragment_head(&mut document, &mut structure)
                                .expect("HTML fragment head could not be created");
                        } else if name != "html" {
                            // End tags other than html/head are ignored in
                            // the before-head insertion mode.
                            continue;
                        }
                    } else if name == "body" {
                        body = ensure_fragment_body(&mut document, &mut structure)
                            .expect("HTML fragment body could not be created");
                    } else if after_head
                        && !matches!(name.as_str(), "head" | "html" | "frameset")
                        && !open_elements
                            .last()
                            .and_then(|id| element_tag(&document, *id))
                            .is_some_and(|tag| tag == name && is_head_element(tag))
                    {
                        body = ensure_fragment_body(&mut document, &mut structure)
                            .expect("HTML fragment body could not be created");
                        open_elements = vec![root, html, body];
                        in_body = true;
                        after_head = false;
                    }
                }

                // End tags in SVG and MathML are matched in foreign content.
                if current_node_namespace(&document, &open_elements, fragment_context_node)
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

                        let is_synthetic_context = is_synthetic_fragment_context_node(
                            &document,
                            open_elements[position],
                            fragment_context_node,
                        );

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
                        while current_node_namespace(
                            &document,
                            &open_elements,
                            fragment_context_node,
                        )
                        .is_some_and(|namespace| namespace != katz_dom::ElementNamespace::Html)
                            && !current_node_is_synthetic_fragment_context(
                                &document,
                                &open_elements,
                                fragment_context_node,
                            )
                        {
                            open_elements.pop();
                        }
                    }
                }

                if handle_template_mode_end_tag(
                    &document,
                    &mut open_elements,
                    &mut active_formatting_elements,
                    &mut template_stack,
                    &name,
                ) {
                    continue;
                }

                if name == "template" {
                    let template_position = open_elements
                        .iter()
                        .rposition(|id| element_tag(&document, *id) == Some("template"));

                    if let Some(position) = template_position {
                        if let Some(frame) = template_stack.pop() {
                            if open_elements[position] == frame.element {
                                active_formatting_elements
                                    .truncate(frame.active_formatting_marker_index);

                                open_elements = frame.resume_open_elements;
                                in_body = frame.resume_in_body;
                                after_body = frame.resume_after_body;
                                after_after_body = frame.resume_after_after_body;
                                after_head = frame.resume_after_head;
                                before_head = frame.resume_before_head;
                            } else {
                                template_stack.push(frame);
                            }
                        }
                    }

                    continue;
                }

                if temporary_head_element.as_deref() == Some(name.as_str()) {
                    let parser_script = if name == "script" && template_stack.is_empty() {
                        open_elements
                            .last()
                            .copied()
                            .filter(|id| is_html_element_named(&document, *id, "script"))
                    } else {
                        None
                    };

                    handle_generic_end_tag(&document, &mut open_elements, &name);

                    if let Some(script_id) = parser_script {
                        // Do not restore the old head stack after document.open().
                        if invoke_parser_script!(script_id) {
                            continue;
                        }
                    }

                    temporary_head_element = None;
                    after_head = true;
                    in_body = false;
                    open_elements = vec![root, html];
                    continue;
                }

                if after_head {
                    match name.as_str() {
                        "body" | "html" | "br" => {
                            after_head = false;
                            in_body = true;
                        }
                        _ => continue,
                    }
                }

                if fragment_context_node.is_some_and(|context_node| context_node != html)
                    && matches!(name.as_str(), "html" | "head" | "body")
                {
                    continue;
                }

                if !template_stack.is_empty() && matches!(name.as_str(), "html" | "head" | "body") {
                    continue;
                }

                // An </html> token is ignored while a table is open.
                // Do not let the generic after-body handling reset the
                // open-elements stack and detach subsequent table content.
                if name == "html" && last_table_position(&document, &open_elements).is_some() {
                    continue;
                }

                let reprocessing_after_body = after_body || after_after_body;

                if after_after_body {
                    if name == "html" {
                        continue;
                    }

                    after_after_body = false;
                } else if after_body {
                    if name == "html" {
                        after_body = false;
                        after_after_body = true;
                        continue;
                    }

                    after_body = false;
                }

                if reprocessing_after_body && !open_elements.contains(&body) {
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
                        fragment_context_node,
                    );

                    let br = document.create_element("br", Vec::new());
                    insert_node_at_appropriate_place(
                        &mut document,
                        &open_elements,
                        br,
                        fragment_context_node,
                    );
                    continue;
                }

                if handle_table_end_tag(
                    &document,
                    &mut open_elements,
                    &mut active_formatting_elements,
                    &name,
                    fragment_context_node,
                    fragment_table_node,
                ) {
                    continue;
                }

                if is_heading_tag(&name) {
                    if has_heading_in_scope(&document, &open_elements) {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        while let Some(id) = open_elements.pop() {
                            let is_heading = document
                                .get(id)
                                .and_then(|node| node.element())
                                .is_some_and(|element| {
                                    element.namespace == katz_dom::ElementNamespace::Html
                                        && is_heading_tag(&element.tag_name)
                                });

                            if is_heading {
                                break;
                            }
                        }
                    }

                    continue;
                }

                if name == "form" {
                    if template_stack.is_empty() {
                        if let Some(form) = form_element_pointer.take() {
                            if let Some(position) = open_elements.iter().rposition(|id| *id == form)
                            {
                                open_elements.remove(position);
                            }
                        }
                    } else if has_element_in_scope(&document, &open_elements, "form") {
                        generate_implied_end_tags(&document, &mut open_elements, None);

                        // In template contents, pop descendants as well as
                        // the form itself. The DOM subtree remains intact.
                        while let Some(popped) = open_elements.pop() {
                            if element_tag(&document, popped) == Some("form") {
                                break;
                            }
                        }
                    }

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
                        after_head = true;

                        in_body = is_html_fragment_context;

                        open_elements = vec![root, html];
                        continue;
                    }

                    "body" => {
                        in_body = true;
                        after_body = true;
                        after_after_body = false;
                        continue;
                    }

                    "html" => {
                        in_body = true;
                        after_body = false;
                        after_after_body = true;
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
                        let paragraph = document.create_element("p", Vec::new());
                        insert_node_at_appropriate_place(
                            &mut document,
                            &open_elements,
                            paragraph,
                            fragment_context_node,
                        );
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
                        | "dialog"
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

                let parser_script = if name == "script" && template_stack.is_empty() {
                    open_elements
                        .last()
                        .copied()
                        .filter(|id| is_html_element_named(&document, *id, "script"))
                } else {
                    None
                };

                handle_generic_end_tag(&document, &mut open_elements, &name);

                if let Some(script_id) = parser_script {
                    invoke_parser_script!(script_id);
                }
            }
        }
    }

    // Give completed asynchronous scripts one final opportunity to run
    // before parser EOF handling.
    parser_checkpoint(&mut document, parser_input);

    // In the text insertion mode, EOF marks an open script as already
    // started and pops it; it does not execute the unfinished script.
    if fragment_context_node.is_none() {
        if let Some(script_id) = open_elements
            .last()
            .copied()
            .filter(|id| is_html_element_named(&document, *id, "script"))
        {
            parser_input.mark_unclosed_script(script_id);
            open_elements.pop();
        }
    }

    if let Some(context_node) = fragment_context_node {
        // The HTML fragment context starts in "before head". If parsing
        // never needed document structure, the implied head and body are
        // created during the EOF transition.
        if structure.is_some_and(|state| state.materialize_head_body) {
            ensure_fragment_head(&mut document, &mut structure);

            if !structure.is_some_and(|state| state.frameset_replaced_body) {
                ensure_fragment_body(&mut document, &mut structure);
            }
        }

        // Template contents are stored in their own DocumentFragment.
        let child_container = document
            .get(context_node)
            .and_then(|node| node.template_contents())
            .unwrap_or(context_node);

        let context_children = document
            .get(child_container)
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        // Foster-parented nodes and nodes inserted after the context has
        // been popped are siblings of the temporary context in the body.
        let parent = document.get(context_node).and_then(|node| node.parent());

        let siblings = parent
            .and_then(|parent| document.get(parent))
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        let mut fragment_nodes = Vec::new();

        let mut append_unique = |candidates: &[NodeId]| {
            for candidate in candidates {
                if !fragment_nodes.contains(candidate) {
                    fragment_nodes.push(*candidate);
                }
            }
        };

        // Table foster parenting can place fragment nodes beside the
        // temporary table ancestor rather than beside the context element.
        let fragment_table = fragment_table_node;

        let mut following_table_siblings = Vec::new();

        if let Some(table) = fragment_table {
            if let Some(table_parent) = document.get(table).and_then(|node| node.parent()) {
                let table_siblings = document
                    .get(table_parent)
                    .map(|node| node.children().to_vec())
                    .unwrap_or_default();

                if let Some(position) = table_siblings.iter().position(|id| *id == table) {
                    append_unique(&table_siblings[..position]);
                    following_table_siblings.extend_from_slice(&table_siblings[position + 1..]);
                }
            }
        }

        let mut found_context = false;

        for sibling in &siblings {
            if *sibling == context_node {
                found_context = true;
                append_unique(&context_children);
            } else {
                append_unique(std::slice::from_ref(sibling));
            }
        }

        if !found_context {
            append_unique(&context_children);
        }

        append_unique(&following_table_siblings);
        drop(append_unique);

        for child in fragment_nodes {
            document
                .move_child_before(root, child, None)
                .expect("Could not extract native fragment child");
        }

        let html = structure
            .expect("Native fragment parsing must have document scaffolding")
            .html;

        document
            .remove_child(root, html)
            .expect("Could not remove native fragment scaffolding");
    } else {
        // Document parsing retains its existing finalization behavior.
        ensure_document_structure(&mut document, root, &mut structure, &mut open_elements);
    }

    update_selectedcontent_after_parse(&mut document);
    document
}

/// Parse HTML fragment contents using an HTML element as the context.
#[cfg(any(test, feature = "native-fragment-test"))]
pub fn parse_fragment_native(
    input: &str,
    namespace: katz_dom::ElementNamespace,
    context_tag: &str,
) -> Document {
    parse_fragment_native_with_scripting(input, namespace, context_tag, true)
}

/// Parse a fragment using the native parser and an explicit scripting setting.
#[cfg(any(test, feature = "native-fragment-test"))]
pub fn parse_fragment_native_with_scripting(
    input: &str,
    namespace: katz_dom::ElementNamespace,
    context_tag: &str,
    scripting_enabled: bool,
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

    let context = TokenizerContext {
        namespace,
        tag_name: &tag,
    };

    let tokens = Tokenizer::new(input, Some(context), scripting_enabled);
    let parser_input = tokens.parser_input();
    let mut ignore_script = |_: &mut Document, _: katz_dom::NodeId, _: &ParserInput| {};
    parse_tokens_with_fragment_context_and_scripting(
        tokens,
        Some(context),
        scripting_enabled,
        &parser_input,
        &mut ignore_script,
    )
}

pub fn parse_fragment(input: &str, context_tag: &str) -> Document {
    parse_fragment_in_namespace(input, katz_dom::ElementNamespace::Html, context_tag)
}

/// Parse fragment contents using HTML context and an explicit scripting setting.
pub fn parse_fragment_with_scripting(
    input: &str,
    context_tag: &str,
    scripting_enabled: bool,
) -> Document {
    parse_fragment_in_namespace_with_scripting(
        input,
        katz_dom::ElementNamespace::Html,
        context_tag,
        scripting_enabled,
    )
}

/// Parse fragment contents using an explicit context namespace.
pub fn parse_fragment_in_namespace(
    input: &str,
    namespace: katz_dom::ElementNamespace,
    context_tag: &str,
) -> Document {
    parse_fragment_in_namespace_with_scripting(input, namespace, context_tag, true)
}

/// Parse fragment contents using an explicit namespace and scripting setting.
pub fn parse_fragment_in_namespace_with_scripting(
    input: &str,
    namespace: katz_dom::ElementNamespace,
    context_tag: &str,
    scripting_enabled: bool,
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
    let mut document = parse_with_scripting(&wrapped, scripting_enabled);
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

    // Template context children live in a separate DocumentFragment.
    // Extract those children rather than returning the synthetic context
    // template or looking at its ordinary child list.
    if namespace == katz_dom::ElementNamespace::Html && tag == "template" {
        let template_contents = document
            .get(context)
            .and_then(|node| node.template_contents());

        let contents_children = template_contents
            .and_then(|fragment| document.get(fragment))
            .map(|node| node.children().to_vec())
            .unwrap_or_default();

        append_unique(&contents_children);
    } else {
        // Normal fragment children remain under the marked context element.
        let context_children = document
            .get(context)
            .map(|node| node.children().to_vec())
            .unwrap_or_default();
        append_unique(&context_children);
    }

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

// When fragment parsing has only the temporary HTML root open, the
// adjusted current node is the fragment context element.
fn adjusted_current_node_id(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> Option<NodeId> {
    let current = *open_elements.last()?;

    if open_elements.len() == 2 && element_tag(document, current) == Some("html") {
        fragment_context_node.or(Some(current))
    } else {
        Some(current)
    }
}

fn current_node_element<'a>(
    document: &'a Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> Option<&'a katz_dom::ElementData> {
    let current = adjusted_current_node_id(document, open_elements, fragment_context_node)?;
    document.get(current).and_then(|node| node.element())
}

fn current_node_namespace(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> Option<katz_dom::ElementNamespace> {
    current_node_element(document, open_elements, fragment_context_node)
        .map(|element| element.namespace)
}

fn is_synthetic_fragment_context_node(
    document: &Document,
    node_id: NodeId,
    fragment_context_node: Option<NodeId>,
) -> bool {
    if let Some(context_node) = fragment_context_node {
        return node_id == context_node;
    }

    // The existing wrapper parser has no native context NodeId. Preserve
    // its collision-avoiding marker-based detection.
    document
        .get(node_id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.attributes.iter().any(|attribute| {
                attribute.name == "data-katz-fragment-context"
                    && attribute.value.starts_with("__katz_fragment_context_")
            })
        })
}

fn current_node_is_synthetic_fragment_context(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> bool {
    adjusted_current_node_id(document, open_elements, fragment_context_node)
        .is_some_and(|id| is_synthetic_fragment_context_node(document, id, fragment_context_node))
}

fn has_synthetic_fragment_context(
    document: &Document,
    open_elements: &[NodeId],
    tag: &str,
    fragment_context_node: Option<NodeId>,
) -> bool {
    open_elements.iter().any(|id| {
        document
            .get(*id)
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.namespace == katz_dom::ElementNamespace::Html
                    && element.tag_name == tag
                    && is_synthetic_fragment_context_node(document, *id, fragment_context_node)
            })
    })
}

fn is_synthetic_fragment_table(
    document: &Document,
    node_id: NodeId,
    fragment_context_node: Option<NodeId>,
    fragment_table_node: Option<NodeId>,
) -> bool {
    if fragment_context_node.is_some() {
        return fragment_table_node == Some(node_id);
    }

    // Preserve legacy marker detection for the wrapper-based parser.
    document
        .get(node_id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            element.attributes.iter().any(|attribute| {
                attribute.name == "data-katz-fragment-table"
                    && attribute.value.starts_with("__katz_fragment_table_")
            })
        })
}

fn is_svg_html_integration_point(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> bool {
    current_node_element(document, open_elements, fragment_context_node).is_some_and(|element| {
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
    fragment_context_node: Option<NodeId>,
) -> bool {
    is_svg_html_integration_point(document, open_elements, fragment_context_node)
        || current_node_element(document, open_elements, fragment_context_node).is_some_and(
            |element| {
                is_mathml_text_integration_point_element(element)
                    || is_mathml_annotation_xml_html_integration_point(element)
            },
        )
}

fn current_node_uses_foreign_content_for_character_tokens(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> bool {
    let Some(element) = current_node_element(document, open_elements, fragment_context_node) else {
        return false;
    };

    element.namespace != katz_dom::ElementNamespace::Html
        && !current_node_is_foreign_integration_point(
            document,
            open_elements,
            fragment_context_node,
        )
}

fn current_node_uses_foreign_content_for_start_tag(
    document: &Document,
    open_elements: &[NodeId],
    name: &str,
    fragment_context_node: Option<NodeId>,
) -> bool {
    let Some(element) = current_node_element(document, open_elements, fragment_context_node) else {
        return false;
    };

    match element.namespace {
        katz_dom::ElementNamespace::Html => false,
        katz_dom::ElementNamespace::Svg => {
            !is_svg_html_integration_point(document, open_elements, fragment_context_node)
        }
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

fn adjust_mathml_attribute_names(
    mut attributes: Vec<katz_dom::Attribute>,
) -> Vec<katz_dom::Attribute> {
    for attribute in &mut attributes {
        if attribute.name == "definitionurl" {
            attribute.name = "definitionURL".to_owned();
        }
    }

    attributes
}

fn adjust_svg_attribute_names(
    mut attributes: Vec<katz_dom::Attribute>,
) -> Vec<katz_dom::Attribute> {
    for attribute in &mut attributes {
        attribute.name = match attribute.name.as_str() {
            "attributename" => "attributeName",
            "attributetype" => "attributeType",
            "basefrequency" => "baseFrequency",
            "baseprofile" => "baseProfile",
            "calcmode" => "calcMode",
            "clippathunits" => "clipPathUnits",
            "diffuseconstant" => "diffuseConstant",
            "edgemode" => "edgeMode",
            "filterunits" => "filterUnits",
            "glyphref" => "glyphRef",
            "gradienttransform" => "gradientTransform",
            "gradientunits" => "gradientUnits",
            "kernelmatrix" => "kernelMatrix",
            "kernelunitlength" => "kernelUnitLength",
            "keypoints" => "keyPoints",
            "keysplines" => "keySplines",
            "keytimes" => "keyTimes",
            "lengthadjust" => "lengthAdjust",
            "limitingconeangle" => "limitingConeAngle",
            "markerheight" => "markerHeight",
            "markerunits" => "markerUnits",
            "markerwidth" => "markerWidth",
            "maskcontentunits" => "maskContentUnits",
            "maskunits" => "maskUnits",
            "numoctaves" => "numOctaves",
            "pathlength" => "pathLength",
            "patterncontentunits" => "patternContentUnits",
            "patterntransform" => "patternTransform",
            "patternunits" => "patternUnits",
            "pointsatx" => "pointsAtX",
            "pointsaty" => "pointsAtY",
            "pointsatz" => "pointsAtZ",
            "preservealpha" => "preserveAlpha",
            "preserveaspectratio" => "preserveAspectRatio",
            "primitiveunits" => "primitiveUnits",
            "refx" => "refX",
            "refy" => "refY",
            "repeatcount" => "repeatCount",
            "repeatdur" => "repeatDur",
            "requiredextensions" => "requiredExtensions",
            "requiredfeatures" => "requiredFeatures",
            "specularconstant" => "specularConstant",
            "specularexponent" => "specularExponent",
            "spreadmethod" => "spreadMethod",
            "startoffset" => "startOffset",
            "stddeviation" => "stdDeviation",
            "stitchtiles" => "stitchTiles",
            "surfacescale" => "surfaceScale",
            "systemlanguage" => "systemLanguage",
            "tablevalues" => "tableValues",
            "targetx" => "targetX",
            "targety" => "targetY",
            "textlength" => "textLength",
            "viewbox" => "viewBox",
            "viewtarget" => "viewTarget",
            "xchannelselector" => "xChannelSelector",
            "ychannelselector" => "yChannelSelector",
            "zoomandpan" => "zoomAndPan",
            _ => continue,
        }
        .to_owned();
    }

    attributes
}

fn adjust_foreign_attribute_names(
    mut attributes: Vec<katz_dom::Attribute>,
) -> Vec<katz_dom::Attribute> {
    for attribute in &mut attributes {
        attribute.name = match attribute.name.as_str() {
            "xlink:actuate" => "xlink actuate",
            "xlink:arcrole" => "xlink arcrole",
            "xlink:href" => "xlink href",
            "xlink:role" => "xlink role",
            "xlink:show" => "xlink show",
            "xlink:title" => "xlink title",
            "xlink:type" => "xlink type",
            "xml:lang" => "xml lang",
            "xml:space" => "xml space",
            "xmlns:xlink" => "xmlns xlink",
            _ => continue,
        }
        .to_owned();
    }

    attributes
}

fn adjust_foreign_attributes(
    namespace: katz_dom::ElementNamespace,
    attributes: Vec<katz_dom::Attribute>,
) -> Vec<katz_dom::Attribute> {
    let attributes = match namespace {
        katz_dom::ElementNamespace::Svg => adjust_svg_attribute_names(attributes),
        katz_dom::ElementNamespace::MathMl => adjust_mathml_attribute_names(attributes),
        katz_dom::ElementNamespace::Html => attributes,
    };

    adjust_foreign_attribute_names(attributes)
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

fn current_node_is_table_target(
    document: &Document,
    open_elements: &[NodeId],
    fragment_context_node: Option<NodeId>,
) -> bool {
    adjusted_current_node_id(document, open_elements, fragment_context_node)
        .and_then(|id| element_tag(document, id))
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

fn template_contents_target(document: &Document, target: NodeId) -> NodeId {
    document
        .get(target)
        .and_then(|node| node.template_contents())
        .unwrap_or(target)
}

fn current_insertion_target(document: &Document, open_elements: &[NodeId]) -> NodeId {
    let current = *open_elements
        .last()
        .expect("The open-elements stack must not be empty");

    template_contents_target(document, current)
}

fn update_template_insertion_mode_for_start_tag(template_stack: &mut [TemplateFrame], name: &str) {
    let Some(frame) = template_stack.last_mut() else {
        return;
    };

    if frame.insertion_mode != TemplateInsertionMode::Template {
        return;
    }

    frame.insertion_mode = match name {
        // These tags are handled using the head rules and do not
        // change the current template insertion mode.
        "base" | "basefont" | "bgsound" | "link" | "meta" | "noframes" | "script" | "style"
        | "template" | "title" => {
            return;
        }
        "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => TemplateInsertionMode::Table,
        "col" => TemplateInsertionMode::ColumnGroup,
        "tr" => TemplateInsertionMode::TableBody,
        "td" | "th" => TemplateInsertionMode::Row,
        _ => TemplateInsertionMode::Body,
    };
}

fn handle_template_mode_start_tag(
    document: &mut Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    template_stack: &mut [TemplateFrame],
    name: &str,
    attributes: &[Attribute],
) -> bool {
    let Some(frame_index) = template_stack.len().checked_sub(1) else {
        return false;
    };

    let stored_mode = template_stack[frame_index].insertion_mode;

    let current_tag = open_elements
        .last()
        .and_then(|id| element_tag(document, *id))
        .map(str::to_owned);
    let current_tag = current_tag.as_deref();

    let mode = match current_tag {
        Some("td" | "th") => TemplateInsertionMode::Cell,
        Some("tr") => TemplateInsertionMode::Row,
        Some("tbody" | "thead" | "tfoot") => TemplateInsertionMode::TableBody,
        Some("colgroup") => TemplateInsertionMode::ColumnGroup,
        _ => stored_mode,
    };

    if name == "template" {
        return false;
    }

    match mode {
        TemplateInsertionMode::ColumnGroup => {
            if name == "col" {
                let parent = current_insertion_target(document, open_elements);
                let column = document.create_element("col", attributes.to_vec());
                append(document, parent, column);
                return true;
            }

            if current_tag == Some("colgroup") {
                open_elements.pop();
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Table;
                return false;
            }

            true
        }

        TemplateInsertionMode::Table => match name {
            "caption" | "colgroup" | "tbody" | "thead" | "tfoot" => {
                let parent = current_insertion_target(document, open_elements);
                let element = document.create_element(name, attributes.to_vec());
                append(document, parent, element);
                open_elements.push(element);

                match name {
                    "caption" => {
                        active_formatting_elements.push(None);
                    }
                    "colgroup" => {
                        template_stack[frame_index].insertion_mode =
                            TemplateInsertionMode::ColumnGroup;
                    }
                    _ => {
                        template_stack[frame_index].insertion_mode =
                            TemplateInsertionMode::TableBody;
                    }
                }

                true
            }
            "col" => {
                let parent = current_insertion_target(document, open_elements);
                let group = document.create_element("colgroup", Vec::new());
                append(document, parent, group);
                open_elements.push(group);

                let column = document.create_element("col", attributes.to_vec());
                append(document, group, column);

                template_stack[frame_index].insertion_mode = TemplateInsertionMode::ColumnGroup;
                true
            }
            "tr" => {
                let parent = current_insertion_target(document, open_elements);
                let section = document.create_element("tbody", Vec::new());
                append(document, parent, section);
                open_elements.push(section);

                let row = document.create_element("tr", attributes.to_vec());
                append(document, section, row);
                open_elements.push(row);

                template_stack[frame_index].insertion_mode = TemplateInsertionMode::TableBody;
                true
            }
            "script" | "style" => false,
            "td" | "th" => {
                let parent = current_insertion_target(document, open_elements);
                let section = document.create_element("tbody", Vec::new());
                append(document, parent, section);
                open_elements.push(section);

                let row = document.create_element("tr", Vec::new());
                append(document, section, row);
                open_elements.push(row);

                let cell = document.create_element(name, attributes.to_vec());
                append(document, row, cell);
                open_elements.push(cell);
                active_formatting_elements.push(None);

                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Row;
                true
            }
            _ => {
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Body;
                false
            }
        },

        TemplateInsertionMode::TableBody => match name {
            "tr" => {
                let parent = current_insertion_target(document, open_elements);
                let row = document.create_element("tr", attributes.to_vec());
                append(document, parent, row);
                open_elements.push(row);
                true
            }
            "td" | "th" => {
                let parent = current_insertion_target(document, open_elements);
                let row = document.create_element("tr", Vec::new());
                append(document, parent, row);
                open_elements.push(row);

                let cell = document.create_element(name, attributes.to_vec());
                append(document, row, cell);
                open_elements.push(cell);
                active_formatting_elements.push(None);
                true
            }
            "tbody" | "thead" | "tfoot" => {
                if matches!(current_tag, Some("tbody" | "thead" | "tfoot")) {
                    open_elements.pop();

                    let parent = current_insertion_target(document, open_elements);
                    let section = document.create_element(name, attributes.to_vec());
                    append(document, parent, section);
                    open_elements.push(section);

                    template_stack[frame_index].insertion_mode = TemplateInsertionMode::TableBody;
                }
                true
            }
            "caption" | "col" | "colgroup" => true,
            _ => {
                if matches!(current_tag, Some("tbody" | "thead" | "tfoot")) {
                    open_elements.pop();
                }

                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Body;
                false
            }
        },

        TemplateInsertionMode::Row => match name {
            "td" | "th" => {
                let parent = current_insertion_target(document, open_elements);
                let cell = document.create_element(name, attributes.to_vec());
                append(document, parent, cell);
                open_elements.push(cell);
                active_formatting_elements.push(None);
                true
            }
            "tr" => {
                if current_tag == Some("tr") {
                    open_elements.pop();
                }

                let parent = current_insertion_target(document, open_elements);
                let row = document.create_element("tr", attributes.to_vec());
                append(document, parent, row);
                open_elements.push(row);
                true
            }
            "caption" | "col" | "colgroup" | "tbody" | "thead" | "tfoot" | "table" => true,
            _ => {
                if current_tag == Some("tr") {
                    open_elements.pop();
                }

                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Body;
                false
            }
        },

        TemplateInsertionMode::Cell => {
            if matches!(name, "td" | "th") {
                if let Some(position) = open_elements
                    .iter()
                    .rposition(|id| matches!(element_tag(document, *id), Some("td" | "th")))
                {
                    open_elements.truncate(position);
                    clear_active_formatting_to_last_marker(active_formatting_elements);
                }

                let parent = current_insertion_target(document, open_elements);
                let cell = document.create_element(name, attributes.to_vec());
                append(document, parent, cell);
                open_elements.push(cell);
                active_formatting_elements.push(None);
                return true;
            }

            matches!(
                name,
                "caption" | "col" | "colgroup" | "tbody" | "thead" | "tfoot" | "tr" | "table"
            )
        }

        TemplateInsertionMode::Template => false,
        TemplateInsertionMode::Body => matches!(
            name,
            "caption"
                | "col"
                | "colgroup"
                | "frame"
                | "tbody"
                | "td"
                | "tfoot"
                | "th"
                | "thead"
                | "tr"
        ),
    }
}

fn handle_template_mode_end_tag(
    document: &Document,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    template_stack: &mut [TemplateFrame],
    name: &str,
) -> bool {
    let Some(frame_index) = template_stack.len().checked_sub(1) else {
        return false;
    };

    let template = template_stack[frame_index].element;
    let stored_mode = template_stack[frame_index].insertion_mode;

    let template_position = open_elements
        .iter()
        .rposition(|id| *id == template)
        .unwrap_or(0);

    let current_tag = open_elements
        .last()
        .and_then(|id| element_tag(document, *id))
        .map(str::to_owned);
    let current_tag = current_tag.as_deref();

    let mode = match current_tag {
        Some("td" | "th") => TemplateInsertionMode::Cell,
        Some("tr") => TemplateInsertionMode::Row,
        Some("tbody" | "thead" | "tfoot") => TemplateInsertionMode::TableBody,
        Some("colgroup") => TemplateInsertionMode::ColumnGroup,
        _ => stored_mode,
    };

    let matching_position = open_elements
        .iter()
        .enumerate()
        .skip(template_position + 1)
        .rfind(|(_, id)| element_tag(document, **id) == Some(name))
        .map(|(position, _)| position);

    match name {
        "td" | "th" if mode == TemplateInsertionMode::Cell => {
            if let Some(position) = matching_position {
                generate_implied_end_tags(document, open_elements, None);
                open_elements.truncate(position);
                clear_active_formatting_to_last_marker(active_formatting_elements);
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Row;
            }
            true
        }
        "tr" if mode == TemplateInsertionMode::Row => {
            if let Some(position) = matching_position {
                open_elements.truncate(position);
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::TableBody;
            }

            true
        }
        "tbody" | "thead" | "tfoot" if mode == TemplateInsertionMode::TableBody => {
            if let Some(position) = matching_position {
                open_elements.truncate(position);
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Table;
            }

            true
        }
        "colgroup" if mode == TemplateInsertionMode::ColumnGroup => {
            if current_tag == Some("colgroup") {
                open_elements.pop();
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Table;
            }

            true
        }
        "caption" => {
            if let Some(position) = matching_position {
                open_elements.truncate(position);
                clear_active_formatting_to_last_marker(active_formatting_elements);
                template_stack[frame_index].insertion_mode = TemplateInsertionMode::Table;
            }

            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_template_element(
    document: &mut Document,
    parent: NodeId,
    attributes: Vec<Attribute>,
    open_elements: &mut Vec<NodeId>,
    active_formatting_elements: &mut Vec<Option<NodeId>>,
    template_stack: &mut Vec<TemplateFrame>,
    in_body: &mut bool,
    after_body: &mut bool,
    after_after_body: &mut bool,
    after_head: &mut bool,
    before_head: &mut bool,
    replacement_open_elements: Option<Vec<NodeId>>,
) {
    let resume_open_elements = open_elements.clone();
    let active_formatting_marker_index = active_formatting_elements.len();
    let resume_in_body = *in_body;
    let resume_after_body = *after_body;
    let resume_after_after_body = *after_after_body;
    let resume_after_head = *after_head;
    let resume_before_head = *before_head;

    let id = document.create_element("template", attributes);
    append(document, parent, id);

    if let Some(replacement) = replacement_open_elements {
        *open_elements = replacement;
    }

    open_elements.push(id);
    active_formatting_elements.push(None);

    template_stack.push(TemplateFrame {
        element: id,
        insertion_mode: TemplateInsertionMode::Template,
        resume_open_elements,
        active_formatting_marker_index,
        resume_in_body,
        resume_after_body,
        resume_after_after_body,
        resume_after_head,
        resume_before_head,
    });

    *in_body = true;
    *after_body = false;
    *after_after_body = false;
    *after_head = false;
    *before_head = false;
}

fn insert_node_at_appropriate_place(
    document: &mut Document,
    open_elements: &[NodeId],
    child: NodeId,
    fragment_context_node: Option<NodeId>,
) {
    if current_node_is_table_target(document, open_elements, fragment_context_node) {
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

    let parent = current_insertion_target(document, open_elements);
    append(document, parent, child);
}

fn insert_node_at_appropriate_place_with_override(
    document: &mut Document,
    open_elements: &[NodeId],
    override_target: NodeId,
    child: NodeId,
) {
    let target_is_table = element_tag(document, override_target)
        .is_some_and(|tag| matches!(tag, "table" | "tbody" | "tfoot" | "thead" | "tr"));

    if target_is_table {
        if let Some((parent, before)) = foster_parent_location(document, open_elements) {
            if let Some(reference) = before {
                document
                    .move_child_before(parent, child, Some(reference))
                    .expect("Could not foster-parent adoption-agency node");
            } else {
                append(document, parent, child);
            }

            return;
        }
    }

    let target = template_contents_target(document, override_target);

    document
        .move_child_before(target, child, None)
        .expect("Could not move adoption-agency node to override target");
}

fn insert_text_at_appropriate_place(
    document: &mut Document,
    open_elements: &[NodeId],
    text: &str,
    fragment_context_node: Option<NodeId>,
) {
    if !is_html_whitespace(text)
        && current_node_is_table_target(document, open_elements, fragment_context_node)
    {
        if let Some((parent, before)) = foster_parent_location(document, open_elements) {
            document
                .insert_text_before(parent, before, text)
                .expect("Could not insert foster-parented table text");

            return;
        }
    }

    let parent = current_insertion_target(document, open_elements);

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
    let last_template_position = open_elements
        .iter()
        .rposition(|id| element_tag(document, *id) == Some("template"));

    open_elements
        .iter()
        .enumerate()
        .rev()
        .find_map(|(position, id)| {
            if last_template_position.is_some_and(|template| position < template) {
                return None;
            }

            (element_tag(document, *id) == Some("table")).then_some(position)
        })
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
    fragment_context_node: Option<NodeId>,
    fragment_table_node: Option<NodeId>,
) -> bool {
    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    let table_is_fragment_wrapper = is_synthetic_fragment_table(
        document,
        open_elements[table_position],
        fragment_context_node,
        fragment_table_node,
    );

    let caption_fragment_context_is_open =
        has_synthetic_fragment_context(document, open_elements, "caption", fragment_context_node);

    if table_is_fragment_wrapper {
        let colgroup_context = has_synthetic_fragment_context(
            document,
            open_elements,
            "colgroup",
            fragment_context_node,
        );
        let tbody_context =
            has_synthetic_fragment_context(document, open_elements, "tbody", fragment_context_node);
        let tr_context =
            has_synthetic_fragment_context(document, open_elements, "tr", fragment_context_node);
        let td_context =
            has_synthetic_fragment_context(document, open_elements, "td", fragment_context_node);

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

    if name == "input"
        && attributes.iter().any(|attribute| {
            attribute.name == "type" && attribute.value.eq_ignore_ascii_case("hidden")
        })
    {
        let parent = current_insertion_target(document, open_elements);
        let input = document.create_element("input", attributes.to_vec());
        append(document, parent, input);
        return true;
    }

    if matches!(name, "script" | "style") {
        let parent = current_insertion_target(document, open_elements);
        let element = document.create_element(name, attributes.to_vec());
        append(document, parent, element);
        open_elements.push(element);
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
            let table_is_fragment_context = is_synthetic_fragment_context_node(
                document,
                open_elements[table_position],
                fragment_context_node,
            );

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
    fragment_context_node: Option<NodeId>,
    fragment_table_node: Option<NodeId>,
) -> bool {
    // The marked caption is a fragment context, not a caption element
    // that an input </caption> token may close.
    if name == "caption"
        && has_synthetic_fragment_context(document, open_elements, "caption", fragment_context_node)
    {
        return true;
    }

    let Some(table_position) = last_table_position(document, open_elements) else {
        return false;
    };

    if name == "table"
        && is_synthetic_fragment_context_node(
            document,
            open_elements[table_position],
            fragment_context_node,
        )
    {
        return true;
    }

    let table_is_fragment_wrapper = is_synthetic_fragment_table(
        document,
        open_elements[table_position],
        fragment_context_node,
        fragment_table_node,
    );

    if table_is_fragment_wrapper {
        let colgroup_context = has_synthetic_fragment_context(
            document,
            open_elements,
            "colgroup",
            fragment_context_node,
        );
        let tbody_context =
            has_synthetic_fragment_context(document, open_elements, "tbody", fragment_context_node);
        let tr_context =
            has_synthetic_fragment_context(document, open_elements, "tr", fragment_context_node);
        let td_context =
            has_synthetic_fragment_context(document, open_elements, "td", fragment_context_node);
        let caption_context = has_synthetic_fragment_context(
            document,
            open_elements,
            "caption",
            fragment_context_node,
        );

        if (caption_context && name == "table")
            || (colgroup_context && matches!(name, "colgroup" | "table"))
            || (tbody_context && matches!(name, "tbody" | "thead" | "tfoot" | "table"))
            || (tr_context && matches!(name, "tbody" | "tfoot" | "thead" | "tr" | "table"))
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
            // In table-body and cell insertion modes, a section end tag
            // without a matching HTML section in table scope is ignored.
            // In particular, do not close an open cell before this check.
            if !has_element_in_table_scope(document, open_elements, name) {
                return true;
            }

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
    fragment_context_node: Option<NodeId>,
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

        insert_node_at_appropriate_place(document, open_elements, new_id, fragment_context_node);
        open_elements.push(new_id);

        position += 1;
    }
}

fn is_text_mode_element(
    document: &Document,
    open_elements: &[NodeId],
    scripting_enabled: bool,
) -> bool {
    let Some(current) = open_elements.last().copied() else {
        return false;
    };

    let Some(element) = document.get(current).and_then(|node| node.element()) else {
        return false;
    };

    if element.namespace != katz_dom::ElementNamespace::Html {
        return false;
    }

    if element.tag_name == "noscript" {
        return scripting_enabled;
    }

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
            | "plaintext"
    )
}

fn is_in_head_noscript(
    document: &Document,
    open_elements: &[NodeId],
    scripting_enabled: bool,
) -> bool {
    !scripting_enabled
        && open_elements.len() >= 2
        && element_tag(document, open_elements[open_elements.len() - 1]) == Some("noscript")
        && element_tag(document, open_elements[open_elements.len() - 2]) == Some("head")
}

fn is_special_element(document: &Document, id: NodeId) -> bool {
    document
        .get(id)
        .and_then(|node| node.element())
        .is_some_and(|element| {
            match element.namespace {
                katz_dom::ElementNamespace::Html => {}
                katz_dom::ElementNamespace::MathMl => {
                    return matches!(
                        element.tag_name.as_str(),
                        "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
                    );
                }
                katz_dom::ElementNamespace::Svg => {
                    return matches!(
                        element.tag_name.as_str(),
                        "foreignObject" | "desc" | "title"
                    );
                }
            }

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
        insert_node_at_appropriate_place_with_override(
            document,
            open_elements,
            common_ancestor,
            last_node,
        );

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
        && !is_head_element(name)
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

fn is_scope_boundary_element(element: &katz_dom::ElementData) -> bool {
    use katz_dom::ElementNamespace;

    match element.namespace {
        ElementNamespace::Html => matches!(
            element.tag_name.as_str(),
            "applet"
                | "caption"
                | "html"
                | "table"
                | "td"
                | "th"
                | "marquee"
                | "object"
                | "template"
                | "select"
        ),
        ElementNamespace::MathMl => matches!(
            element.tag_name.as_str(),
            "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
        ),
        ElementNamespace::Svg => {
            matches!(
                element.tag_name.as_str(),
                "foreignObject" | "desc" | "title"
            )
        }
    }
}

fn is_heading_tag(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn has_heading_in_scope(document: &Document, open_elements: &[NodeId]) -> bool {
    for id in open_elements.iter().rev() {
        let Some(element) = document.get(*id).and_then(|node| node.element()) else {
            continue;
        };

        if element.namespace == katz_dom::ElementNamespace::Html
            && is_heading_tag(&element.tag_name)
        {
            return true;
        }

        if is_scope_boundary_element(element) {
            return false;
        }
    }

    false
}

fn has_element_in_scope(document: &Document, open_elements: &[NodeId], target: &str) -> bool {
    for id in open_elements.iter().rev() {
        let Some(element) = document.get(*id).and_then(|node| node.element()) else {
            continue;
        };

        if element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == target {
            return true;
        }

        if is_scope_boundary_element(element) {
            return false;
        }
    }

    false
}

fn has_element_in_table_scope(document: &Document, open_elements: &[NodeId], target: &str) -> bool {
    for id in open_elements.iter().rev() {
        let Some(element) = document.get(*id).and_then(|node| node.element()) else {
            continue;
        };

        if element.namespace != katz_dom::ElementNamespace::Html {
            continue;
        }

        if element.tag_name == target {
            return true;
        }

        if matches!(element.tag_name.as_str(), "html" | "table" | "template") {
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

fn close_previous_definition_item(
    document: &Document,
    open_elements: &mut Vec<NodeId>,
    _target: &str,
) {
    let mut item_to_close = None;

    for position in (0..open_elements.len()).rev() {
        let Some(element) = document
            .get(open_elements[position])
            .and_then(|node| node.element())
        else {
            continue;
        };

        if element.namespace == katz_dom::ElementNamespace::Html
            && matches!(element.tag_name.as_str(), "dd" | "dt")
        {
            item_to_close = Some(element.tag_name.clone());
            break;
        }

        let is_search =
            element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == "search";

        if (is_special_element(document, open_elements[position]) || is_search)
            && !matches!(
                element.tag_name.as_str(),
                "address" | "div" | "p" | "optgroup"
            )
        {
            return;
        }
    }

    let Some(item_tag) = item_to_close else {
        return;
    };

    generate_implied_end_tags(document, open_elements, Some(&item_tag));

    while let Some(id) = open_elements.pop() {
        let is_definition_item = document
            .get(id)
            .and_then(|node| node.element())
            .is_some_and(|element| {
                element.namespace == katz_dom::ElementNamespace::Html
                    && matches!(element.tag_name.as_str(), "dd" | "dt")
            });

        if is_definition_item {
            break;
        }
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

        if element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == "li" {
            return Some(position);
        }

        if is_scope_boundary_element(element)
            || (element.namespace == katz_dom::ElementNamespace::Html
                && matches!(element.tag_name.as_str(), "ol" | "ul" | "search"))
        {
            return None;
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

        if element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == target {
            return Some(position);
        }

        if is_scope_boundary_element(element)
            || (element.namespace == katz_dom::ElementNamespace::Html
                && element.tag_name == "button")
        {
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

fn doctype_uses_quirks_mode(
    name: &str,
    public_identifier: Option<&str>,
    system_identifier: Option<&str>,
    force_quirks: bool,
) -> bool {
    if force_quirks || !name.eq_ignore_ascii_case("html") {
        return true;
    }

    let public_id = public_identifier.unwrap_or_default().to_ascii_lowercase();

    // Legacy public identifiers that select full quirks mode.
    const QUIRKS_PUBLIC_IDS: &[&str] = &[
        "+//silmaril//dtd html pro v0r11 19970101//",
        "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
        "-//as//dtd html 3.0 aswedit + extensions//",
        "-//ietf//dtd html 2.0 level 1//",
        "-//ietf//dtd html 2.0 level 2//",
        "-//ietf//dtd html 2.0 strict level 1//",
        "-//ietf//dtd html 2.0 strict level 2//",
        "-//ietf//dtd html 2.0 strict//",
        "-//ietf//dtd html 2.0//",
        "-//ietf//dtd html 2.1e//",
        "-//ietf//dtd html 3.0//",
        "-//ietf//dtd html 3.2 final//",
        "-//w3c//dtd html 3 1995-03-24//",
        "-//w3c//dtd html 3.2 draft//",
        "-//w3c//dtd html 3.2 final//",
        "-//w3c//dtd html 3.2//",
        "-//w3c//dtd html 3.2s draft//",
        "-//w3c//dtd html 4.0 frameset//",
        "-//w3c//dtd html 4.0 transitional//",
        "-//w3c//dtd html experimental 19960712//",
        "-//w3c//dtd html experimental 970421//",
        "-//w3c//dtd w3 html//",
        "-//w3o//dtd w3 html 3.0//",
        "-//w3o//dtd w3 html strict 3.0//",
        "-//webtechs//dtd mozilla html 2.0//",
        "-//webtechs//dtd mozilla html//",
        "-/w3c/dtd html 4.0 transitional/en",
        "html",
    ];

    if QUIRKS_PUBLIC_IDS.contains(&public_id.as_str())
        || public_id.starts_with("-//w3c//dtd html 3.2")
    {
        return true;
    }

    // This historical system identifier independently selects quirks mode.
    if system_identifier == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd") {
        return true;
    }

    // HTML 4.01 Transitional and Frameset without a system identifier.
    if system_identifier.is_none()
        && matches!(
            public_id.as_str(),
            "-//w3c//dtd html 4.01 frameset//en" | "-//w3c//dtd html 4.01 transitional//en"
        )
    {
        return true;
    }

    false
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
            | "plaintext"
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

fn ensure_fragment_head(
    document: &mut Document,
    structure: &mut Option<ParserStructure>,
) -> Option<NodeId> {
    let mut state = (*structure)?;

    if !state.materialize_head_body {
        return state.head;
    }

    if let Some(head) = state.head {
        return Some(head);
    }

    let head = document.create_element("head", Vec::new());
    append(document, state.html, head);

    if let Some(body) = state.body {
        document
            .move_child_before(state.html, head, Some(body))
            .expect("Could not place implied head before body");
    }

    state.head = Some(head);
    *structure = Some(state);
    Some(head)
}

fn ensure_fragment_body(
    document: &mut Document,
    structure: &mut Option<ParserStructure>,
) -> Option<NodeId> {
    ensure_fragment_head(document, structure)?;

    let mut state = (*structure)?;

    if !state.materialize_head_body || state.frameset_replaced_body {
        return state.body;
    }

    if let Some(body) = state.body {
        return Some(body);
    }

    let body = document.create_element("body", Vec::new());
    append(document, state.html, body);

    state.body = Some(body);
    *structure = Some(state);
    Some(body)
}

fn ensure_document_structure(
    document: &mut Document,
    root: NodeId,
    structure: &mut Option<ParserStructure>,
    open_elements: &mut Vec<NodeId>,
) -> (NodeId, NodeId, NodeId) {
    if let Some(existing) = *structure {
        return (
            existing.html,
            existing.head_or_html(),
            existing.body_or_html(),
        );
    }

    let html = document.create_element("html", Vec::new());
    append(document, root, html);

    let head = document.create_element("head", Vec::new());
    let body = document.create_element("body", Vec::new());

    append(document, html, head);
    append(document, html, body);

    let result = (html, head, body);

    *structure = Some(ParserStructure {
        html,
        head: Some(head),
        body: Some(body),
        materialize_head_body: true,
        frameset_replaced_body: false,
    });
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
            | "basefont"
            | "bgsound"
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

#[derive(Clone, Copy)]
struct TokenizerContext<'a> {
    namespace: katz_dom::ElementNamespace,
    tag_name: &'a str,
}

type ForeignStackEntry = (String, katz_dom::ElementNamespace, bool, bool);

fn initial_tokenizer_text_mode(
    context: TokenizerContext<'_>,
    scripting_enabled: bool,
) -> Option<(String, TextMode)> {
    if context.namespace != katz_dom::ElementNamespace::Html {
        return None;
    }

    let tag = context.tag_name.to_ascii_lowercase();

    let mode = match tag.as_str() {
        "title" | "textarea" => TextMode::Rcdata,
        "style" | "xmp" | "iframe" | "noembed" | "noframes" => TextMode::RawText,
        "noscript" if scripting_enabled => TextMode::RawText,
        "script" => TextMode::ScriptData,
        "plaintext" => TextMode::PlainText,
        _ => return None,
    };

    // A fragment context is not a start-tag token emitted by the tokenizer.
    // In Script Data state there is therefore no appropriate end tag to match.
    let appropriate_end_tag = if matches!(mode, TextMode::ScriptData) {
        String::new()
    } else {
        tag
    };

    Some((appropriate_end_tag, mode))
}

fn initial_foreign_stack(context: TokenizerContext<'_>) -> Vec<ForeignStackEntry> {
    use katz_dom::ElementNamespace;

    let tag = context.tag_name.to_ascii_lowercase();

    let html_integration_point = context.namespace == ElementNamespace::Svg
        && matches!(tag.as_str(), "foreignobject" | "desc" | "title");

    // annotation-xml needs its encoding attribute to determine whether
    // it is an HTML integration point. The current public fragment API
    // does not supply context attributes, so it remains false here.
    let mathml_text_integration_point = context.namespace == ElementNamespace::MathMl
        && matches!(tag.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext");

    vec![(
        tag,
        context.namespace,
        html_integration_point,
        mathml_text_integration_point,
    )]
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

    // In the comment-end state, the final two hyphens are pending
    // closing delimiters and are not part of the emitted comment data.
    let data_end = if chars.len() >= content_start + 2 && chars[chars.len() - 2..] == ['-', '-'] {
        chars.len() - 2
    } else {
        chars.len()
    };

    (comment_data(data_end), chars.len())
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

// Find the closing delimiter of an end tag while respecting quoted
// attribute values. State values follow the end-tag attribute states.
fn find_end_tag_end(chars: &[char], mut cursor: usize) -> Option<usize> {
    // 0 before attribute name
    // 1 attribute name
    // 2 after attribute name
    // 3 before attribute value
    // 4 double-quoted attribute value
    // 5 single-quoted attribute value
    // 6 unquoted attribute value
    // 7 after quoted attribute value
    // 8 self-closing start tag
    let mut state = 0u8;

    while cursor < chars.len() {
        let character = chars[cursor];

        match state {
            0 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => cursor += 1,
                '/' => {
                    state = 8;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => state = 1,
            },

            1 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => {
                    state = 2;
                    cursor += 1;
                }
                '/' => state = 2,
                '=' => {
                    state = 3;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => cursor += 1,
            },

            2 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => cursor += 1,
                '/' => {
                    state = 8;
                    cursor += 1;
                }
                '=' => {
                    state = 3;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => state = 1,
            },

            3 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => cursor += 1,
                '"' => {
                    state = 4;
                    cursor += 1;
                }
                '\'' => {
                    state = 5;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => state = 6,
            },

            4 => {
                if character == '"' {
                    state = 7;
                }
                cursor += 1;
            }

            5 => {
                if character == '\'' {
                    state = 7;
                }
                cursor += 1;
            }

            6 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => {
                    state = 0;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => cursor += 1,
            },

            7 => match character {
                '\t' | '\n' | '\u{000C}' | '\r' | ' ' => {
                    state = 0;
                    cursor += 1;
                }
                '/' => {
                    state = 8;
                    cursor += 1;
                }
                '>' => return Some(cursor + 1),
                _ => state = 1,
            },

            8 => {
                if character == '>' {
                    return Some(cursor + 1);
                }
                state = 0;
            }

            _ => unreachable!("Invalid end-tag scanner state"),
        }
    }

    // EOF inside an end tag: do not emit an incomplete token.
    None
}

#[cfg(test)]
fn tokenize(input: &str) -> Vec<Token> {
    tokenize_with_context(input, None)
}

#[cfg(test)]
fn tokenize_with_context(input: &str, context: Option<TokenizerContext<'_>>) -> Vec<Token> {
    tokenize_with_context_and_scripting(input, context, true)
}

/// Shared insertion point for parser-provided markup.
///
/// Clones refer to the same input stream. Inserted characters are placed at the
/// tokenizer's current cursor and are consumed before the remaining input.
#[derive(Clone, Debug)]
pub struct ParserInput {
    chars: Rc<RefCell<Vec<char>>>,
    cursor: Rc<Cell<usize>>,
    insertion_offset: Rc<Cell<usize>>,
    generation: Rc<Cell<usize>>,
    write_closed: Rc<Cell<bool>>,
    unclosed_scripts: Rc<RefCell<Vec<katz_dom::NodeId>>>,
}

impl ParserInput {
    /// Insert markup at the tokenizer's current position.
    pub fn insert(&self, input: &str) {
        if self.write_closed.get() || input.is_empty() {
            return;
        }

        let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }

        let inserted: Vec<char> = normalized.chars().collect();
        let inserted_len = inserted.len();

        let mut chars = self.chars.borrow_mut();
        let cursor = self.cursor.get().min(chars.len());
        let offset = self.insertion_offset.get();
        let position = cursor.saturating_add(offset).min(chars.len());

        chars.splice(position..position, inserted);
        self.insertion_offset
            .set(offset.saturating_add(inserted_len));
    }

    /// Start a replacement document stream and discard the old unread input.
    pub fn open(&self) {
        {
            let mut chars = self.chars.borrow_mut();
            let cursor = self.cursor.get().min(chars.len());
            chars.truncate(cursor);
        }

        self.insertion_offset.set(0);
        self.write_closed.set(false);
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// Close writes for the currently executing parser script.
    pub fn close(&self) {
        self.write_closed.set(true);
    }

    /// Return the current parser-input generation.
    pub fn generation(&self) -> usize {
        self.generation.get()
    }

    /// Record a script that reached EOF without a closing script tag.
    pub fn mark_unclosed_script(&self, id: katz_dom::NodeId) {
        let mut scripts = self.unclosed_scripts.borrow_mut();
        if !scripts.contains(&id) {
            scripts.push(id);
        }
    }

    /// Return parser scripts that were unfinished at document EOF.
    pub fn unclosed_script_ids(&self) -> Vec<katz_dom::NodeId> {
        self.unclosed_scripts.borrow().clone()
    }
}

struct Tokenizer {
    input: ParserInput,
    observed_generation: usize,
    text_mode: Option<(String, TextMode)>,
    foreign_stack: Vec<ForeignStackEntry>,
    scripting_enabled: bool,
}

impl Tokenizer {
    fn new(input: &str, context: Option<TokenizerContext<'_>>, scripting_enabled: bool) -> Self {
        let normalized_input = input.replace("\r\n", "\n").replace('\r', "\n");

        Self {
            input: ParserInput {
                chars: Rc::new(RefCell::new(normalized_input.chars().collect())),
                cursor: Rc::new(Cell::new(0)),
                insertion_offset: Rc::new(Cell::new(0)),
                generation: Rc::new(Cell::new(0)),
                write_closed: Rc::new(Cell::new(false)),
                unclosed_scripts: Rc::new(RefCell::new(Vec::new())),
            },
            observed_generation: 0,
            text_mode: context
                .and_then(|context| initial_tokenizer_text_mode(context, scripting_enabled)),
            foreign_stack: context.map(initial_foreign_stack).unwrap_or_default(),
            scripting_enabled,
        }
    }

    fn parser_input(&self) -> ParserInput {
        self.input.clone()
    }

    fn next_token(&mut self) -> Option<Token> {
        use katz_dom::ElementNamespace;

        // document.open() starts a new input generation. Old tokenizer
        // text/foreign-content state must not leak into the replacement source.
        let generation = self.input.generation();
        if generation != self.observed_generation {
            self.observed_generation = generation;
            self.text_mode = None;
            self.foreign_stack.clear();
        }

        // A new token advances parsing beyond the previous insertion point.
        // Writes during the next script callback begin at the new cursor.
        self.input.insertion_offset.set(0);

        let chars_guard = self.input.chars.borrow();
        let chars = chars_guard.as_slice();
        let mut cursor = self.input.cursor.get();
        let mut text_mode = self.text_mode.clone();
        let mut foreign_stack = std::mem::take(&mut self.foreign_stack);
        let scripting_enabled = self.scripting_enabled;

        macro_rules! emit {
            ($token:expr) => {{
                self.input.cursor.set(cursor);
                self.text_mode = text_mode;
                self.foreign_stack = foreign_stack;
                return Some($token);
            }};
        }

        while cursor < chars.len() {
            // Handle text elements until their appropriate closing tag.
            if let Some((tag_name, mode)) = text_mode.clone() {
                if matches!(mode, TextMode::PlainText) {
                    let raw: String = chars[cursor..].iter().collect();
                    cursor = chars.len();
                    emit!(Token::Text(raw.replace('\0', "\u{FFFD}")));
                }

                let appropriate_end_tag = if matches!(mode, TextMode::ScriptData) {
                    find_script_data_end_tag(chars, cursor, &tag_name)
                } else {
                    find_appropriate_end_tag(chars, cursor, &tag_name)
                };

                match appropriate_end_tag {
                    Some(end) if end > cursor => {
                        let raw: String = chars[cursor..end].iter().collect();

                        let text = match mode {
                            TextMode::Rcdata => {
                                decode_entities(&raw, false).replace('\0', "\u{FFFD}")
                            }
                            TextMode::RawText | TextMode::ScriptData | TextMode::PlainText => {
                                raw.replace('\0', "\u{FFFD}")
                            }
                        };

                        cursor = end;
                        text_mode = None;
                        if !text.is_empty() {
                            emit!(Token::Text(text));
                        }
                        continue;
                    }

                    Some(_) => {
                        text_mode = None;
                    }

                    None => {
                        let raw: String = chars[cursor..].iter().collect();

                        let text = match mode {
                            TextMode::Rcdata => {
                                decode_entities(&raw, false).replace('\0', "\u{FFFD}")
                            }
                            TextMode::RawText | TextMode::ScriptData | TextMode::PlainText => {
                                raw.replace('\0', "\u{FFFD}")
                            }
                        };

                        cursor = chars.len();
                        if !text.is_empty() {
                            emit!(Token::Text(text));
                        }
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
                emit!(Token::Text(decode_entities(&text, false)));
            }

            if starts_with(chars, cursor, "<!--") {
                let (text, next) = parse_comment(chars, cursor);
                cursor = next;
                emit!(Token::Comment(text));
            }

            if starts_with_ascii_case(chars, cursor, "<!DOCTYPE") {
                let (token, next) = parse_doctype(chars, cursor + 2);
                cursor = next;
                emit!(token);
            }

            if starts_with(chars, cursor, "<![CDATA[")
                && foreign_stack
                    .last()
                    .is_some_and(|(_, namespace, _, _)| *namespace != ElementNamespace::Html)
            {
                let content_start = cursor + "<![CDATA[".len();
                let mut end = content_start;

                while end + 2 < chars.len() && !starts_with(chars, end, "]]>") {
                    end += 1;
                }

                // If EOF arrives before the CDATA terminator, all remaining
                // characters are still CDATA content.
                let has_terminator = end + 2 < chars.len();
                let content_end = if has_terminator { end } else { chars.len() };

                cursor = if has_terminator { end + 3 } else { chars.len() };

                if content_start < content_end {
                    emit!(Token::Cdata(
                        chars[content_start..content_end].iter().collect(),
                    ));
                }
                continue;
            }

            if starts_with_ascii_case(chars, cursor, "<!") {
                cursor += 2;
                let start = cursor;

                while cursor < chars.len() && chars[cursor] != '>' {
                    cursor += 1;
                }

                let body: String = chars[start..cursor]
                    .iter()
                    .collect::<String>()
                    .replace('\0', "\u{FFFD}");
                if cursor < chars.len() {
                    cursor += 1;
                }

                emit!(Token::Comment(body));
            }

            if starts_with(chars, cursor, "<?") {
                match parse_processing_instruction(chars, cursor) {
                    Some((token, next)) => {
                        cursor = next;
                        emit!(token);
                    }
                    None => {
                        // Incomplete processing instructions at EOF are ignored.
                        cursor = chars.len();
                    }
                }

                continue;
            }

            if starts_with(chars, cursor, "</") {
                let next = cursor + 2;

                // EOF immediately after "</": emit both characters as text.
                if next >= chars.len() {
                    cursor = chars.len();
                    emit!(Token::Text("</".into()));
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

                    cursor = if end < chars.len() { end + 1 } else { end };
                    emit!(Token::Comment(text));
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

                let Some(next_cursor) = find_end_tag_end(chars, end) else {
                    cursor = chars.len();
                    continue;
                };

                if let Some(position) = foreign_stack
                    .iter()
                    .rposition(|(open_name, _, _, _)| open_name == &name)
                {
                    foreign_stack.truncate(position);
                }

                cursor = next_cursor;
                emit!(Token::EndTag(name));
            }

            // A start tag must begin with an ASCII alphabetic character.
            // Otherwise emit '<' as text and reconsume the following character.
            if cursor + 1 >= chars.len() || !chars[cursor + 1].is_ascii_alphabetic() {
                cursor += 1;
                emit!(Token::Text("<".into()));
            }

            if let Some((token, next)) = parse_start_tag(chars, cursor) {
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
                            "noscript" if scripting_enabled => {
                                Some((name.clone(), TextMode::RawText))
                            }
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

                    if !*self_closing
                        && (namespace != ElementNamespace::Html || !is_void_element(name))
                    {
                        foreign_stack.push((
                            adjusted_name,
                            namespace,
                            integration_point,
                            mathml_text_integration_point,
                        ));
                    }
                }

                cursor = next;
                emit!(token);
            } else {
                // The input began a start tag but reached EOF before its
                // closing delimiter. Discard the incomplete tag.
                cursor = chars.len();
            }
        }

        self.input.cursor.set(cursor);
        self.text_mode = text_mode;
        self.foreign_stack = foreign_stack;
        None
    }
}

impl Iterator for Tokenizer {
    type Item = Token;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_token()
    }
}

// Compatibility helper for tests and callers that still need a complete
// token vector. Document and fragment parsing use Tokenizer directly.
#[cfg(test)]
fn tokenize_with_context_and_scripting(
    input: &str,
    context: Option<TokenizerContext<'_>>,
    scripting_enabled: bool,
) -> Vec<Token> {
    Tokenizer::new(input, context, scripting_enabled).collect()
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

fn is_appropriate_end_tag_at(chars: &[char], cursor: usize, tag_name: &str) -> bool {
    if tag_name.is_empty()
        || cursor + 2 + tag_name.len() > chars.len()
        || chars[cursor] != '<'
        || chars[cursor + 1] != '/'
    {
        return false;
    }

    if !chars[cursor + 2..cursor + 2 + tag_name.len()]
        .iter()
        .zip(tag_name.chars())
        .all(|(actual, expected)| actual.eq_ignore_ascii_case(&expected))
    {
        return false;
    }

    let after_name = cursor + 2 + tag_name.len();

    after_name < chars.len()
        && matches!(
            chars[after_name],
            '>' | '/' | '\t' | '\n' | '\u{000C}' | '\r' | ' '
        )
}

fn find_script_data_end_tag(chars: &[char], from: usize, tag_name: &str) -> Option<usize> {
    if tag_name.is_empty() {
        return None;
    }

    // 0 = Script Data, 1 = Escaped, 2 = Double Escaped.
    let mut state = 0u8;
    let mut cursor = from;

    while cursor < chars.len() {
        match state {
            0 => {
                if starts_with(chars, cursor, "<!--") {
                    state = 1;
                    cursor += 4;
                } else if is_appropriate_end_tag_at(chars, cursor, tag_name) {
                    return Some(cursor);
                } else {
                    cursor += 1;
                }
            }

            1 => {
                if starts_with_ascii_case(chars, cursor, "<script") {
                    let after_name = cursor + "<script".len();

                    if after_name == chars.len()
                        || matches!(
                            chars[after_name],
                            '>' | '/' | '\t' | '\n' | '\u{000C}' | '\r' | ' '
                        )
                    {
                        state = 2;
                        cursor = after_name;
                    } else {
                        cursor += 1;
                    }
                } else if is_appropriate_end_tag_at(chars, cursor, tag_name) {
                    return Some(cursor);
                } else if starts_with(chars, cursor, "-->") {
                    state = 0;
                    cursor += 3;
                } else {
                    cursor += 1;
                }
            }

            2 => {
                if starts_with_ascii_case(chars, cursor, "</script") {
                    let after_name = cursor + "</script".len();

                    if after_name == chars.len()
                        || matches!(
                            chars[after_name],
                            '>' | '/' | '\t' | '\n' | '\u{000C}' | '\r' | ' '
                        )
                    {
                        // This closing tag is text in the double-escaped
                        // state. It returns the tokenizer to escaped state.
                        state = 1;
                        cursor = after_name;
                    } else {
                        cursor += 1;
                    }
                } else if starts_with(chars, cursor, "-->") {
                    state = 0;
                    cursor += 3;
                } else {
                    cursor += 1;
                }
            }

            _ => unreachable!("Unknown script tokenizer state"),
        }
    }

    None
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

            if after_name < chars.len()
                && matches!(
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
    let mut terminated = false;

    while cursor < chars.len() {
        while cursor < chars.len() && chars[cursor].is_ascii_whitespace() {
            cursor += 1;
        }

        if cursor >= chars.len() {
            break;
        }

        if chars[cursor] == '>' {
            cursor += 1;
            terminated = true;
            break;
        }

        if chars[cursor] == '/' && cursor + 1 < chars.len() && chars[cursor + 1] == '>' {
            self_closing = true;
            cursor += 2;
            terminated = true;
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

    // EOF before the closing delimiter aborts the entire start tag.
    if !terminated {
        return None;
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
    fn ignores_incomplete_start_tag_at_eof() {
        let document =
            parse(r#"<html><body><img src="" border="0" alt="><div>A</div></body></html>"#);

        let html = first_element(&document, document.root(), "html");
        let body = first_element(&document, html, "body");

        assert!(document.get(body).unwrap().children().is_empty());
    }

    #[test]
    fn less_than_not_followed_by_a_letter_remains_text() {
        let document = parse("<p>2 < 3</p>");
        let paragraph = first_element(&document, document.root(), "p");
        let text = document.get(paragraph).unwrap().children()[0];

        assert_eq!(
            document.get(text).unwrap().kind(),
            &NodeKind::Text("2 < 3".into())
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

#[cfg(test)]
mod adjusted_current_node_tests {
    use super::{adjusted_current_node_id, parse_fragment_native};
    use katz_dom::{Document, ElementNamespace};

    #[test]
    fn uses_fragment_context_when_only_html_root_is_open() {
        let mut document = Document::new();
        let root = document.root();
        let html = document.create_element("html", Vec::new());
        let context = document.create_element_in_namespace(
            ElementNamespace::Svg,
            "foreignObject",
            Vec::new(),
        );

        assert_eq!(
            adjusted_current_node_id(&document, &[root, html], Some(context)),
            Some(context)
        );
    }

    #[test]
    fn uses_top_open_element_when_fragment_descendants_exist() {
        let mut document = Document::new();
        let root = document.root();
        let html = document.create_element("html", Vec::new());
        let context = document.create_element("table", Vec::new());
        let child = document.create_element("tbody", Vec::new());

        assert_eq!(
            adjusted_current_node_id(&document, &[root, html, child], Some(context)),
            Some(child)
        );
    }

    #[test]
    fn document_parsing_without_fragment_context_uses_stack_top() {
        let mut document = Document::new();
        let root = document.root();
        let html = document.create_element("html", Vec::new());

        assert_eq!(
            adjusted_current_node_id(&document, &[root, html], None),
            Some(html)
        );
    }

    fn assert_section_contains_two_spans(input: &str) {
        let document = parse_fragment_native(input, ElementNamespace::Html, "div");

        let root_children = document
            .get(document.root())
            .expect("Fragment document root should exist")
            .children();

        assert_eq!(root_children.len(), 1);

        let section = document
            .get(root_children[0])
            .expect("Section should exist");

        assert_eq!(
            section.element().map(|element| element.tag_name.as_str()),
            Some("section")
        );

        let children = section.children();
        assert_eq!(children.len(), 2);

        for child in children {
            assert_eq!(
                document
                    .get(*child)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.as_str()),
                Some("span")
            );
        }
    }

    #[test]
    fn nested_body_tags_do_not_redirect_fragment_content() {
        assert_section_contains_two_spans(
            "<section><body><span>one</span></body><span>two</span></section>",
        );
    }

    #[test]
    fn nested_head_tags_do_not_redirect_fragment_content() {
        assert_section_contains_two_spans(
            "<section><head><span>one</span></head><span>two</span></section>",
        );
    }

    #[test]
    fn html_fragment_comment_only_creates_head_and_body_at_eof() {
        let document = parse_fragment_native("<!--before-->", ElementNamespace::Html, "html");

        let children = document
            .get(document.root())
            .expect("Fragment root should exist")
            .children();

        assert_eq!(children.len(), 3);

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            katz_dom::NodeKind::Comment(text) if text == "before"
        ));

        assert_eq!(
            document
                .get(children[1])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("head")
        );

        assert_eq!(
            document
                .get(children[2])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("body")
        );
    }

    #[test]
    fn html_fragment_first_body_tag_materializes_head_and_body() {
        let document = parse_fragment_native("<span>value</span>", ElementNamespace::Html, "html");

        let children = document
            .get(document.root())
            .expect("Fragment root should exist")
            .children();

        assert_eq!(children.len(), 2);

        assert_eq!(
            document
                .get(children[0])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("head")
        );

        let body = document.get(children[1]).expect("Body should exist");
        assert_eq!(
            body.element().map(|element| element.tag_name.as_str()),
            Some("body")
        );

        assert_eq!(
            body.children()
                .iter()
                .filter_map(|id| document.get(*id))
                .filter_map(|node| node.element())
                .map(|element| element.tag_name.as_str())
                .collect::<Vec<_>>(),
            vec!["span"]
        );
    }

    #[test]
    fn html_fragment_whitespace_only_materializes_head_and_body_at_eof() {
        let document = parse_fragment_native(" \n\t", ElementNamespace::Html, "html");

        let children = document
            .get(document.root())
            .expect("Fragment root should exist")
            .children();

        assert_eq!(children.len(), 3);
        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == " \n\t"
        ));

        assert_eq!(
            document
                .get(children[1])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("head")
        );
        assert_eq!(
            document
                .get(children[2])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("body")
        );
    }

    #[test]
    fn html_fragment_head_content_stays_in_lazily_created_head() {
        let document = parse_fragment_native(
            "<title>heading</title><meta name=\"test\">",
            ElementNamespace::Html,
            "html",
        );

        let children = document
            .get(document.root())
            .expect("Fragment root should exist")
            .children();

        assert_eq!(children.len(), 2);

        let head = document.get(children[0]).expect("Head should exist");
        let body = document.get(children[1]).expect("Body should exist");

        assert_eq!(
            head.element().map(|element| element.tag_name.as_str()),
            Some("head")
        );
        assert_eq!(
            body.element().map(|element| element.tag_name.as_str()),
            Some("body")
        );

        let head_children = head.children();
        assert_eq!(head_children.len(), 2);

        assert_eq!(
            document
                .get(head_children[0])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("title")
        );
        assert_eq!(
            document
                .get(head_children[1])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("meta")
        );

        let title_children = document
            .get(head_children[0])
            .expect("Title should exist")
            .children();

        assert_eq!(title_children.len(), 1);
        assert!(matches!(
            document.get(title_children[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "heading"
        ));

        assert!(body.children().is_empty());
    }

    #[test]
    fn html_fragment_head_tags_after_head_end_stay_in_head() {
        let document = parse_fragment_native(
            "<head></head><title>late</title><meta name=\"test\"><span>body</span>",
            ElementNamespace::Html,
            "html",
        );

        let children = document
            .get(document.root())
            .expect("Fragment root should exist")
            .children();

        assert_eq!(children.len(), 2);

        let head = document.get(children[0]).expect("Head should exist");
        let body = document.get(children[1]).expect("Body should exist");

        assert_eq!(
            head.element().map(|element| element.tag_name.as_str()),
            Some("head")
        );
        assert_eq!(
            body.element().map(|element| element.tag_name.as_str()),
            Some("body")
        );

        let head_children = head.children();
        assert_eq!(head_children.len(), 2);

        assert_eq!(
            document
                .get(head_children[0])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("title")
        );
        assert_eq!(
            document
                .get(head_children[1])
                .and_then(|node| node.element())
                .map(|element| element.tag_name.as_str()),
            Some("meta")
        );

        let title_children = document
            .get(head_children[0])
            .expect("Title should exist")
            .children();

        assert_eq!(title_children.len(), 1);
        assert!(matches!(
            document.get(title_children[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "late"
        ));

        assert_eq!(
            body.children()
                .iter()
                .filter_map(|id| document.get(*id))
                .filter_map(|node| node.element())
                .map(|element| element.tag_name.as_str())
                .collect::<Vec<_>>(),
            vec!["span"]
        );
    }
}

#[cfg(test)]
mod fragment_tokenizer_context_tests {
    use super::{
        Token, TokenizerContext, initial_foreign_stack, initial_tokenizer_text_mode,
        tokenize_with_context,
    };
    use katz_dom::ElementNamespace;

    #[test]
    fn textarea_context_starts_in_rcdata() {
        let context = TokenizerContext {
            namespace: ElementNamespace::Html,
            tag_name: "textarea",
        };

        let tokens = tokenize_with_context("a&amp;<b></textarea><i>x</i>", Some(context));

        assert!(matches!(
            tokens.first(),
            Some(Token::Text(text)) if text == "a&<b>"
        ));
        assert!(matches!(
            tokens.get(2),
            Some(Token::StartTag { name, .. }) if name == "i"
        ));
    }

    #[test]
    fn script_fragment_context_does_not_match_context_end_tag() {
        let context = TokenizerContext {
            namespace: ElementNamespace::Html,
            tag_name: "script",
        };

        let tokens = tokenize_with_context("<!-- inside </script> -->", Some(context));

        assert_eq!(tokens.len(), 1);
        assert!(matches!(
            tokens.first(),
            Some(Token::Text(text)) if text == "<!-- inside </script> -->"
        ));
    }

    #[test]
    fn style_context_starts_in_raw_text() {
        let context = TokenizerContext {
            namespace: ElementNamespace::Html,
            tag_name: "style",
        };

        let tokens = tokenize_with_context("a&amp;<b></style><i>", Some(context));

        assert!(matches!(
            tokens.first(),
            Some(Token::Text(text)) if text == "a&amp;<b>"
        ));
        assert!(matches!(
            tokens.get(2),
            Some(Token::StartTag { name, .. }) if name == "i"
        ));
    }

    #[test]
    fn plaintext_context_consumes_remaining_markup_as_text() {
        let context = TokenizerContext {
            namespace: ElementNamespace::Html,
            tag_name: "plaintext",
        };

        let tokens = tokenize_with_context("<b>a&amp;</b>", Some(context));

        assert_eq!(tokens.len(), 1);
        assert!(matches!(
            tokens.first(),
            Some(Token::Text(text)) if text == "<b>a&amp;</b>"
        ));
    }

    #[test]
    fn svg_context_seeds_foreign_namespace_and_integration_point() {
        let context = TokenizerContext {
            namespace: ElementNamespace::Svg,
            tag_name: "foreignObject",
        };

        assert_eq!(
            initial_foreign_stack(context),
            vec![(
                "foreignobject".to_owned(),
                ElementNamespace::Svg,
                true,
                false,
            )]
        );

        assert!(initial_tokenizer_text_mode(context, true).is_none());
    }

    #[test]
    fn mathml_context_seeds_text_integration_point() {
        let context = TokenizerContext {
            namespace: ElementNamespace::MathMl,
            tag_name: "mi",
        };

        assert_eq!(
            initial_foreign_stack(context),
            vec![("mi".to_owned(), ElementNamespace::MathMl, false, true,)]
        );

        assert!(initial_tokenizer_text_mode(context, true).is_none());
    }
}

#[cfg(test)]
mod native_fragment_parser_tests {
    use super::parse_fragment_native;
    use katz_dom::ElementNamespace;

    #[test]
    fn native_div_context_returns_only_fragment_children() {
        let document = parse_fragment_native(
            "<p>hello</p><span>world</span>",
            ElementNamespace::Html,
            "div",
        );

        let root = document.root();
        let children = document.get(root).unwrap().children();

        assert_eq!(children.len(), 2);

        let tags = children
            .iter()
            .map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.as_str())
                    .unwrap()
            })
            .collect::<Vec<_>>();

        assert_eq!(tags, vec!["p", "span"]);
    }

    #[test]
    fn native_textarea_context_uses_rcdata_tokenization() {
        let document =
            parse_fragment_native("a&amp;<b>text</b>", ElementNamespace::Html, "textarea");

        let root = document.root();
        let children = document.get(root).unwrap().children();

        assert_eq!(children.len(), 1);

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "a&<b>text</b>"
        ));
    }

    #[test]
    fn native_svg_context_creates_foreign_namespace_children() {
        let document = parse_fragment_native("<circle></circle>", ElementNamespace::Svg, "svg");

        let root = document.root();
        let children = document.get(root).unwrap().children();

        assert_eq!(children.len(), 1);

        let element = document
            .get(children[0])
            .and_then(|node| node.element())
            .unwrap();

        assert_eq!(element.namespace, ElementNamespace::Svg);
        assert_eq!(element.tag_name, "circle");
    }

    #[test]
    fn native_fragment_does_not_confuse_user_attributes_with_scaffolding() {
        let document = parse_fragment_native(
            "<tbody data-katz-fragment-context=\"__katz_fragment_context_native__\"><tr><td>cell</td></tr></tbody>",
            ElementNamespace::Html,
            "table",
        );

        let root = document.root();
        let children = document.get(root).unwrap().children();

        assert_eq!(children.len(), 1);

        let tbody_id = children[0];
        let tbody = document
            .get(tbody_id)
            .and_then(|node| node.element())
            .unwrap();

        assert_eq!(tbody.tag_name, "tbody");
        assert!(tbody.attributes.iter().any(|attribute| {
            attribute.name == "data-katz-fragment-context"
                && attribute.value == "__katz_fragment_context_native__"
        }));

        let tbody_children = document.get(tbody_id).unwrap().children();
        assert_eq!(tbody_children.len(), 1);

        let tr = document
            .get(tbody_children[0])
            .and_then(|node| node.element())
            .unwrap();

        assert_eq!(tr.tag_name, "tr");
    }
}

#[cfg(test)]
mod native_table_fragment_context_tests {
    use super::parse_fragment_native;
    use katz_dom::{Document, ElementNamespace, NodeKind};

    fn root_element_tags(document: &Document) -> Vec<String> {
        document
            .get(document.root())
            .unwrap()
            .children()
            .iter()
            .filter_map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.clone())
            })
            .collect()
    }

    #[test]
    fn native_table_context_creates_missing_section_and_row() {
        let document =
            parse_fragment_native("<tr><td>cell</td></tr>", ElementNamespace::Html, "table");

        assert_eq!(root_element_tags(&document), vec!["tbody"]);

        let section = document.get(document.root()).unwrap().children()[0];
        let row = document.get(section).unwrap().children()[0];
        let cell = document.get(row).unwrap().children()[0];

        assert_eq!(
            document
                .get(cell)
                .and_then(|node| node.element())
                .unwrap()
                .tag_name,
            "td"
        );
    }

    #[test]
    fn native_tbody_context_accepts_rows() {
        let document =
            parse_fragment_native("<tr><td>cell</td></tr>", ElementNamespace::Html, "tbody");

        assert_eq!(root_element_tags(&document), vec!["tr"]);
    }

    #[test]
    fn native_tr_context_accepts_cells() {
        let document = parse_fragment_native("<td>cell</td>", ElementNamespace::Html, "tr");

        assert_eq!(root_element_tags(&document), vec!["td"]);
    }

    #[test]
    fn native_tr_context_ignores_stray_section_end_tags() {
        let document =
            parse_fragment_native("</tbody></tfoot></thead><td>", ElementNamespace::Html, "tr");

        assert_eq!(root_element_tags(&document), vec!["td"]);
    }

    #[test]
    fn native_td_context_keeps_text_inside_the_cell() {
        let document = parse_fragment_native("cell text", ElementNamespace::Html, "td");

        let children = document.get(document.root()).unwrap().children();
        assert_eq!(children.len(), 1);

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            NodeKind::Text(text) if text == "cell text"
        ));
    }

    #[test]
    fn native_table_context_extracts_foster_parented_text() {
        let document = parse_fragment_native(
            "fostered text<tr><td>cell</td></tr>",
            ElementNamespace::Html,
            "table",
        );

        let children = document.get(document.root()).unwrap().children();
        assert_eq!(children.len(), 2);

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            NodeKind::Text(text) if text == "fostered text"
        ));

        assert_eq!(
            document
                .get(children[1])
                .and_then(|node| node.element())
                .unwrap()
                .tag_name,
            "tbody"
        );
    }
}

#[cfg(test)]
mod native_extended_fragment_context_tests {
    use super::parse_fragment_native;
    use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};

    fn element_tags(document: &Document, parent: NodeId) -> Vec<String> {
        document
            .get(parent)
            .unwrap()
            .children()
            .iter()
            .filter_map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.clone())
            })
            .collect()
    }

    fn assert_row_context(context: &str, cell: &str) {
        let document =
            parse_fragment_native("<tr><th>heading</th></tr>", ElementNamespace::Html, context);

        let root = document.root();
        assert_eq!(element_tags(&document, root), vec!["tr"]);

        let row = document.get(root).unwrap().children()[0];
        assert_eq!(element_tags(&document, row), vec![cell]);
    }

    #[test]
    fn native_thead_context_accepts_rows() {
        assert_row_context("thead", "th");
    }

    #[test]
    fn native_tfoot_context_accepts_rows() {
        assert_row_context("tfoot", "th");
    }

    #[test]
    fn native_caption_context_keeps_content_inside_caption() {
        let document =
            parse_fragment_native("<b>caption text</b>", ElementNamespace::Html, "caption");

        let root = document.root();
        assert_eq!(element_tags(&document, root), vec!["b"]);

        let bold = document.get(root).unwrap().children()[0];
        let children = document.get(bold).unwrap().children();

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            NodeKind::Text(text) if text == "caption text"
        ));
    }

    #[test]
    fn native_colgroup_context_ignores_non_whitespace_text() {
        let document = parse_fragment_native("foo<col>", ElementNamespace::Html, "colgroup");

        let children = document.get(document.root()).unwrap().children();
        assert_eq!(children.len(), 1);
        assert_eq!(element_tags(&document, document.root()), vec!["col"]);
    }

    #[test]
    fn native_colgroup_context_accepts_columns() {
        let document =
            parse_fragment_native("<col span=\"2\">", ElementNamespace::Html, "colgroup");

        assert_eq!(element_tags(&document, document.root()), vec!["col"]);
    }

    #[test]
    fn native_select_context_accepts_multiple_options() {
        let document = parse_fragment_native(
            "<option>one</option><option>two</option>",
            ElementNamespace::Html,
            "select",
        );

        assert_eq!(
            element_tags(&document, document.root()),
            vec!["option", "option"]
        );
    }

    #[test]
    fn native_option_context_extracts_option_after_context() {
        let document =
            parse_fragment_native("<option>next</option>", ElementNamespace::Html, "option");

        let root = document.root();
        assert_eq!(element_tags(&document, root), vec!["option"]);

        let option = document.get(root).unwrap().children()[0];
        let children = document.get(option).unwrap().children();

        assert!(matches!(
            document.get(children[0]).unwrap().kind(),
            NodeKind::Text(text) if text == "next"
        ));
    }

    #[test]
    fn native_optgroup_context_accepts_options() {
        let document =
            parse_fragment_native("<option>one</option>", ElementNamespace::Html, "optgroup");

        assert_eq!(element_tags(&document, document.root()), vec!["option"]);
    }
}

#[cfg(test)]
mod native_fragment_regression_tests {
    use super::parse_fragment_native;
    use katz_dom::{Document, ElementNamespace, NodeKind};

    fn root_children(document: &Document) -> Vec<katz_dom::NodeId> {
        document.get(document.root()).unwrap().children().to_vec()
    }

    fn root_element_tags(document: &Document) -> Vec<String> {
        root_children(document)
            .iter()
            .filter_map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.clone())
            })
            .collect()
    }

    #[test]
    fn native_html_context_returns_head_and_body_for_empty_input() {
        let document = parse_fragment_native("", ElementNamespace::Html, "html");

        assert_eq!(root_element_tags(&document), vec!["head", "body"]);
    }

    #[test]
    fn native_html_context_places_initial_text_inside_body() {
        let document = parse_fragment_native(
            "setting html's innerHTML",
            katz_dom::ElementNamespace::Html,
            "html",
        );

        let root = document.root();
        let root_children = document.get(root).unwrap().children();

        let body = root_children
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == "body")
            })
            .expect("The html fragment should contain an implied body");

        let body_children = document.get(body).unwrap().children();
        assert_eq!(body_children.len(), 1);

        assert!(matches!(
            document.get(body_children[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "setting html's innerHTML"
        ));
    }

    #[test]
    fn native_html_context_handles_body_start_tag() {
        let document = parse_fragment_native("<body><span>", ElementNamespace::Html, "html");

        assert_eq!(root_element_tags(&document), vec!["head", "body"]);

        let body = root_children(&document)[1];
        let body_children = document.get(body).unwrap().children();

        assert_eq!(body_children.len(), 1);
        assert_eq!(
            document
                .get(body_children[0])
                .and_then(|node| node.element())
                .unwrap()
                .tag_name,
            "span"
        );
    }

    #[test]
    fn native_html_context_handles_frameset_replacement() {
        let document = parse_fragment_native("<frameset><span>", ElementNamespace::Html, "html");

        assert_eq!(root_element_tags(&document), vec!["head", "frameset"]);
    }

    #[test]
    fn native_html_context_extracts_comment_after_html_end_tag() {
        let document = parse_fragment_native("</html><!--abc-->", ElementNamespace::Html, "html");

        let children = root_children(&document);
        assert_eq!(children.len(), 3);

        assert!(matches!(
            document.get(children[2]).unwrap().kind(),
            NodeKind::Comment(text) if text == "abc"
        ));
    }

    #[test]
    fn native_html_body_context_ignores_tbody_but_keeps_span() {
        let document = parse_fragment_native(
            "<tbody><span>ignored</span>",
            ElementNamespace::Html,
            "body",
        );

        let children = root_children(&document);
        assert_eq!(children.len(), 1);

        let span = document
            .get(children[0])
            .and_then(|node| node.element())
            .unwrap();

        assert_eq!(span.tag_name, "span");
    }
}

#[cfg(test)]
mod null_character_and_cdata_tests {
    use super::{
        Token, TokenizerContext, parse, parse_fragment_native, tokenize, tokenize_with_context,
    };
    use katz_dom::{Document, ElementNamespace, NodeId, NodeKind};

    fn first_root_text(document: &Document) -> String {
        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let first = *root.children().first().expect("Text node should exist");

        match document.get(first).expect("Root child should exist").kind() {
            NodeKind::Text(text) => text.clone(),
            other => panic!("Expected a root text node, got {other:?}"),
        }
    }

    fn collect_text(document: &Document, id: NodeId, output: &mut Vec<String>) {
        let Some(node) = document.get(id) else {
            return;
        };

        if let NodeKind::Text(text) = node.kind() {
            output.push(text.clone());
        }

        for child in node.children() {
            collect_text(document, *child, output);
        }

        if let Some(fragment) = node.element().and_then(|element| element.template_contents) {
            collect_text(document, fragment, output);
        }
    }

    #[test]
    fn text_modes_replace_null_characters() {
        for tag_name in ["title", "textarea", "style", "xmp", "script", "plaintext"] {
            let context = TokenizerContext {
                namespace: ElementNamespace::Html,
                tag_name,
            };
            let tokens = tokenize_with_context("a\0b", Some(context));

            assert!(
                matches!(tokens.first(), Some(Token::Text(text)) if text == "a\u{FFFD}b"),
                "wrong NUL handling for {tag_name}: {tokens:?}"
            );
        }
    }

    #[test]
    fn html_data_context_ignores_null_characters() {
        let document = parse_fragment_native("\0filler\0text", ElementNamespace::Html, "div");

        assert_eq!(first_root_text(&document), "fillertext");
    }

    #[test]
    fn foreign_data_context_replaces_null_characters() {
        let document = parse_fragment_native("\0filler\0text", ElementNamespace::Svg, "path");

        assert_eq!(first_root_text(&document), "\u{FFFD}filler\u{FFFD}text");
    }

    #[test]
    fn svg_and_mathml_character_integration_points_ignore_nulls() {
        let svg_title = parse_fragment_native("\0filler\0text", ElementNamespace::Svg, "title");
        assert_eq!(first_root_text(&svg_title), "fillertext");

        let math_text = parse_fragment_native("\0filler\0text", ElementNamespace::MathMl, "ms");
        assert_eq!(first_root_text(&math_text), "fillertext");
    }

    #[test]
    fn mathml_annotation_xml_character_data_replaces_nulls() {
        let document = parse_fragment_native("\0x", ElementNamespace::MathMl, "annotation-xml");

        assert_eq!(first_root_text(&document), "\u{FFFD}x");
    }

    #[test]
    fn foreign_cdata_is_text_and_input_newlines_are_normalized() {
        let document = parse("<svg><![CDATA[foo\rbar]]></svg>");
        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let mut text_nodes = Vec::new();

        for child in root.children() {
            collect_text(&document, *child, &mut text_nodes);
        }

        assert!(text_nodes.iter().any(|text| text == "foo\nbar"));
    }

    #[test]
    fn foreign_fragment_cdata_replaces_null_characters() {
        let document =
            parse_fragment_native("<![CDATA[\0filler\0text]]>", ElementNamespace::Svg, "path");

        assert_eq!(first_root_text(&document), "\u{FFFD}filler\u{FFFD}text");
    }

    #[test]
    fn bogus_markup_declaration_comments_replace_null_characters() {
        let tokens = tokenize("<!\0>");

        assert!(matches!(
            tokens.first(),
            Some(Token::Comment(text)) if text == "\u{FFFD}"
        ));
    }
}

#[cfg(test)]
mod html_recovery_edge_tests {
    use super::{Token, element_tag, parse, tokenize};
    use katz_dom::{Document, NodeId, NodeKind};

    fn collect_text(document: &Document, id: NodeId, output: &mut Vec<String>) {
        let Some(node) = document.get(id) else {
            return;
        };

        if let NodeKind::Text(text) = node.kind() {
            output.push(text.clone());
        }

        for child in node.children() {
            collect_text(document, *child, output);
        }
    }

    fn document_body(document: &Document) -> NodeId {
        let root = document
            .get(document.root())
            .expect("Document root should exist");

        let html_id = root
            .children()
            .iter()
            .copied()
            .find(|id| element_tag(document, *id) == Some("html"))
            .expect("HTML should exist");

        let html = document.get(html_id).expect("HTML should exist");

        html.children()
            .iter()
            .copied()
            .find(|id| element_tag(document, *id) == Some("body"))
            .expect("Body should exist")
    }

    #[test]
    fn ruby_rp_start_tag_closes_open_paragraph() {
        let document = parse("<!doctype html><ruby><p><rp>");
        let body = document.get(document_body(&document)).unwrap();
        let ruby_id = body.children()[0];
        let ruby = document.get(ruby_id).unwrap();

        let tags = ruby
            .children()
            .iter()
            .filter_map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(tags, vec!["p", "rp"]);

        let paragraph_id = ruby.children()[0];
        assert!(document.get(paragraph_id).unwrap().children().is_empty());
    }

    #[test]
    fn ruby_rt_start_tag_closes_previous_rb_annotation() {
        let document = parse("<!doctype html><ruby>a<rb>b<rt></ruby>");
        let body = document.get(document_body(&document)).unwrap();
        let ruby_id = body.children()[0];
        let ruby = document.get(ruby_id).unwrap();

        let tags = ruby
            .children()
            .iter()
            .filter_map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(tags, vec!["rb", "rt"]);

        let rb_id = ruby
            .children()
            .iter()
            .copied()
            .find(|id| element_tag(&document, *id) == Some("rb"))
            .unwrap();

        let mut text = Vec::new();
        collect_text(&document, rb_id, &mut text);
        assert_eq!(text, vec!["b"]);
    }

    #[test]
    fn ruby_rp_preserves_rtc_container() {
        let document = parse("<!doctype html><ruby><rtc><rt>a<rp>b");
        let body = document.get(document_body(&document)).unwrap();
        let ruby = document.get(body.children()[0]).unwrap();

        let rtc_id = ruby
            .children()
            .iter()
            .copied()
            .find(|id| element_tag(&document, *id) == Some("rtc"))
            .expect("RTC should remain open");

        let rtc = document.get(rtc_id).unwrap();
        let tags = rtc
            .children()
            .iter()
            .filter_map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(tags, vec!["rt", "rp"]);
    }

    #[test]
    fn mathml_definition_url_attribute_name_is_adjusted() {
        let document = parse("<!doctype html><math><mn DefinitionUrl=\"foo\">");

        let body = document.get(document_body(&document)).unwrap();
        let math = document.get(body.children()[0]).unwrap();
        let mn_id = math.children()[0];
        let mn = document.get(mn_id).unwrap();

        assert_eq!(mn.element().unwrap().attributes[0].name, "definitionURL");
    }

    #[test]
    fn self_closing_math_element_does_not_capture_following_html() {
        let document = parse("<!doctype html><math/><foo>");
        let body = document.get(document_body(&document)).unwrap();

        assert_eq!(body.children().len(), 2);

        let math = document.get(body.children()[0]).unwrap();
        let foo = document.get(body.children()[1]).unwrap();

        assert_eq!(
            math.element().unwrap().namespace,
            katz_dom::ElementNamespace::MathMl
        );
        assert_eq!(element_tag(&document, body.children()[1]), Some("foo"));
        assert_eq!(
            foo.element().unwrap().namespace,
            katz_dom::ElementNamespace::Html
        );
    }

    #[test]
    fn unmatched_paragraph_end_tag_after_head_is_ignored() {
        let document = parse("<!doctype html><head></head></p><!--foo-->");
        let body = document.get(document_body(&document)).unwrap();

        assert!(body.children().is_empty());

        let root = document.get(document.root()).unwrap();
        let html_id = root
            .children()
            .iter()
            .copied()
            .find(|id| element_tag(&document, *id) == Some("html"))
            .unwrap();

        let html = document.get(html_id).unwrap();

        assert!(html.children().iter().any(|id| {
            matches!(
                document.get(*id).unwrap().kind(),
                NodeKind::Comment(text) if text == "foo"
            )
        }));
    }

    #[test]
    fn plaintext_start_tag_closes_open_paragraph() {
        let document = parse("<!doctype html><p><plaintext>");
        let body = document.get(document_body(&document)).unwrap();

        let tags = body
            .children()
            .iter()
            .map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(tags, vec![Some("p"), Some("plaintext")]);
        assert!(
            document
                .get(body.children()[0])
                .unwrap()
                .children()
                .is_empty()
        );
    }

    #[test]
    fn pre_listing_and_textarea_preserve_initial_line_feed_for_tree_builder() {
        for input in [
            "<pre>\r\nA</pre>",
            "<listing>\rA</listing>",
            "<textarea>\nA</textarea>",
        ] {
            let tokens = tokenize(input);
            assert!(
                matches!(
                    tokens.iter().find(|token| matches!(token, Token::Text(_))),
                    Some(Token::Text(text)) if text == "\nA"
                ),
                "tokenizer should preserve initial LF for {input:?}: {tokens:?}"
            );
        }
    }

    #[test]
    fn script_double_escaped_end_tag_does_not_close_script() {
        let tokens = tokenize("<script><!--<script></script></script>");

        assert!(
            matches!(
                tokens.iter().find(|token| matches!(token, Token::Text(_))),
                Some(Token::Text(text)) if text == "<!--<script></script>"
            ),
            "double-escaped script content was closed too early: {tokens:?}"
        );

        assert!(matches!(
            tokens.last(),
            Some(Token::EndTag(name)) if name == "script"
        ));
    }

    #[test]
    fn script_double_escape_handles_type_data_attribute() {
        let tokens = tokenize("<script type=\"data\"><!--<script></script></script>");

        assert!(
            matches!(
                tokens.iter().find(|token| matches!(token, Token::Text(_))),
                Some(Token::Text(text)) if text == "<!--<script></script>"
            ),
            "double-escaped script with type=data closed too early: {tokens:?}"
        );

        assert!(matches!(
            tokens.last(),
            Some(Token::EndTag(name)) if name == "script"
        ));
    }

    #[test]
    fn nul_only_foreign_text_does_not_disable_frameset() {
        let document = parse("<svg>\0</svg><frameset></frameset>");
        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let html_id = *root.children().first().expect("HTML should exist");
        let html = document.get(html_id).expect("HTML should exist");

        let child_tags = html
            .children()
            .iter()
            .filter_map(|id| document.get(*id))
            .filter_map(|node| node.element())
            .map(|element| element.tag_name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(child_tags, vec!["head", "frameset"]);
    }

    #[test]
    fn non_null_foreign_text_after_nul_disables_frameset() {
        let document = parse("<svg>\0a</svg><frameset></frameset>");
        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let html_id = *root.children().first().expect("HTML should exist");
        let html = document.get(html_id).expect("HTML should exist");

        let body_id = *html.children().get(1).expect("Body should exist");
        let body = document.get(body_id).expect("Body should exist");

        assert_eq!(
            body.element().map(|element| element.tag_name.as_str()),
            Some("body")
        );

        let svg_id = *body.children().first().expect("SVG should exist");
        let svg = document.get(svg_id).expect("SVG should exist");
        let text_id = *svg.children().first().expect("SVG text should exist");

        assert!(matches!(
            document.get(text_id).unwrap().kind(),
            NodeKind::Text(text) if text == "\u{FFFD}a"
        ));
    }

    #[test]
    fn nul_only_foreign_cdata_does_not_disable_frameset() {
        let document = parse("<svg><![CDATA[\0]]></svg><frameset></frameset>");
        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let html_id = *root.children().first().expect("HTML should exist");
        let html = document.get(html_id).expect("HTML should exist");

        let child_tags = html
            .children()
            .iter()
            .filter_map(|id| document.get(*id))
            .filter_map(|node| node.element())
            .map(|element| element.tag_name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(child_tags, vec!["head", "frameset"]);
    }

    #[test]
    fn dialog_end_tag_closes_nested_paragraph_before_following_text() {
        let document = parse("<!doctype html><dialog><p>foo</dialog>bar");

        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let html_id = *root
            .children()
            .iter()
            .find(|id| element_tag(&document, **id) == Some("html"))
            .expect("HTML should exist");
        let html = document.get(html_id).expect("HTML should exist");
        let body_id = *html
            .children()
            .iter()
            .find(|id| element_tag(&document, **id) == Some("body"))
            .expect("Body should exist");
        let body = document.get(body_id).expect("Body should exist");

        assert_eq!(body.children().len(), 2);

        let dialog_id = body.children()[0];
        assert_eq!(element_tag(&document, dialog_id), Some("dialog"));

        assert!(matches!(
            document.get(body.children()[1]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "bar"
        ));

        let dialog = document.get(dialog_id).expect("Dialog should exist");
        let paragraph_id = *dialog.children().first().expect("Paragraph should exist");
        assert_eq!(element_tag(&document, paragraph_id), Some("p"));

        let paragraph = document.get(paragraph_id).expect("Paragraph should exist");
        assert!(matches!(
            document.get(paragraph.children()[0]).unwrap().kind(),
            katz_dom::NodeKind::Text(text) if text == "foo"
        ));
    }

    #[test]
    fn hidden_input_in_table_stays_in_table_while_other_input_is_foster_parented() {
        let document = parse("<table><form><input type=hidden><input></form><div></div></table>");

        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let html_id = *root.children().first().expect("HTML should exist");
        let html = document.get(html_id).expect("HTML should exist");
        let body_id = *html.children().get(1).expect("Body should exist");
        let body = document.get(body_id).expect("Body should exist");

        let body_tags = body
            .children()
            .iter()
            .map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(body_tags, vec![Some("input"), Some("div"), Some("table")]);

        let table_id = body.children()[2];
        let table = document.get(table_id).expect("Table should exist");

        let table_tags = table
            .children()
            .iter()
            .map(|id| element_tag(&document, *id))
            .collect::<Vec<_>>();

        assert_eq!(table_tags, vec![Some("form"), Some("input")]);

        let hidden_id = table.children()[1];
        let hidden = document.get(hidden_id).expect("Hidden input should exist");
        assert!(hidden.element().is_some_and(|element| {
            element.attributes.iter().any(|attribute| {
                attribute.name == "type" && attribute.value.eq_ignore_ascii_case("hidden")
            })
        }));
    }

    #[test]
    fn mathml_annotation_xml_html_encoding_ignores_null_characters() {
        let document =
            parse("<math><annotation-xml encoding=\"text/html\">\0x</annotation-xml></math>");

        let root = document
            .get(document.root())
            .expect("Document root should exist");
        let mut text_nodes = Vec::new();

        for child in root.children() {
            collect_text(&document, *child, &mut text_nodes);
        }

        assert!(
            text_nodes.iter().any(|text| text == "x"),
            "HTML integration-point text should not retain or replace NUL: {text_nodes:?}"
        );

        assert!(
            text_nodes
                .iter()
                .all(|text| !text.contains('\0') && !text.contains('\u{FFFD}')),
            "Unexpected NUL or replacement character: {text_nodes:?}"
        );
    }
}

#[cfg(test)]
mod foreign_attribute_adjustment_tests {
    use super::*;

    fn names(attributes: &[katz_dom::Attribute]) -> Vec<&str> {
        attributes
            .iter()
            .map(|attribute| attribute.name.as_str())
            .collect()
    }

    #[test]
    fn adjusts_svg_attribute_names() {
        let input = [
            "attributename",
            "attributetype",
            "basefrequency",
            "baseprofile",
            "calcmode",
            "clippathunits",
            "diffuseconstant",
            "edgemode",
            "filterunits",
            "glyphref",
            "gradienttransform",
            "gradientunits",
            "kernelmatrix",
            "kernelunitlength",
            "keypoints",
            "keysplines",
            "keytimes",
            "lengthadjust",
            "limitingconeangle",
            "markerheight",
            "markerunits",
            "markerwidth",
            "maskcontentunits",
            "maskunits",
            "numoctaves",
            "pathlength",
            "patterncontentunits",
            "patterntransform",
            "patternunits",
            "pointsatx",
            "pointsaty",
            "pointsatz",
            "preservealpha",
            "preserveaspectratio",
            "primitiveunits",
            "refx",
            "refy",
            "repeatcount",
            "repeatdur",
            "requiredextensions",
            "requiredfeatures",
            "specularconstant",
            "specularexponent",
            "spreadmethod",
            "startoffset",
            "stddeviation",
            "stitchtiles",
            "surfacescale",
            "systemlanguage",
            "tablevalues",
            "targetx",
            "targety",
            "textlength",
            "viewbox",
            "viewtarget",
            "xchannelselector",
            "ychannelselector",
            "zoomandpan",
        ];

        let expected = [
            "attributeName",
            "attributeType",
            "baseFrequency",
            "baseProfile",
            "calcMode",
            "clipPathUnits",
            "diffuseConstant",
            "edgeMode",
            "filterUnits",
            "glyphRef",
            "gradientTransform",
            "gradientUnits",
            "kernelMatrix",
            "kernelUnitLength",
            "keyPoints",
            "keySplines",
            "keyTimes",
            "lengthAdjust",
            "limitingConeAngle",
            "markerHeight",
            "markerUnits",
            "markerWidth",
            "maskContentUnits",
            "maskUnits",
            "numOctaves",
            "pathLength",
            "patternContentUnits",
            "patternTransform",
            "patternUnits",
            "pointsAtX",
            "pointsAtY",
            "pointsAtZ",
            "preserveAlpha",
            "preserveAspectRatio",
            "primitiveUnits",
            "refX",
            "refY",
            "repeatCount",
            "repeatDur",
            "requiredExtensions",
            "requiredFeatures",
            "specularConstant",
            "specularExponent",
            "spreadMethod",
            "startOffset",
            "stdDeviation",
            "stitchTiles",
            "surfaceScale",
            "systemLanguage",
            "tableValues",
            "targetX",
            "targetY",
            "textLength",
            "viewBox",
            "viewTarget",
            "xChannelSelector",
            "yChannelSelector",
            "zoomAndPan",
        ];

        let attributes = input
            .iter()
            .map(|name| katz_dom::Attribute::new(*name, ""))
            .collect();

        let adjusted = adjust_foreign_attributes(katz_dom::ElementNamespace::Svg, attributes);

        assert_eq!(names(&adjusted), expected);
    }

    #[test]
    fn adjusts_mathml_and_qualified_foreign_attribute_names() {
        let input = [
            "definitionurl",
            "xlink:href",
            "xlink:show",
            "xml:lang",
            "xml:space",
            "xml:base",
            "xmlns:xlink",
            "xmlns",
        ];

        let expected = [
            "definitionURL",
            "xlink href",
            "xlink show",
            "xml lang",
            "xml space",
            "xml:base",
            "xmlns xlink",
            "xmlns",
        ];

        let attributes = input
            .iter()
            .map(|name| katz_dom::Attribute::new(*name, ""))
            .collect();

        let adjusted = adjust_foreign_attributes(katz_dom::ElementNamespace::MathMl, attributes);

        assert_eq!(names(&adjusted), expected);
    }

    #[test]
    fn leaves_unrecognized_foreign_attribute_names_unchanged() {
        let attributes = vec![
            katz_dom::Attribute::new("id", "sample"),
            katz_dom::Attribute::new("data-value", "42"),
            katz_dom::Attribute::new("viewbox-extra", "test"),
        ];

        let adjusted = adjust_foreign_attributes(katz_dom::ElementNamespace::Svg, attributes);

        assert_eq!(names(&adjusted), ["id", "data-value", "viewbox-extra"]);
    }
}

#[cfg(test)]
mod column_group_recovery_tests {
    use super::*;

    fn body_element_children(document: &Document) -> Vec<NodeId> {
        let root = document
            .get(document.root())
            .expect("Document root should exist");

        let html_id = root
            .children()
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == "html")
            })
            .expect("HTML element should exist");

        let html = document.get(html_id).expect("HTML element should exist");

        let body_id = html
            .children()
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == "body")
            })
            .expect("Body element should exist");

        document
            .get(body_id)
            .expect("Body element should exist")
            .children()
            .iter()
            .copied()
            .filter(|id| {
                document
                    .get(*id)
                    .is_some_and(|node| node.element().is_some())
            })
            .collect()
    }

    fn assert_foreign_root_precedes_table(
        input: &str,
        expected_namespace: katz_dom::ElementNamespace,
        expected_tag: &str,
    ) {
        let document = parse(input);
        let children = body_element_children(&document);

        let tags = children
            .iter()
            .map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .expect("Body child should be an element")
                    .tag_name
                    .clone()
            })
            .collect::<Vec<_>>();

        assert_eq!(
            tags,
            vec![
                expected_tag.to_owned(),
                "p".to_owned(),
                "table".to_owned(),
                "p".to_owned(),
            ],
            "Foreign content and foster-parented paragraph should precede the table"
        );

        let foreign = document
            .get(children[0])
            .and_then(|node| node.element())
            .expect("First body child should be foreign content");

        assert_eq!(foreign.namespace, expected_namespace);
        assert_eq!(foreign.tag_name, expected_tag);

        let table = document
            .get(children[2])
            .expect("Third body child should be the table");

        assert_eq!(table.children().len(), 1);

        let colgroup_id = *table
            .children()
            .first()
            .expect("Table should retain its colgroup");

        let colgroup = document
            .get(colgroup_id)
            .and_then(|node| node.element())
            .expect("Table child should be colgroup");

        assert_eq!(colgroup.tag_name, "colgroup");
        assert!(
            document
                .get(colgroup_id)
                .expect("Colgroup should exist")
                .children()
                .is_empty(),
            "Foreign content must not remain inside the colgroup"
        );
    }

    #[test]
    fn svg_start_tag_closes_colgroup_and_is_foster_parented() {
        assert_foreign_root_precedes_table(
            "<!DOCTYPE html><body><table><colgroup><svg><g>foo</g><g>bar</g><p>baz</table><p>quux",
            katz_dom::ElementNamespace::Svg,
            "svg",
        );
    }

    #[test]
    fn mathml_start_tag_closes_colgroup_and_is_foster_parented() {
        assert_foreign_root_precedes_table(
            "<!DOCTYPE html><body><table><colgroup><math><mi>foo</mi><mi>bar</mi><p>baz</table><p>quux",
            katz_dom::ElementNamespace::MathMl,
            "math",
        );
    }
}

#[cfg(test)]
mod select_recovery_tests {
    use super::*;

    fn child_element_tags(document: &Document, parent: NodeId) -> Vec<String> {
        document
            .get(parent)
            .expect("Parent should exist")
            .children()
            .iter()
            .filter_map(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .map(|element| element.tag_name.clone())
            })
            .collect()
    }

    fn body_id(document: &Document) -> NodeId {
        let root = document
            .get(document.root())
            .expect("Document root should exist");

        let html_id = root
            .children()
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == "html")
            })
            .expect("HTML element should exist");

        document
            .get(html_id)
            .expect("HTML element should exist")
            .children()
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .and_then(|node| node.element())
                    .is_some_and(|element| element.tag_name == "body")
            })
            .expect("Body element should exist")
    }

    fn first_element_child(document: &Document, parent: NodeId) -> NodeId {
        document
            .get(parent)
            .expect("Parent should exist")
            .children()
            .iter()
            .copied()
            .find(|id| {
                document
                    .get(*id)
                    .is_some_and(|node| node.element().is_some())
            })
            .expect("Element child should exist")
    }

    #[test]
    fn hr_closes_option_and_becomes_select_sibling() {
        let document = parse("<select><option>one<hr>");
        let body = body_id(&document);
        let select = first_element_child(&document, body);

        assert_eq!(child_element_tags(&document, body), ["select"]);
        assert_eq!(child_element_tags(&document, select), ["option", "hr"]);
    }

    #[test]
    fn hr_closes_option_and_optgroup_before_insertion() {
        let document = parse("<select><optgroup><option>one<hr>");
        let body = body_id(&document);
        let select = first_element_child(&document, body);
        let optgroup = first_element_child(&document, select);

        assert_eq!(child_element_tags(&document, select), ["optgroup", "hr"]);
        assert_eq!(child_element_tags(&document, optgroup), ["option"]);
    }

    #[test]
    fn input_pops_document_select_before_insertion() {
        let document = parse("<select><input>");
        let body = body_id(&document);

        assert_eq!(child_element_tags(&document, body), ["select", "input"]);
    }
}

#[cfg(test)]
mod table_end_tag_scope_tests {
    use super::*;

    fn find_html_element(document: &Document, parent: NodeId, target: &str) -> Option<NodeId> {
        let node = document.get(parent)?;

        if node.element().is_some_and(|element| {
            element.namespace == katz_dom::ElementNamespace::Html && element.tag_name == target
        }) {
            return Some(parent);
        }

        for child in node.children() {
            if let Some(found) = find_html_element(document, *child, target) {
                return Some(found);
            }
        }

        None
    }

    fn assert_cell_remains_open_with_text(input: &str) {
        let document = parse(input);

        let cell_id = find_html_element(&document, document.root(), "td")
            .expect("The table cell should remain in the document");

        let cell = document.get(cell_id).expect("Cell should exist");

        assert_eq!(
            cell.children().len(),
            1,
            "The following text must remain inside the cell: {input}"
        );

        let child = document
            .get(cell.children()[0])
            .expect("Cell text child should exist");

        assert!(
            child.element().is_none(),
            "The cell child should be text, not an element: {input}"
        );
    }

    #[test]
    fn unmatched_thead_end_tag_does_not_close_cell() {
        assert_cell_remains_open_with_text("<table><td></thead>A");
    }

    #[test]
    fn unmatched_tfoot_end_tag_does_not_close_cell() {
        assert_cell_remains_open_with_text("<table><td></tfoot>A");
    }

    #[test]
    fn unmatched_tbody_end_tag_does_not_close_cell() {
        assert_cell_remains_open_with_text("<table><thead><td></tbody>A");
    }
}

#[cfg(test)]
mod svg_cdata_eof_tests {
    use super::{Token, tokenize};

    #[test]
    fn unterminated_foreign_cdata_emits_every_character_through_eof() {
        let cases = [
            ("<svg><![CDATA[foo", "foo"),
            ("<svg><![CDATA[]]", "]]"),
            ("<svg><![CDATA[]", "]"),
            ("<svg><![CDATA[]>a", "]>a"),
            ("<svg><![CDATA[<svg>a", "<svg>a"),
            ("<svg><![CDATA[</svg>a", "</svg>a"),
        ];

        for (input, expected) in cases {
            let tokens = tokenize(input);

            assert!(
                matches!(
                    tokens.get(1),
                    Some(Token::Cdata(text)) if text == expected
                ),
                "Incorrect CDATA output for {input:?}; expected {expected:?}, got {tokens:?}"
            );
        }
    }
}

#[cfg(test)]
mod quoted_end_tag_tests {
    use super::{Token, tokenize};

    #[test]
    fn quoted_greater_than_does_not_terminate_script_end_tag() {
        let tokens = tokenize(r#"FOO<script></script foo=">" dd>BAR"#);

        assert_eq!(tokens.len(), 4);
        assert!(matches!(&tokens[0], Token::Text(text) if text == "FOO"));
        assert!(matches!(&tokens[1], Token::StartTag { name, .. } if name == "script"));
        assert!(matches!(&tokens[2], Token::EndTag(name) if name == "script"));
        assert!(matches!(&tokens[3], Token::Text(text) if text == "BAR"));
    }

    #[test]
    fn unterminated_quoted_end_tag_is_ignored_at_eof() {
        let tokens = tokenize("<script>content</script foo=\"");

        assert!(matches!(
            tokens.first(),
            Some(Token::StartTag { name, .. }) if name == "script"
        ));

        assert!(matches!(
            tokens.get(1),
            Some(Token::Text(text)) if text == "content"
        ));

        assert!(
            !tokens.iter().any(|token| matches!(token, Token::EndTag(_))),
            "Incomplete end tag should not be emitted: {tokens:?}"
        );
    }
}
