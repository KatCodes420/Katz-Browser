//! Katz Browser's independent Document Object Model foundation.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeId(usize);

impl NodeId {
    pub fn index(self) -> usize {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribute {
    pub name: String,
    pub value: String,
}

impl Attribute {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementData {
    pub tag_name: String,
    pub attributes: Vec<Attribute>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    DocumentType { name: String },
    Element(ElementData),
    Text(String),
    Comment(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    kind: NodeKind,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
}

impl Node {
    pub fn kind(&self) -> &NodeKind {
        &self.kind
    }

    pub fn parent(&self) -> Option<NodeId> {
        self.parent
    }

    pub fn children(&self) -> &[NodeId] {
        &self.children
    }

    pub fn element(&self) -> Option<&ElementData> {
        match &self.kind {
            NodeKind::Element(element) => Some(element),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DomError {
    InvalidNode(NodeId),
    AlreadyParented(NodeId),
    CannotContainChildren(NodeId),
    DocumentCannotBeChild,
    Cycle,
}

impl fmt::Display for DomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DOM operation failed: {self:?}")
    }
}

impl std::error::Error for DomError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    nodes: Vec<Node>,
}

impl Document {
    pub fn new() -> Self {
        Self {
            nodes: vec![Node {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
            }],
        }
    }

    pub fn root(&self) -> NodeId {
        NodeId(0)
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0)
    }

    pub fn create_element(
        &mut self,
        tag_name: impl Into<String>,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        self.create_node(NodeKind::Element(ElementData {
            tag_name: tag_name.into(),
            attributes,
        }))
    }

    pub fn create_text(&mut self, text: impl Into<String>) -> NodeId {
        self.create_node(NodeKind::Text(text.into()))
    }

    pub fn create_comment(&mut self, text: impl Into<String>) -> NodeId {
        self.create_node(NodeKind::Comment(text.into()))
    }

    pub fn create_document_type(&mut self, name: impl Into<String>) -> NodeId {
        self.create_node(NodeKind::DocumentType { name: name.into() })
    }

    fn create_node(&mut self, kind: NodeKind) -> NodeId {
        let id = NodeId(self.nodes.len());

        self.nodes.push(Node {
            kind,
            parent: None,
            children: Vec::new(),
        });

        id
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let parent_node = self
            .nodes
            .get(parent.0)
            .ok_or(DomError::InvalidNode(parent))?;

        if !matches!(parent_node.kind, NodeKind::Document | NodeKind::Element(_)) {
            return Err(DomError::CannotContainChildren(parent));
        }

        let child_node = self
            .nodes
            .get(child.0)
            .ok_or(DomError::InvalidNode(child))?;

        if matches!(child_node.kind, NodeKind::Document) {
            return Err(DomError::DocumentCannotBeChild);
        }

        // Check cycles before checking existing ownership.
        // This ensures circular insertions receive the correct error.
        let mut ancestor = Some(parent);

        while let Some(current) = ancestor {
            if current == child {
                return Err(DomError::Cycle);
            }

            ancestor = self.nodes[current.0].parent;
        }

        if child_node.parent.is_some() {
            return Err(DomError::AlreadyParented(child));
        }

        self.nodes[child.0].parent = Some(parent);
        self.nodes[parent.0].children.push(child);

        Ok(())
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_document_and_elements() {
        let mut document = Document::new();

        let html = document.create_element("html", vec![]);
        document.append_child(document.root(), html).unwrap();

        let node = document.get(html).unwrap();

        assert_eq!(node.element().unwrap().tag_name, "html");

        assert_eq!(node.parent(), Some(document.root()));
    }

    #[test]
    fn creates_text_nodes() {
        let mut document = Document::new();

        let text = document.create_text("Hello Katz");

        assert_eq!(
            document.get(text).unwrap().kind(),
            &NodeKind::Text("Hello Katz".into())
        );
    }

    #[test]
    fn prevents_circular_relationships() {
        let mut document = Document::new();

        let parent = document.create_element("div", vec![]);
        let child = document.create_element("span", vec![]);

        document.append_child(document.root(), parent).unwrap();
        document.append_child(parent, child).unwrap();

        assert_eq!(document.append_child(child, parent), Err(DomError::Cycle));
    }
}
