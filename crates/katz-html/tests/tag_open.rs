use katz_dom::{Document, NodeId, NodeKind};

fn find_child(document: &Document, parent: NodeId, tag: &str) -> Option<NodeId> {
    document.get(parent)?.children().iter().copied().find(|id| {
        document
            .get(*id)
            .and_then(|node| node.element())
            .is_some_and(|element| element.tag_name == tag)
    })
}

fn body(document: &Document) -> NodeId {
    let html = find_child(document, document.root(), "html").unwrap();
    find_child(document, html, "body").unwrap()
}

fn direct_text(document: &Document, parent: NodeId) -> String {
    document
        .get(parent)
        .unwrap()
        .children()
        .iter()
        .filter_map(|id| match document.get(*id)?.kind() {
            NodeKind::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn root_comment(document: &Document, expected: &str) -> bool {
    document
        .get(document.root())
        .unwrap()
        .children()
        .iter()
        .any(|id| {
            matches!(
                document.get(*id).unwrap().kind(),
                NodeKind::Comment(text) if text == expected
            )
        })
}

#[test]
fn invalid_tag_open_followed_by_hash_becomes_text() {
    let document = katz_html::parse("<#");
    assert_eq!(direct_text(&document, body(&document)), "<#");
}

#[test]
fn invalid_tag_open_followed_by_digit_becomes_text() {
    let document = katz_html::parse("<1div>");
    assert_eq!(direct_text(&document, body(&document)), "<1div>");
}

#[test]
fn valid_ascii_letter_still_starts_an_element() {
    let document = katz_html::parse("<div>");
    assert!(find_child(&document, body(&document), "div").is_some());
}

#[test]
fn comments_are_not_mistaken_for_invalid_tag_opens() {
    let document = katz_html::parse("<!--note-->");
    assert!(root_comment(&document, "note"));
}

#[test]
fn empty_end_tag_is_ignored() {
    let document = katz_html::parse("</>");
    assert_eq!(direct_text(&document, body(&document)), "");
    assert!(find_child(&document, body(&document), "/").is_none());
}

#[test]
fn malformed_end_tag_open_becomes_bogus_comment() {
    let document = katz_html::parse("</#");
    assert!(root_comment(&document, "#"));
}

#[test]
fn malformed_end_tag_with_closing_bracket_becomes_bogus_comment() {
    let document = katz_html::parse("</#>");
    assert!(root_comment(&document, "#"));
}

#[test]
fn valid_end_tag_still_closes_element() {
    let document = katz_html::parse("<div>inside</div>outside");
    let body = body(&document);
    let div = find_child(&document, body, "div").unwrap();

    assert_eq!(direct_text(&document, div), "inside");
    assert_eq!(direct_text(&document, body), "outside");
}

#[test]
fn incomplete_processing_instruction_at_eof_is_ignored() {
    let document = katz_html::parse("<?");

    assert!(!root_comment(&document, ""));
    assert_eq!(direct_text(&document, body(&document)), "");
}

#[test]
fn processing_instruction_prefix_is_preserved_in_bogus_comment() {
    let document = katz_html::parse("<?#");
    assert!(root_comment(&document, "?#"));
}
