use katz_dom::{Document, ElementNamespace, NodeKind};

#[test]
fn html_template_has_separate_contents_fragment() {
    let mut document = Document::new();
    let template = document.create_element("template", Vec::new());

    let fragment = document
        .get(template)
        .unwrap()
        .template_contents()
        .expect("HTML template should have a contents fragment");

    assert_eq!(
        document.get(fragment).unwrap().kind(),
        &NodeKind::DocumentFragment
    );
    assert_eq!(document.get(fragment).unwrap().parent(), None);
    assert!(document.get(template).unwrap().children().is_empty());
}

#[test]
fn document_fragment_can_own_and_merge_text_children() {
    let mut document = Document::new();
    let fragment = document.create_document_fragment();

    let first = document.append_text_child(fragment, "Hello").unwrap();
    let second = document.append_text_child(fragment, " world").unwrap();

    assert_eq!(first, second);
    assert_eq!(
        document.get(first).unwrap().kind(),
        &NodeKind::Text("Hello world".into())
    );
    assert_eq!(document.get(first).unwrap().parent(), Some(fragment));
}

#[test]
fn only_html_template_elements_get_template_contents() {
    let mut document = Document::new();

    let ordinary = document.create_element("div", Vec::new());
    let svg_template =
        document.create_element_in_namespace(ElementNamespace::Svg, "template", Vec::new());

    assert_eq!(document.get(ordinary).unwrap().template_contents(), None);
    assert_eq!(
        document.get(svg_template).unwrap().template_contents(),
        None
    );
}

#[test]
fn fragment_cannot_be_inserted_as_an_ordinary_child() {
    let mut document = Document::new();
    let parent = document.create_element("div", Vec::new());
    let fragment = document.create_document_fragment();

    assert_eq!(
        document.append_child(parent, fragment),
        Err(katz_dom::DomError::DocumentFragmentCannotBeChild)
    );
}
