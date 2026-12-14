use katz_dom::{Document, NodeId, NodeKind};

fn first_element(document: &Document, parent: NodeId, tag: &str) -> NodeId {
    document
        .get(parent)
        .unwrap()
        .children()
        .iter()
        .copied()
        .find(|id| {
            document
                .get(*id)
                .and_then(|node| node.element())
                .is_some_and(|element| element.tag_name == tag)
        })
        .unwrap_or_else(|| panic!("Missing element: {tag}"))
}

fn has_comment(document: &Document, parent: NodeId, expected: &str) -> bool {
    document.get(parent).unwrap().children().iter().any(|id| {
        matches!(
            document.get(*id).unwrap().kind(),
            NodeKind::Comment(text) if text == expected
        )
    })
}

#[test]
fn comment_after_body_is_child_of_html() {
    let document = katz_html::parse("</body><!--after body-->");

    let html = first_element(&document, document.root(), "html");
    let body = first_element(&document, html, "body");

    assert!(has_comment(&document, html, "after body"));
    assert!(!has_comment(&document, body, "after body"));
}

#[test]
fn consecutive_comments_after_body_remain_under_html() {
    let document = katz_html::parse("</body><!--first--><!--second-->");

    let html = first_element(&document, document.root(), "html");

    assert!(has_comment(&document, html, "first"));
    assert!(has_comment(&document, html, "second"));
}

#[test]
fn comment_after_html_is_child_of_document() {
    let document = katz_html::parse("</body></html><!--document comment-->");

    assert!(has_comment(&document, document.root(), "document comment"));
}

#[test]
fn parsing_returns_to_body_after_content_follows_comment() {
    let document = katz_html::parse("</body><!--outside body--><p>Inside body</p>");

    let html = first_element(&document, document.root(), "html");
    let body = first_element(&document, html, "body");

    assert!(has_comment(&document, html, "outside body"));
    assert!(first_element(&document, body, "p") != html);
}
