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
fn closing_nested_ul_returns_text_to_outer_list_item() {
    let document = parse("<ul><li>outer<ul><li>inner</ul>after</ul>");
    let body = body_element(&document);
    let outer_list = child_element(&document, body, "ul");
    let outer_item = child_element(&document, outer_list, "li");

    let children = document.get(outer_item).unwrap().children();
    assert_eq!(children.len(), 3);

    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("outer".into())
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "ul"
    );
    assert_eq!(
        document.get(children[2]).unwrap().kind(),
        &NodeKind::Text("after".into())
    );
}
#[test]
fn image_start_tag_is_treated_as_img() {
    let document = parse("<p><image></p>");
    let body = body_element(&document);
    let paragraph = child_element(&document, body, "p");

    assert_eq!(document.get(paragraph).unwrap().children().len(), 1);

    assert_eq!(
        document
            .get(document.get(paragraph).unwrap().children()[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "img"
    );
}

#[test]
fn void_head_element_after_head_end_tag_stays_in_head() {
    let document = parse("<head><meta></head><link>");
    let html = child_element(&document, document.root(), "html");
    let head = child_element(&document, html, "head");
    let body = child_element(&document, html, "body");

    assert_eq!(document.get(head).unwrap().children().len(), 2);
    assert_eq!(
        document
            .get(document.get(head).unwrap().children()[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "meta"
    );
    assert_eq!(
        document
            .get(document.get(head).unwrap().children()[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "link"
    );
    assert!(document.get(body).unwrap().children().is_empty());
}

#[test]
fn paragraph_end_tag_does_not_force_head_content_into_body() {
    let document = parse("<head></p><meta><p>");
    let html = child_element(&document, document.root(), "html");
    let head = child_element(&document, html, "head");
    let body = child_element(&document, html, "body");

    assert_eq!(document.get(head).unwrap().children().len(), 1);
    assert_eq!(
        document
            .get(document.get(head).unwrap().children()[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "meta"
    );

    assert_eq!(document.get(body).unwrap().children().len(), 1);
    assert_eq!(
        document
            .get(document.get(body).unwrap().children()[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "p"
    );
}

#[test]
fn nested_select_closes_existing_select_and_reconstructs_formatting() {
    let document = parse("<select><b><option><select><option></b></select>X");
    let body = body_element(&document);
    let children = document.get(body).unwrap().children();

    assert_eq!(children.len(), 3);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "select"
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "b"
    );
    assert_eq!(
        document.get(children[2]).unwrap().kind(),
        &NodeKind::Text("X".into())
    );

    let first_bold = child_element(&document, children[0], "b");
    child_element(&document, first_bold, "option");

    let reconstructed_bold = children[1];
    child_element(&document, reconstructed_bold, "option");
}

#[test]
fn nested_select_without_trailing_text_does_not_remain_nested() {
    let document = parse("<select><b><option><select><option></b></select>");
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
        "select"
    );
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "b"
    );

    child_element(&document, children[1], "option");
}
