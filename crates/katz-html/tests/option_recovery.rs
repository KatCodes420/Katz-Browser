use katz_dom::{Document, NodeId, NodeKind};

fn find_child(document: &Document, parent: NodeId, tag: &str) -> NodeId {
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
        .unwrap_or_else(|| panic!("Missing child: {tag}"))
}

fn body(document: &Document) -> NodeId {
    let html = find_child(document, document.root(), "html");
    find_child(document, html, "body")
}

fn text_content(document: &Document, parent: NodeId) -> String {
    document
        .get(parent)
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
fn optgroup_closes_option_when_no_select_is_in_scope() {
    let document = katz_html::parse("<option>First<optgroup>Group");

    let body = body(&document);
    let option = find_child(&document, body, "option");
    let optgroup = find_child(&document, body, "optgroup");

    assert_eq!(text_content(&document, option), "First");
    assert_eq!(text_content(&document, optgroup), "Group");
}

#[test]
fn option_end_tag_does_not_close_through_select() {
    let document = katz_html::parse("<option>A<optgroup>B<select>D</option>E");

    let body = body(&document);
    let optgroup = find_child(&document, body, "optgroup");
    let select = find_child(&document, optgroup, "select");

    assert_eq!(text_content(&document, select), "DE");
}

#[test]
fn adjacent_text_insertions_merge_into_one_text_node() {
    let document = katz_html::parse("<select>D</option>E");
    let body = body(&document);
    let select = find_child(&document, body, "select");

    let children = document.get(select).unwrap().children();

    assert_eq!(children.len(), 1);
    assert_eq!(
        document.get(children[0]).unwrap().kind(),
        &NodeKind::Text("DE".to_owned())
    );
}
