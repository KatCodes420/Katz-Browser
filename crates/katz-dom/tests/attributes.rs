use katz_dom::{Attribute, Document, DomError};

#[test]
fn add_missing_attributes_preserves_existing_values() {
    let mut document = Document::new();
    let root = document.root();

    let body = document.create_element(
        "body",
        vec![
            Attribute::new("id", "original"),
            Attribute::new("class", "existing"),
        ],
    );

    document.append_child(root, body).unwrap();

    document
        .add_missing_attributes(
            body,
            &[
                Attribute::new("id", "replacement"),
                Attribute::new("class", "replacement"),
                Attribute::new("data-extra", "added"),
            ],
        )
        .unwrap();

    let attributes = &document.get(body).unwrap().element().unwrap().attributes;

    assert_eq!(
        attributes,
        &vec![
            Attribute::new("id", "original"),
            Attribute::new("class", "existing"),
            Attribute::new("data-extra", "added"),
        ]
    );
}

#[test]
fn add_missing_attributes_rejects_non_elements() {
    let mut document = Document::new();
    let text = document.create_text("not an element");

    let result = document.add_missing_attributes(text, &[Attribute::new("id", "test")]);

    assert!(matches!(result, Err(DomError::NotElement(id)) if id == text));
}
