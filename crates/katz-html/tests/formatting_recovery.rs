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

fn tag_name(document: &Document, id: NodeId) -> Option<&str> {
    document
        .get(id)
        .and_then(|node| node.element())
        .map(|element| element.tag_name.as_str())
}

fn body_element(document: &Document) -> NodeId {
    let html = child_element(document, document.root(), "html");
    child_element(document, html, "body")
}

#[test]
fn adoption_agency_reparents_misnested_paragraph() {
    let document = parse("<b><p></b>TEST");
    let body = body_element(&document);

    let body_children = document.get(body).unwrap().children();
    assert_eq!(body_children.len(), 2);
    assert_eq!(tag_name(&document, body_children[0]), Some("b"));
    assert_eq!(tag_name(&document, body_children[1]), Some("p"));

    let paragraph = body_children[1];
    let paragraph_children = document.get(paragraph).unwrap().children();

    assert_eq!(paragraph_children.len(), 2);
    assert_eq!(tag_name(&document, paragraph_children[0]), Some("b"));
    assert_eq!(
        document.get(paragraph_children[1]).unwrap().kind(),
        &NodeKind::Text("TEST".into())
    );
}

#[test]
fn reconstructs_formatting_element_after_paragraph_closes() {
    let document = parse("<p><b>one</p>two");
    let body = body_element(&document);

    let body_children = document.get(body).unwrap().children();
    assert_eq!(body_children.len(), 2);
    assert_eq!(tag_name(&document, body_children[0]), Some("p"));
    assert_eq!(tag_name(&document, body_children[1]), Some("b"));

    let paragraph = body_children[0];
    let paragraph_bold = child_element(&document, paragraph, "b");
    assert_eq!(document.get(paragraph_bold).unwrap().children().len(), 1);

    let reconstructed_bold = body_children[1];
    assert_eq!(
        document.get(reconstructed_bold).unwrap().children().len(),
        1
    );
    let text_id = document.get(reconstructed_bold).unwrap().children()[0];
    assert_eq!(
        document.get(text_id).unwrap().kind(),
        &NodeKind::Text("two".into())
    );
}

#[test]
fn formatting_end_tag_without_furthest_block_pops_formatting_stack() {
    let document = parse("<b><i>one</b>two");
    let body = body_element(&document);

    let body_children = document.get(body).unwrap().children();
    assert_eq!(body_children.len(), 2);
    assert_eq!(tag_name(&document, body_children[0]), Some("b"));
    assert_eq!(tag_name(&document, body_children[1]), Some("i"));

    let original_italic = child_element(&document, body_children[0], "i");
    let original_text = document.get(original_italic).unwrap().children()[0];

    assert_eq!(
        document.get(original_text).unwrap().kind(),
        &NodeKind::Text("one".into())
    );

    let reconstructed_italic = body_children[1];
    let reconstructed_text = document.get(reconstructed_italic).unwrap().children()[0];

    assert_eq!(
        document.get(reconstructed_text).unwrap().kind(),
        &NodeKind::Text("two".into())
    );
}

#[test]
fn generic_end_tag_does_not_cross_a_special_button() {
    let document = parse("<span><button>foo</span>bar");
    let body = body_element(&document);

    let span = child_element(&document, body, "span");
    let button = child_element(&document, span, "button");
    let children = document.get(button).unwrap().children();

    assert_eq!(children.len(), 1);
    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("foobar".into())
    );
}

#[test]
fn generic_end_tag_does_not_cross_a_special_div() {
    let document = parse("<b>A<cite>B<div>C</cite>D");
    let body = body_element(&document);

    let bold = child_element(&document, body, "b");
    let cite = child_element(&document, bold, "cite");
    let div = child_element(&document, cite, "div");
    let children = document.get(div).unwrap().children();

    assert_eq!(children.len(), 1);
    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("CD".into())
    );
}
