use katz_dom::{Document, NodeId, NodeKind};

fn find_child(document: &Document, parent: NodeId, tag: &str) -> NodeId {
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

#[test]
fn whitespace_after_script_stays_in_head_before_body_content() {
    let document = katz_html::parse("<!DOCTYPE html><script> <!-- </script> --> </script> EOF");

    let html = find_child(&document, document.root(), "html");
    let head = find_child(&document, html, "head");
    let body = find_child(&document, html, "body");
    let script = find_child(&document, head, "script");

    assert_eq!(direct_text(&document, script), " <!-- ");
    assert_eq!(direct_text(&document, head), " ");
    assert_eq!(direct_text(&document, body), "-->  EOF");
}

#[test]
fn whitespace_only_text_tokens_remain_in_head() {
    let document = katz_html::parse("<title>Page</title>   \n\t");

    let html = find_child(&document, document.root(), "html");
    let head = find_child(&document, html, "head");

    assert_eq!(direct_text(&document, head), "   \n\t");
}
