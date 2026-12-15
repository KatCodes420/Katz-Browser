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

fn text_content(document: &Document, node: NodeId) -> String {
    document
        .get(node)
        .unwrap()
        .children()
        .iter()
        .filter_map(|id| match document.get(*id)?.kind() {
            NodeKind::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn script_content_is_not_parsed_as_html() {
    let document = parse(r#"<script>const template = "<p>fake</p>"; if (a < b) x();</script>"#);

    let script =
        find_element(&document, document.root(), "script").expect("Script element missing");

    assert_eq!(
        text_content(&document, script),
        r#"const template = "<p>fake</p>"; if (a < b) x();"#
    );

    assert!(
        find_element(&document, script, "p").is_none(),
        "HTML inside script must remain text"
    );
}

#[test]
fn style_content_is_raw_text() {
    let document = parse(r#"<style>.box::before { content: "<div> &amp;"; }</style>"#);

    let style = find_element(&document, document.root(), "style").expect("Style element missing");

    assert_eq!(
        text_content(&document, style),
        r#".box::before { content: "<div> &amp;"; }"#
    );
}

#[test]
fn textarea_decodes_character_references() {
    let document = parse("<textarea>&lt;b&gt;Hello &amp; welcome</textarea>");

    let textarea =
        find_element(&document, document.root(), "textarea").expect("Textarea element missing");

    assert_eq!(text_content(&document, textarea), "<b>Hello & welcome");

    assert!(
        find_element(&document, textarea, "b").is_none(),
        "Decoded RCDATA must remain text, not markup"
    );
}

#[test]
fn closing_tag_prefixes_do_not_close_script() {
    let document = parse("<script>alpha</scripture>omega</script>");

    let script =
        find_element(&document, document.root(), "script").expect("Script element missing");

    assert_eq!(text_content(&document, script), "alpha</scripture>omega");
}

#[test]
fn pre_listing_and_textarea_ignore_only_one_initial_decoded_line_feed() {
    let cases = [
        ("pre", "\r\nA", "A"),
        ("pre", "&#10;&#10;A", "\nA"),
        ("listing", "\rA", "A"),
        ("listing", "&#x0a;&#x0a;A", "\nA"),
        ("textarea", "\nA", "A"),
        ("textarea", "&#10;&#10;A", "\nA"),
        // A comment is a separate token, so the subsequent LF is preserved.
        ("pre", "<!-- comment -->\nA", "\nA"),
    ];

    for (tag, content, expected) in cases {
        let markup = format!("<!doctype html><{tag}>{content}</{tag}>");
        let document = parse(&markup);
        let element = find_element(&document, document.root(), tag)
            .unwrap_or_else(|| panic!("Missing {tag} in {markup:?}"));

        assert_eq!(
            text_content(&document, element),
            expected,
            "Incorrect initial-newline handling for {markup:?}"
        );
    }
}
