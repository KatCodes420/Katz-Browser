use katz_dom::{Document, DomError};

fn element_tags(document: &Document, parent: katz_dom::NodeId) -> Vec<String> {
    document
        .get(parent)
        .unwrap()
        .children()
        .iter()
        .filter_map(|id| document.get(*id)?.element())
        .map(|element| element.tag_name.clone())
        .collect()
}

#[test]
fn moves_node_between_parents() {
    let mut document = Document::new();

    let left = document.create_element("left", vec![]);
    let right = document.create_element("right", vec![]);
    let item = document.create_element("item", vec![]);
    let anchor = document.create_element("anchor", vec![]);

    let root = document.root();
    document.append_child(root, left).unwrap();
    document.append_child(root, right).unwrap();

    document.append_child(left, item).unwrap();
    document.append_child(right, anchor).unwrap();

    document
        .move_child_before(right, item, Some(anchor))
        .unwrap();

    assert!(document.get(left).unwrap().children().is_empty());
    assert_eq!(element_tags(&document, right), vec!["item", "anchor"]);
    assert_eq!(document.get(item).unwrap().parent(), Some(right));
}

#[test]
fn reorders_existing_siblings() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let first = document.create_element("first", vec![]);
    let second = document.create_element("second", vec![]);
    let third = document.create_element("third", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, first).unwrap();
    document.append_child(parent, second).unwrap();
    document.append_child(parent, third).unwrap();

    document
        .move_child_before(parent, first, Some(third))
        .unwrap();

    assert_eq!(
        element_tags(&document, parent),
        vec!["second", "first", "third"]
    );

    document.move_child_before(parent, second, None).unwrap();

    assert_eq!(
        element_tags(&document, parent),
        vec!["first", "third", "second"]
    );
}

#[test]
fn removes_child_and_clears_parent_reference() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let child = document.create_element("child", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, child).unwrap();

    document.remove_child(parent, child).unwrap();

    assert!(document.get(parent).unwrap().children().is_empty());
    assert_eq!(document.get(child).unwrap().parent(), None);
}

#[test]
fn rejects_cycles_without_changing_tree() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let child = document.create_element("child", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, child).unwrap();

    assert_eq!(
        document.move_child_before(child, parent, None),
        Err(DomError::Cycle)
    );

    assert_eq!(
        document.get(parent).unwrap().parent(),
        Some(document.root())
    );
    assert_eq!(document.get(child).unwrap().parent(), Some(parent));
}

#[test]
fn invalid_reference_does_not_detach_node() {
    let mut document = Document::new();

    let left = document.create_element("left", vec![]);
    let right = document.create_element("right", vec![]);
    let item = document.create_element("item", vec![]);
    let anchor = document.create_element("anchor", vec![]);

    let root = document.root();
    document.append_child(root, left).unwrap();
    document.append_child(root, right).unwrap();

    document.append_child(left, item).unwrap();
    document.append_child(left, anchor).unwrap();

    assert_eq!(
        document.move_child_before(right, item, Some(anchor)),
        Err(DomError::NotAChild(anchor))
    );

    assert_eq!(document.get(item).unwrap().parent(), Some(left));
    assert_eq!(element_tags(&document, left), vec!["item", "anchor"]);
    assert!(document.get(right).unwrap().children().is_empty());
}

#[test]
fn moving_node_before_itself_is_a_no_op() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let first = document.create_element("first", vec![]);
    let second = document.create_element("second", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, first).unwrap();
    document.append_child(parent, second).unwrap();

    document
        .move_child_before(parent, first, Some(first))
        .unwrap();

    assert_eq!(element_tags(&document, parent), vec!["first", "second"]);
}

#[test]
fn inserts_text_before_child_and_merges_with_previous_text() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let first_text = document.create_text("before");
    let table = document.create_element("table", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, first_text).unwrap();
    document.append_child(parent, table).unwrap();

    let result = document
        .insert_text_before(parent, Some(table), "middle")
        .unwrap();

    assert_eq!(result, first_text);
    assert_eq!(
        document.get(first_text).unwrap().kind(),
        &katz_dom::NodeKind::Text("beforemiddle".into())
    );

    assert_eq!(
        document.get(parent).unwrap().children(),
        &[first_text, table]
    );
}

#[test]
fn inserts_text_before_child_when_no_previous_text_exists() {
    let mut document = Document::new();

    let parent = document.create_element("parent", vec![]);
    let table = document.create_element("table", vec![]);

    document.append_child(document.root(), parent).unwrap();
    document.append_child(parent, table).unwrap();

    let text = document
        .insert_text_before(parent, Some(table), "outside")
        .unwrap();

    assert_eq!(document.get(parent).unwrap().children(), &[text, table]);
    assert_eq!(
        document.get(text).unwrap().kind(),
        &katz_dom::NodeKind::Text("outside".into())
    );
}
