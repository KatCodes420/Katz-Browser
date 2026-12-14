use katz_dom::{Document, NodeId};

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
        .unwrap_or_else(|| panic!("Missing child element: {tag}"))
}

fn child_tags(document: &Document, parent: NodeId) -> Vec<String> {
    document
        .get(parent)
        .unwrap()
        .children()
        .iter()
        .filter_map(|id| document.get(*id)?.element())
        .map(|element| element.tag_name.clone())
        .collect()
}

fn body(document: &Document) -> NodeId {
    let html = *document
        .get(document.root())
        .unwrap()
        .children()
        .first()
        .unwrap();
    find_child(document, html, "body")
}

#[test]
fn starting_a_new_list_item_closes_the_previous_one() {
    let document = katz_html::parse("<ul><li>One<li>Two");
    let body = body(&document);
    let list = find_child(&document, body, "ul");

    assert_eq!(child_tags(&document, list), vec!["li", "li"]);
}

#[test]
fn nested_lists_do_not_close_the_outer_list_item() {
    let document = katz_html::parse("<ul><li>One<ul><li>Two</ul></ul>");

    let body = body(&document);
    let list = find_child(&document, body, "ul");
    let outer_item = find_child(&document, list, "li");
    let nested_list = find_child(&document, outer_item, "ul");

    assert_eq!(child_tags(&document, list), vec!["li"]);
    assert_eq!(child_tags(&document, nested_list), vec!["li"]);
}
