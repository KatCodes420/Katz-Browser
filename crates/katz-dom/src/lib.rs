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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ElementNamespace {
    Html,
    Svg,
    MathMl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementData {
    pub namespace: ElementNamespace,
    pub tag_name: String,
    pub attributes: Vec<Attribute>,
    /// Separate DOM tree containing the children of an HTML template.
    pub template_contents: Option<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    DocumentFragment,
    DocumentType {
        name: String,
        public_identifier: Option<String>,
        system_identifier: Option<String>,
        force_quirks: bool,
    },
    Element(ElementData),
    Text(String),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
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

    /// Returns the associated contents fragment for an HTML template.
    pub fn template_contents(&self) -> Option<NodeId> {
        self.element().and_then(|element| element.template_contents)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DomError {
    InvalidNode(NodeId),
    NotElement(NodeId),
    NotConnected(NodeId),
    AlreadyParented(NodeId),
    CannotContainChildren(NodeId),
    DocumentCannotBeChild,
    DocumentFragmentCannotBeChild,
    Cycle,
    NotAChild(NodeId),
    NotCharacterData(NodeId),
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
    active_element: Option<NodeId>,
}

impl Document {
    pub fn new() -> Self {
        Self {
            nodes: vec![Node {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
            }],
            active_element: None,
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

    /// Return the currently focused element, if one is connected to this document.
    pub fn active_element(&self) -> Option<NodeId> {
        self.active_element.filter(|id| self.is_connected(*id))
    }

    /// Set the focused element. Only connected elements can receive focus.
    ///
    /// Returns the previously active element when the operation succeeds.
    pub fn set_active_element(&mut self, id: NodeId) -> Result<Option<NodeId>, DomError> {
        let node = self.nodes.get(id.0).ok_or(DomError::InvalidNode(id))?;

        if !matches!(node.kind, NodeKind::Element(_)) {
            return Err(DomError::NotElement(id));
        }

        if !self.is_connected(id) {
            return Err(DomError::NotConnected(id));
        }

        Ok(self.active_element.replace(id))
    }

    /// Clear the focused element and return its previous identity.
    pub fn clear_active_element(&mut self) -> Option<NodeId> {
        self.active_element.take()
    }

    /// Whether a node is connected to this document's root.
    pub fn is_connected(&self, id: NodeId) -> bool {
        let mut current = Some(id);

        while let Some(current_id) = current {
            if current_id == self.root() {
                return true;
            }

            let Some(node) = self.nodes.get(current_id.0) else {
                return false;
            };

            current = node.parent;
        }

        false
    }

    fn clear_active_element_if_disconnected(&mut self) {
        if self.active_element.is_some_and(|id| !self.is_connected(id)) {
            self.active_element = None;
        }
    }

    /// Add attributes that are not already present on an element.
    ///
    /// Existing attribute values are preserved, as required by HTML
    /// tree construction for repeated html and body start tags.
    pub fn add_missing_attributes(
        &mut self,
        id: NodeId,
        incoming: &[Attribute],
    ) -> Result<(), DomError> {
        let node = self.nodes.get_mut(id.0).ok_or(DomError::InvalidNode(id))?;

        let NodeKind::Element(element) = &mut node.kind else {
            return Err(DomError::NotElement(id));
        };

        for attribute in incoming {
            if !element
                .attributes
                .iter()
                .any(|existing| existing.name == attribute.name)
            {
                element.attributes.push(attribute.clone());
            }
        }

        Ok(())
    }

    /// Return an element attribute by name.
    pub fn get_attribute(&self, id: NodeId, name: &str) -> Result<Option<&str>, DomError> {
        let node = self.nodes.get(id.0).ok_or(DomError::InvalidNode(id))?;
        let NodeKind::Element(element) = &node.kind else {
            return Err(DomError::NotElement(id));
        };

        Ok(element
            .attributes
            .iter()
            .find(|attribute| attribute.name == name)
            .map(|attribute| attribute.value.as_str()))
    }

    /// Set an element attribute, replacing its value when it already exists.
    pub fn set_attribute(
        &mut self,
        id: NodeId,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<(), DomError> {
        let name = name.into();
        let value = value.into();
        let node = self.nodes.get_mut(id.0).ok_or(DomError::InvalidNode(id))?;
        let NodeKind::Element(element) = &mut node.kind else {
            return Err(DomError::NotElement(id));
        };

        if let Some(attribute) = element
            .attributes
            .iter_mut()
            .find(|attribute| attribute.name == name)
        {
            attribute.value = value;
        } else {
            element.attributes.push(Attribute::new(name, value));
        }

        Ok(())
    }

    /// Remove an element attribute and return its previous value, if present.
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) -> Result<Option<String>, DomError> {
        let node = self.nodes.get_mut(id.0).ok_or(DomError::InvalidNode(id))?;
        let NodeKind::Element(element) = &mut node.kind else {
            return Err(DomError::NotElement(id));
        };

        let Some(position) = element
            .attributes
            .iter()
            .position(|attribute| attribute.name == name)
        else {
            return Ok(None);
        };

        Ok(Some(element.attributes.remove(position).value))
    }

    /// Replace the data of a text, comment, or processing-instruction node.
    pub fn set_character_data(
        &mut self,
        id: NodeId,
        data: impl Into<String>,
    ) -> Result<(), DomError> {
        let data = data.into();
        let node = self.nodes.get_mut(id.0).ok_or(DomError::InvalidNode(id))?;

        match &mut node.kind {
            NodeKind::Text(value) | NodeKind::Comment(value) => *value = data,
            NodeKind::ProcessingInstruction { data: value, .. } => *value = data,
            _ => return Err(DomError::NotCharacterData(id)),
        }

        Ok(())
    }

    pub fn create_element(
        &mut self,
        tag_name: impl Into<String>,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        self.create_element_in_namespace(ElementNamespace::Html, tag_name, attributes)
    }

    pub fn create_element_in_namespace(
        &mut self,
        namespace: ElementNamespace,
        tag_name: impl Into<String>,
        attributes: Vec<Attribute>,
    ) -> NodeId {
        let tag_name = tag_name.into();

        let template_contents =
            if namespace == ElementNamespace::Html && tag_name.eq_ignore_ascii_case("template") {
                Some(self.create_document_fragment())
            } else {
                None
            };

        self.create_node(NodeKind::Element(ElementData {
            namespace,
            tag_name,
            attributes,
            template_contents,
        }))
    }

    /// Create a detached document fragment that can own child nodes.
    pub fn create_document_fragment(&mut self) -> NodeId {
        self.create_node(NodeKind::DocumentFragment)
    }

    pub fn create_text(&mut self, text: impl Into<String>) -> NodeId {
        self.create_node(NodeKind::Text(text.into()))
    }

    pub fn create_comment(&mut self, text: impl Into<String>) -> NodeId {
        self.create_node(NodeKind::Comment(text.into()))
    }

    pub fn create_processing_instruction(
        &mut self,
        target: impl Into<String>,
        data: impl Into<String>,
    ) -> NodeId {
        self.create_node(NodeKind::ProcessingInstruction {
            target: target.into(),
            data: data.into(),
        })
    }

    pub fn create_document_type(&mut self, name: impl Into<String>) -> NodeId {
        self.create_document_type_with_identifiers(name, None, None, false)
    }

    pub fn create_document_type_with_identifiers(
        &mut self,
        name: impl Into<String>,
        public_identifier: Option<String>,
        system_identifier: Option<String>,
        force_quirks: bool,
    ) -> NodeId {
        self.create_node(NodeKind::DocumentType {
            name: name.into(),
            public_identifier,
            system_identifier,
            force_quirks,
        })
    }

    /// Append text to a parent, merging with its last child when that
    /// child is already a text node.
    pub fn append_text_child(
        &mut self,
        parent: NodeId,
        text: impl AsRef<str>,
    ) -> Result<NodeId, DomError> {
        let text = text.as_ref();

        let last_child = {
            let parent_node = self
                .nodes
                .get(parent.0)
                .ok_or(DomError::InvalidNode(parent))?;

            if !matches!(
                parent_node.kind,
                NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
            ) {
                return Err(DomError::CannotContainChildren(parent));
            }

            parent_node.children.last().copied()
        };

        if let Some(last_child) = last_child {
            if let Some(node) = self.nodes.get_mut(last_child.0) {
                if let NodeKind::Text(existing) = &mut node.kind {
                    existing.push_str(text);
                    return Ok(last_child);
                }
            }
        }

        let id = self.create_text(text);
        self.append_child(parent, id)?;
        Ok(id)
    }

    /// Insert text immediately before a child, merging with the preceding
    /// text node when one exists. If `before` is None, insert at the end.
    pub fn insert_text_before(
        &mut self,
        parent: NodeId,
        before: Option<NodeId>,
        text: impl AsRef<str>,
    ) -> Result<NodeId, DomError> {
        let text = text.as_ref();

        let (position, previous) = {
            let parent_node = self
                .nodes
                .get(parent.0)
                .ok_or(DomError::InvalidNode(parent))?;

            if !matches!(
                parent_node.kind,
                NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
            ) {
                return Err(DomError::CannotContainChildren(parent));
            }

            let position = match before {
                Some(reference) => {
                    let reference_node = self
                        .nodes
                        .get(reference.0)
                        .ok_or(DomError::InvalidNode(reference))?;

                    if reference_node.parent != Some(parent) {
                        return Err(DomError::NotAChild(reference));
                    }

                    parent_node
                        .children
                        .iter()
                        .position(|id| *id == reference)
                        .ok_or(DomError::NotAChild(reference))?
                }
                None => parent_node.children.len(),
            };

            let previous = position
                .checked_sub(1)
                .and_then(|index| parent_node.children.get(index))
                .copied();

            (position, previous)
        };

        if let Some(previous) = previous {
            if let NodeKind::Text(existing) = &mut self.nodes[previous.0].kind {
                existing.push_str(text);
                return Ok(previous);
            }
        }

        let id = self.create_text(text);
        self.nodes[parent.0].children.insert(position, id);
        self.nodes[id.0].parent = Some(parent);

        Ok(id)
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

    /// Remove a child from its parent and clear its parent reference.
    pub fn remove_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let parent_node = self
            .nodes
            .get(parent.0)
            .ok_or(DomError::InvalidNode(parent))?;

        if !matches!(
            parent_node.kind,
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(DomError::CannotContainChildren(parent));
        }

        let child_node = self
            .nodes
            .get(child.0)
            .ok_or(DomError::InvalidNode(child))?;

        if child_node.parent != Some(parent) {
            return Err(DomError::NotAChild(child));
        }

        let position = parent_node
            .children
            .iter()
            .position(|id| *id == child)
            .ok_or(DomError::NotAChild(child))?;

        self.nodes[parent.0].children.remove(position);
        self.nodes[child.0].parent = None;
        self.clear_active_element_if_disconnected();

        Ok(())
    }

    /// Insert a node before a reference child, expanding DocumentFragments.
    ///
    /// All fragment children are validated before either tree is mutated.
    pub fn insert_node_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), DomError> {
        let (parent_kind, destination_children) = {
            let parent_node = self
                .nodes
                .get(parent.0)
                .ok_or(DomError::InvalidNode(parent))?;
            (parent_node.kind.clone(), parent_node.children.clone())
        };

        if !matches!(
            parent_kind,
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(DomError::CannotContainChildren(parent));
        }

        let child_kind = self
            .nodes
            .get(child.0)
            .ok_or(DomError::InvalidNode(child))?
            .kind
            .clone();

        match child_kind {
            NodeKind::Document => Err(DomError::DocumentCannotBeChild),

            NodeKind::DocumentFragment => {
                if parent == child {
                    return Err(DomError::Cycle);
                }

                let fragment_children = self.nodes[child.0].children.clone();

                let insertion_position = match before {
                    Some(reference) => {
                        let reference_node = self
                            .nodes
                            .get(reference.0)
                            .ok_or(DomError::InvalidNode(reference))?;

                        if reference_node.parent != Some(parent)
                            || !destination_children.contains(&reference)
                        {
                            return Err(DomError::NotAChild(reference));
                        }

                        destination_children
                            .iter()
                            .position(|id| *id == reference)
                            .ok_or(DomError::NotAChild(reference))?
                    }
                    None => destination_children.len(),
                };

                for fragment_child in &fragment_children {
                    let child_node = self
                        .nodes
                        .get(fragment_child.0)
                        .ok_or(DomError::InvalidNode(*fragment_child))?;

                    if child_node.parent != Some(child) {
                        return Err(DomError::NotAChild(*fragment_child));
                    }

                    if matches!(
                        child_node.kind,
                        NodeKind::Document | NodeKind::DocumentFragment
                    ) {
                        return Err(DomError::DocumentFragmentCannotBeChild);
                    }

                    let mut ancestor = Some(parent);
                    while let Some(current) = ancestor {
                        if current == *fragment_child {
                            return Err(DomError::Cycle);
                        }
                        ancestor = self.nodes[current.0].parent;
                    }
                }

                self.nodes[child.0].children.clear();

                for (offset, fragment_child) in fragment_children.into_iter().enumerate() {
                    self.nodes[parent.0]
                        .children
                        .insert(insertion_position + offset, fragment_child);
                    self.nodes[fragment_child.0].parent = Some(parent);
                }

                Ok(())
            }

            _ => self.move_child_before(parent, child, before),
        }
    }

    /// Move an existing node into `parent`, placing it immediately before
    /// `before`. When `before` is None, move it to the end of the children.
    ///
    /// The operation validates the destination and cycle constraints before
    /// detaching the node from its current parent.
    pub fn move_child_before(
        &mut self,
        parent: NodeId,
        child: NodeId,
        before: Option<NodeId>,
    ) -> Result<(), DomError> {
        let parent_node = self
            .nodes
            .get(parent.0)
            .ok_or(DomError::InvalidNode(parent))?;

        if !matches!(
            parent_node.kind,
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(DomError::CannotContainChildren(parent));
        }

        let destination_children = parent_node.children.clone();

        let child_node = self
            .nodes
            .get(child.0)
            .ok_or(DomError::InvalidNode(child))?;

        if matches!(child_node.kind, NodeKind::Document) {
            return Err(DomError::DocumentCannotBeChild);
        }

        if matches!(child_node.kind, NodeKind::DocumentFragment) {
            return Err(DomError::DocumentFragmentCannotBeChild);
        }

        let old_parent = child_node.parent;

        if let Some(reference) = before {
            let reference_node = self
                .nodes
                .get(reference.0)
                .ok_or(DomError::InvalidNode(reference))?;

            if reference_node.parent != Some(parent) || !destination_children.contains(&reference) {
                return Err(DomError::NotAChild(reference));
            }

            // Inserting a node immediately before itself changes nothing.
            if reference == child && old_parent == Some(parent) {
                return Ok(());
            }
        }

        // A node cannot be moved into itself or one of its descendants.
        let mut ancestor = Some(parent);

        while let Some(current) = ancestor {
            if current == child {
                return Err(DomError::Cycle);
            }

            ancestor = self.nodes[current.0].parent;
        }

        // Verify that the current parent really contains the child.
        let old_position = if let Some(old_parent) = old_parent {
            Some(
                self.nodes
                    .get(old_parent.0)
                    .ok_or(DomError::InvalidNode(old_parent))?
                    .children
                    .iter()
                    .position(|id| *id == child)
                    .ok_or(DomError::NotAChild(child))?,
            )
        } else {
            None
        };

        // Calculate the insertion position before detaching the child.
        let mut insertion_position = match before {
            Some(reference) => destination_children
                .iter()
                .position(|id| *id == reference)
                .ok_or(DomError::NotAChild(reference))?,
            None => destination_children.len(),
        };

        // Removing an earlier sibling shifts the destination index left.
        if old_parent == Some(parent)
            && old_position.is_some_and(|position| position < insertion_position)
        {
            insertion_position -= 1;
        }

        // Detach from the current parent, if any.
        if let (Some(old_parent), Some(old_position)) = (old_parent, old_position) {
            self.nodes[old_parent.0].children.remove(old_position);
        }

        // Insert into the destination and update ownership.
        self.nodes[parent.0]
            .children
            .insert(insertion_position, child);

        self.nodes[child.0].parent = Some(parent);
        self.clear_active_element_if_disconnected();

        Ok(())
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) -> Result<(), DomError> {
        let parent_node = self
            .nodes
            .get(parent.0)
            .ok_or(DomError::InvalidNode(parent))?;

        if !matches!(
            parent_node.kind,
            NodeKind::Document | NodeKind::DocumentFragment | NodeKind::Element(_)
        ) {
            return Err(DomError::CannotContainChildren(parent));
        }

        let child_node = self
            .nodes
            .get(child.0)
            .ok_or(DomError::InvalidNode(child))?;

        if matches!(child_node.kind, NodeKind::Document) {
            return Err(DomError::DocumentCannotBeChild);
        }

        if matches!(child_node.kind, NodeKind::DocumentFragment) {
            return Err(DomError::DocumentFragmentCannotBeChild);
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

    #[test]
    fn active_element_tracks_connected_elements() {
        let mut document = Document::new();

        let html = document.create_element("html", vec![]);
        let body = document.create_element("body", vec![]);
        let first = document.create_element("input", vec![]);
        let second = document.create_element("button", vec![]);

        document.append_child(document.root(), html).unwrap();
        document.append_child(html, body).unwrap();
        document.append_child(body, first).unwrap();
        document.append_child(body, second).unwrap();

        assert_eq!(document.active_element(), None);
        assert_eq!(document.set_active_element(first), Ok(None));
        assert_eq!(document.active_element(), Some(first));
        assert_eq!(document.set_active_element(second), Ok(Some(first)));
        assert_eq!(document.active_element(), Some(second));
        assert_eq!(document.clear_active_element(), Some(second));
        assert_eq!(document.active_element(), None);
    }

    #[test]
    fn active_element_rejects_detached_and_non_element_nodes() {
        let mut document = Document::new();

        let detached = document.create_element("button", vec![]);
        let text = document.create_text("not an element");

        assert_eq!(
            document.set_active_element(detached),
            Err(DomError::NotConnected(detached)),
        );
        assert_eq!(
            document.set_active_element(text),
            Err(DomError::NotElement(text)),
        );

        let body = document.create_element("body", vec![]);
        document.append_child(document.root(), body).unwrap();

        assert_eq!(document.set_active_element(body), Ok(None),);
    }

    #[test]
    fn removing_focused_subtree_clears_active_element() {
        let mut document = Document::new();

        let html = document.create_element("html", vec![]);
        let body = document.create_element("body", vec![]);
        let container = document.create_element("div", vec![]);
        let button = document.create_element("button", vec![]);

        document.append_child(document.root(), html).unwrap();
        document.append_child(html, body).unwrap();
        document.append_child(body, container).unwrap();
        document.append_child(container, button).unwrap();
        document.set_active_element(button).unwrap();

        document.remove_child(body, container).unwrap();

        assert_eq!(document.active_element(), None);
    }

    #[test]
    fn moving_focused_element_within_document_preserves_focus() {
        let mut document = Document::new();

        let html = document.create_element("html", vec![]);
        let body = document.create_element("body", vec![]);
        let left = document.create_element("div", vec![]);
        let right = document.create_element("div", vec![]);
        let button = document.create_element("button", vec![]);

        document.append_child(document.root(), html).unwrap();
        document.append_child(html, body).unwrap();
        document.append_child(body, left).unwrap();
        document.append_child(body, right).unwrap();
        document.append_child(left, button).unwrap();
        document.set_active_element(button).unwrap();

        document.move_child_before(right, button, None).unwrap();

        assert_eq!(document.active_element(), Some(button));
        assert!(document.is_connected(button));
    }

    #[test]
    fn moving_focused_subtree_out_of_document_clears_focus() {
        let mut document = Document::new();

        let html = document.create_element("html", vec![]);
        let body = document.create_element("body", vec![]);
        let container = document.create_element("div", vec![]);
        let button = document.create_element("button", vec![]);
        let detached_parent = document.create_element("section", vec![]);

        document.append_child(document.root(), html).unwrap();
        document.append_child(html, body).unwrap();
        document.append_child(body, container).unwrap();
        document.append_child(container, button).unwrap();
        document.set_active_element(button).unwrap();

        document
            .move_child_before(detached_parent, container, None)
            .unwrap();

        assert_eq!(document.active_element(), None);
        assert!(!document.is_connected(button));
    }
}
