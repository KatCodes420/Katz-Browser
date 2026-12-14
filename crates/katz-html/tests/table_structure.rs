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
fn creates_missing_table_body_and_row_for_direct_cell() {
    let document = parse("<table><td>cell</table>");
    let body = body_element(&document);
    let table = child_element(&document, body, "table");
    let tbody = child_element(&document, table, "tbody");
    let row = child_element(&document, tbody, "tr");
    let cell = child_element(&document, row, "td");

    let text = document.get(cell).unwrap().children()[0];
    assert_eq!(
        document.get(text).unwrap().kind(),
        &NodeKind::Text("cell".into())
    );
}

#[test]
fn creates_missing_row_inside_explicit_table_body() {
    let document = parse("<table><tbody><td>cell</tbody></table>");
    let body = body_element(&document);
    let table = child_element(&document, body, "table");
    let tbody = child_element(&document, table, "tbody");
    let row = child_element(&document, tbody, "tr");
    let cell = child_element(&document, row, "td");

    assert_eq!(document.get(cell).unwrap().children().len(), 1);
}

#[test]
fn creates_missing_table_body_for_direct_row() {
    let document = parse("<table><tr><td>one</td></tr></table>");
    let body = body_element(&document);
    let table = child_element(&document, body, "table");
    let tbody = child_element(&document, table, "tbody");
    let row = child_element(&document, tbody, "tr");

    assert_eq!(document.get(row).unwrap().children().len(), 1);
}

#[test]
fn closes_table_cell_before_following_row() {
    let document = parse("<table><tr><td>one<tr><td>two</table>");
    let body = body_element(&document);
    let table = child_element(&document, body, "table");
    let tbody = child_element(&document, table, "tbody");

    let rows = document.get(tbody).unwrap().children();
    assert_eq!(rows.len(), 2);

    for row in rows {
        assert_eq!(
            document.get(*row).unwrap().element().unwrap().tag_name,
            "tr"
        );
    }
}
