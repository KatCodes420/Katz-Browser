use katz_dom::{Document, NodeKind};

fn root_has_pi(document: &Document, expected_target: &str, expected_data: &str) -> bool {
    document
        .get(document.root())
        .unwrap()
        .children()
        .iter()
        .any(|id| {
            matches!(
                document.get(*id).unwrap().kind(),
                NodeKind::ProcessingInstruction { target, data }
                    if target == expected_target && data == expected_data
            )
        })
}

fn root_has_comment(document: &Document, expected: &str) -> bool {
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
fn parses_processing_instruction_without_data() {
    let document = katz_html::parse("<?COMMENT?>");
    assert!(root_has_pi(&document, "COMMENT", ""));
}

#[test]
fn parses_processing_instruction_with_data() {
    let document = katz_html::parse("<?marker some data?>");
    assert!(root_has_pi(&document, "marker", "some data"));
}

#[test]
fn accepts_greater_than_terminator_without_question_mark() {
    let document = katz_html::parse("<?marker data>");
    assert!(root_has_pi(&document, "marker", "data"));
}

#[test]
fn disallowed_xml_target_remains_a_comment() {
    let document = katz_html::parse("<?xml?>");
    assert!(root_has_comment(&document, "?xml?"));
}

#[test]
fn disallowed_xml_stylesheet_target_remains_a_comment() {
    let document = katz_html::parse("<?xml-stylesheet href=x?>");
    assert!(root_has_comment(&document, "?xml-stylesheet href=x?"));
}

#[test]
fn incomplete_processing_instruction_is_ignored() {
    let document = katz_html::parse("<?marker");
    assert!(!root_has_pi(&document, "marker", ""));
}

#[test]
fn processing_instruction_inside_body_is_inserted() {
    let document = katz_html::parse("<p>before</p><?marker data?><div>after</div>");
    let html = document.get(document.root()).unwrap();

    let body = html
        .children()
        .iter()
        .find_map(|id| {
            let node = document.get(*id)?;
            let element = node.element()?;
            if element.tag_name != "html" {
                return None;
            }

            node.children().iter().find_map(|child| {
                let body = document.get(*child)?;
                body.element()
                    .filter(|element| element.tag_name == "body")
                    .map(|_| *child)
            })
        })
        .unwrap();

    assert!(document.get(body).unwrap().children().iter().any(|id| {
        matches!(
            document.get(*id).unwrap().kind(),
            NodeKind::ProcessingInstruction { target, data }
                if target == "marker" && data == "data"
        )
    }));
}

fn html_element(document: &Document) -> katz_dom::NodeId {
    document
        .get(document.root())
        .unwrap()
        .children()
        .iter()
        .find_map(|id| {
            document
                .get(*id)?
                .element()
                .filter(|element| element.tag_name == "html")
                .map(|_| *id)
        })
        .unwrap()
}

#[test]
fn processing_instruction_before_head_is_inserted_before_head() {
    let document = katz_html::parse("<html><?before-head data?><head></head><body></body></html>");
    let html = html_element(&document);
    let children = document.get(html).unwrap().children();

    assert_eq!(children.len(), 3);
    assert!(matches!(
        document.get(children[0]).unwrap().kind(),
        NodeKind::ProcessingInstruction { target, data }
            if target == "before-head" && data == "data"
    ));
    assert_eq!(
        document
            .get(children[1])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "head"
    );
}

#[test]
fn processing_instruction_after_head_is_inserted_before_body() {
    let document = katz_html::parse("<html><head></head><?after-head data?><body></body></html>");
    let html = html_element(&document);
    let children = document.get(html).unwrap().children();

    assert_eq!(children.len(), 3);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "head"
    );
    assert!(matches!(
        document.get(children[1]).unwrap().kind(),
        NodeKind::ProcessingInstruction { target, data }
            if target == "after-head" && data == "data"
    ));
    assert_eq!(
        document
            .get(children[2])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "body"
    );
}

#[test]
fn comment_after_head_is_inserted_before_body() {
    let document = katz_html::parse("<html><head></head><!-- after head --><body></body></html>");
    let html = html_element(&document);
    let children = document.get(html).unwrap().children();

    assert_eq!(children.len(), 3);
    assert_eq!(
        document
            .get(children[0])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "head"
    );
    assert!(matches!(
        document.get(children[1]).unwrap().kind(),
        NodeKind::Comment(text) if text == " after head "
    ));
    assert_eq!(
        document
            .get(children[2])
            .unwrap()
            .element()
            .unwrap()
            .tag_name,
        "body"
    );
}
