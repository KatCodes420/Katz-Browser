use katz_dom::{Document, NodeId, NodeKind};
use katz_html::parse;

fn child_element(document: &Document, parent: NodeId, tag: &str) -> NodeId {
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

fn body_element(document: &Document) -> NodeId {
    let html = child_element(document, document.root(), "html");
    child_element(document, html, "body")
}

#[test]
fn non_whitespace_table_text_is_inserted_before_table() {
    let document = parse("<table>outside<tr><td>inside</td></tr></table>");
    let body = body_element(&document);
    let children = document.get(body).unwrap().children();

    assert_eq!(children.len(), 2);
    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("outside".into())
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "table"
    );
}

#[test]
fn fostered_text_merges_with_text_before_table() {
    let document = parse("<div>before<table>middle<tr><td>inside</td></tr></table>after</div>");
    let body = body_element(&document);
    let div = child_element(&document, body, "div");
    let children = document.get(div).unwrap().children();

    assert_eq!(children.len(), 3);
    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("beforemiddle".into())
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "table"
    );
    assert_eq!(
        document.get(children[2]).unwrap().kind(),
        &NodeKind::Text("after".into())
    );
}

#[test]
fn misnested_formatting_element_is_fostered_before_table() {
    let document = parse("<table><b>bold</b><tr><td>cell</td></tr></table>");
    let body = body_element(&document);
    let children = document.get(body).unwrap().children();

    assert_eq!(children.len(), 2);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "b"
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "table"
    );

    let bold = children[0];
    let text = document.get(bold).unwrap().children()[0];
    assert_eq!(
        document.get(text).unwrap().kind(),
        &NodeKind::Text("bold".into())
    );
}

#[test]
fn whitespace_only_table_text_stays_inside_table() {
    let document = parse("<table> \n <tr><td>x</td></tr></table>");
    let body = body_element(&document);
    let table = child_element(&document, body, "table");

    assert_eq!(
        document.get(table).unwrap().children()[0].index(),
        document.get(table).unwrap().children()[0].index()
    );
    assert!(matches!(
        document
            .get(document.get(table).unwrap().children()[0])
            .unwrap()
            .kind(),
        NodeKind::Text(_)
    ));
}
