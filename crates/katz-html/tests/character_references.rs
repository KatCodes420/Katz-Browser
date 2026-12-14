use katz_dom::{Document, NodeId, NodeKind};
use katz_html::parse;

fn find_element(document: &Document, parent: NodeId, tag: &str) -> Option<NodeId> {
    for child in document.get(parent)?.children() {
        let node = document.get(*child)?;

        if node
            .element()
            .is_some_and(|element| element.tag_name == tag)
        {
            return Some(*child);
        }

        if let Some(found) = find_element(document, *child, tag) {
            return Some(found);
        }
    }

    None
}

fn text_content(document: &Document, id: NodeId) -> String {
    document
        .get(id)
        .unwrap()
        .children()
        .iter()
        .filter_map(|child| match document.get(*child)?.kind() {
            NodeKind::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn supports_full_named_reference_table() {
    let document = parse("<p>&copy; &NotEqualTilde; &fjlig; &AMP;</p>");

    let p = find_element(&document, document.root(), "p").unwrap();

    assert_eq!(text_content(&document, p), "© ≂̸ fj &");
}

#[test]
fn supports_legacy_semicolonless_references_in_text() {
    let document = parse("<p>&copy and &amp cats</p>");

    let p = find_element(&document, document.root(), "p").unwrap();

    assert_eq!(text_content(&document, p), "© and & cats");
}

#[test]
fn respects_attribute_ambiguity_rules() {
    let document = parse(r#"<div title="&copyx" alt="&copy;"></div>"#);

    let div = find_element(&document, document.root(), "div").unwrap();
    let element = document.get(div).unwrap().element().unwrap();

    let title = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "title")
        .unwrap();

    let alt = element
        .attributes
        .iter()
        .find(|attribute| attribute.name == "alt")
        .unwrap();

    assert_eq!(title.value, "&copyx");
    assert_eq!(alt.value, "©");
}

#[test]
fn supports_numeric_references() {
    let document = parse("<p>&#169; &#x1F600; &#128; &#0;</p>");

    let p = find_element(&document, document.root(), "p").unwrap();

    assert_eq!(text_content(&document, p), "© 😀 € �");
}

#[test]
fn preserves_unknown_references() {
    let document = parse("<p>&zzzzNotARealEntity;</p>");

    let p = find_element(&document, document.root(), "p").unwrap();

    assert_eq!(text_content(&document, p), "&zzzzNotARealEntity;");
}
