use katz_dom::{Document, NodeId};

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
        .unwrap_or_else(|| panic!("Missing child element: {tag}"))
}

fn body(document: &Document) -> NodeId {
    let html = *document
        .get(document.root())
        .unwrap()
        .children()
        .first()
        .unwrap();
    find_child(document, html, "body")
}

fn child_tags(document: &Document, parent: NodeId) -> Vec<String> {
    document
        .get(parent)
        .unwrap()
        .children()
        .iter()
        .filter_map(|id| document.get(*id)?.element())
        .map(|element| element.tag_name.clone())
        .collect()
}

#[test]
fn starting_a_paragraph_closes_the_previous_paragraph() {
    let document = katz_html::parse("<p>One<p>Two");
    let body = body(&document);

    assert_eq!(child_tags(&document, body), vec!["p", "p"]);
}

#[test]
fn starting_a_heading_closes_an_open_heading() {
    let document = katz_html::parse("<h1>Hello<h2>World");
    let body = body(&document);

    assert_eq!(child_tags(&document, body), vec!["h1", "h2"]);
}

#[test]
fn paragraph_closes_before_horizontal_rule() {
    let document = katz_html::parse("<p><hr></p>");
    let body = body(&document);

    assert_eq!(child_tags(&document, body), vec!["p", "hr", "p"]);
}
