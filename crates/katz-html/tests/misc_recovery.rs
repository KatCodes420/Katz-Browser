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

#[test]
fn non_void_style_and_script_after_head_end_stay_in_head() {
    for (input, expected_tag) in [
        ("<head></head><style></style>", "style"),
        ("<head></head><script></script>", "script"),
    ] {
        let document = parse(input);
        let html = child_element(&document, document.root(), "html");
        let head = child_element(&document, html, "head");
        let body = child_element(&document, html, "body");

        let head_children = document.get(head).unwrap().children();
        assert_eq!(head_children.len(), 1, "{input}");

        assert_eq!(
            document
                .get(head_children[0])
                .unwrap()
                .element()
                .unwrap()
                .tag_name,
            expected_tag,
            "{input}"
        );
        assert!(document.get(body).unwrap().children().is_empty(), "{input}");
    }
}

#[test]
fn title_after_head_end_stays_in_head_with_its_text() {
    let document = parse("<!doctype html><head></head><title>X</title>");
    let html = child_element(&document, document.root(), "html");
    let head = child_element(&document, html, "head");
    let body = child_element(&document, html, "body");
    let title = child_element(&document, head, "title");

    let title_children = document.get(title).unwrap().children();
    assert_eq!(title_children.len(), 1);
    assert_eq!(
        document.get(title_children[0]).unwrap().kind(),
        &NodeKind::Text("X".into())
    );
    assert!(document.get(body).unwrap().children().is_empty());
}

#[test]
fn comments_after_head_surrounding_temporary_head_elements_stay_outside_head() {
    let document = parse("<head></head><!-- --><style></style><!-- --><script></script>");
    let html = child_element(&document, document.root(), "html");
    let head = child_element(&document, html, "head");
    let body = child_element(&document, html, "body");

    let html_children = document.get(html).unwrap().children();
    assert_eq!(html_children.len(), 4);
    assert_eq!(html_children[0], head);
    assert!(matches!(
        document.get(html_children[1]).unwrap().kind(),
        NodeKind::Comment(_)
    ));
    assert!(matches!(
        document.get(html_children[2]).unwrap().kind(),
        NodeKind::Comment(_)
    ));
    assert_eq!(html_children[3], body);

    let head_children = document.get(head).unwrap().children();
    assert_eq!(head_children.len(), 2);
    assert_eq!(
        document
            .get(head_children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "style"
    );
    assert_eq!(
        document
            .get(head_children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "script"
    );
}

#[test]
fn whitespace_after_head_precedes_body_when_style_is_reopened() {
    let document = parse("<head></head> <style></style>ddd");
    let html = child_element(&document, document.root(), "html");
    let head = child_element(&document, html, "head");
    let body = child_element(&document, html, "body");

    let html_children = document.get(html).unwrap().children();
    assert_eq!(html_children.len(), 3);
    assert_eq!(html_children[0], head);
    assert_eq!(
        document.get(html_children[1]).unwrap().kind(),
        &NodeKind::Text(" ".into())
    );
    assert_eq!(html_children[2], body);

    child_element(&document, head, "style");

    let body_children = document.get(body).unwrap().children();
    assert_eq!(body_children.len(), 1);
    assert_eq!(
        document.get(body_children[0]).unwrap().kind(),
        &NodeKind::Text("ddd".into())
    );
}

#[test]
fn missing_doctype_uses_quirks_mode_for_paragraph_table() {
    let document = parse("<p><table></table>");
    let body = body_element(&document);
    let paragraph = child_element(&document, body, "p");

    child_element(&document, paragraph, "table");
    assert_eq!(document.get(body).unwrap().children().len(), 1);
}

#[test]
fn legacy_doctypes_use_quirks_mode_for_paragraph_table() {
    let inputs = [
        "<!DOCTYPE html SYSTEM \"http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd\"><p><table>",
        "<!DOCTYPE html PUBLIC \"html\"><p><table>",
        "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 3.2//EN\" \"http://www.w3.org/TR/html4/strict.dtd\"><p><table>",
    ];

    for input in inputs {
        let document = parse(input);
        let body = body_element(&document);
        let paragraph = child_element(&document, body, "p");

        child_element(&document, paragraph, "table");
    }
}

#[test]
fn html_doctype_closes_paragraph_before_table() {
    let document = parse("<!DOCTYPE html><p><table></table>");
    let body = body_element(&document);
    let paragraph = child_element(&document, body, "p");

    assert!(document.get(paragraph).unwrap().children().is_empty());
    child_element(&document, body, "table");
    assert_eq!(document.get(body).unwrap().children().len(), 2);
}

#[test]
fn paragraph_end_tag_inside_table_foster_parents_implied_paragraph() {
    let document = parse("<p><table></p>");
    let body = body_element(&document);
    let outer_paragraph = child_element(&document, body, "p");
    let children = document.get(outer_paragraph).unwrap().children();

    assert_eq!(children.len(), 2);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "p"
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
