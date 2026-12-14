use katz_dom::{Document, NodeId, NodeKind};
use katz_html::parse;

fn find_child(document: &Document, parent: NodeId, tag: &str) -> Option<NodeId> {
    document.get(parent)?.children().iter().copied().find(|id| {
        document
            .get(*id)
            .and_then(|node| node.element())
            .is_some_and(|element| element.tag_name == tag)
    })
}

#[test]
fn inserts_missing_document_elements() {
    let document = parse("<p>Hello Katz!</p>");

    let html =
        find_child(&document, document.root(), "html").expect("Missing implied html element");

    find_child(&document, html, "head").expect("Missing implied head element");

    let body = find_child(&document, html, "body").expect("Missing implied body element");

    find_child(&document, body, "p").expect("Paragraph must be inside body");
}

#[test]
fn preserves_doctype_before_html() {
    let document = parse("<!DOCTYPE html><p>Katz</p>");

    let children = document.get(document.root()).unwrap().children();

    assert!(matches!(
        document.get(children[0]).unwrap().kind(),
        NodeKind::DocumentType { name, .. } if name == "html"
    ));

    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "html"
    );
}

#[test]
fn explicit_document_structure_is_not_duplicated() {
    let document = parse("<html><head></head><body><p>Test</p></body></html>");

    let root = document.root();
    let children = document.get(root).unwrap().children();

    assert_eq!(children.len(), 1);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "html"
    );

    let html = children[0];

    let html_children = document.get(html).unwrap().children();

    assert_eq!(html_children.len(), 2);
    assert_eq!(
        document
            .get(html_children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "head"
    );
    assert_eq!(
        document
            .get(html_children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "body"
    );
}
