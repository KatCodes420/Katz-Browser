//! Browser-owned resource broker and document-context authority.
//!
//! Each registry is scoped to one renderer connection. Renderer requests must
//! present a context identifier issued by the browser for that connection.

#![forbid(unsafe_code)]

use std::{collections::HashMap, fmt};

use katz_core::{
    ScriptResourceCredentialsMode, ScriptResourceFetchOptions, ScriptResourceRequest,
    ScriptResourceRequestMode,
};
use katz_ipc::{IpcMessage, IpcMessageKind, ResourceFetchMode};

use url::Url;

mod resource_manager;
pub use resource_manager::*;

/// Maximum number of provisional and committed contexts in one registry.
pub const MAX_DOCUMENT_CONTEXTS: usize = 8;

/// Opaque, browser-generated identifier for one document navigation.
///
/// The identifier is a capability lookup key, not an origin. Its debug
/// representation deliberately does not reveal the underlying bytes.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct DocumentContextId([u8; 16]);

impl DocumentContextId {
    /// Construct an identifier from its IPC representation.
    ///
    /// The all-zero value is reserved and never issued by the broker.
    pub fn from_bytes(bytes: [u8; 16]) -> Option<Self> {
        (!bytes.iter().all(|byte| *byte == 0)).then_some(Self(bytes))
    }

    /// Return the identifier bytes for encoding in a trusted IPC message.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for DocumentContextId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DocumentContextId(REDACTED)")
    }
}

/// Lifecycle state of a registered document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentContextState {
    /// Candidate navigation; parser and deferred resource requests are allowed.
    Provisional,
    /// Navigation committed; asynchronous resource requests remain allowed.
    Committed,
}

/// Browser-side errors from document-context management.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrokerError {
    InvalidDocumentUrl(String),
    RandomSourceUnavailable,
    IdentifierGenerationFailed,
    InvalidRegistryCapacity,
    ContextCapacityExceeded,
    UnknownDocumentContext,
    ContextNotProvisional,
    InvalidIpcMessage(String),
    UnexpectedMessageKind,
    InvalidResourceUrl(String),
}

impl fmt::Display for BrokerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDocumentUrl(detail) => {
                write!(formatter, "Invalid document URL: {detail}")
            }
            Self::RandomSourceUnavailable => {
                formatter.write_str("Operating-system random source is unavailable")
            }
            Self::IdentifierGenerationFailed => {
                formatter.write_str("Could not generate a unique document context identifier")
            }
            Self::InvalidRegistryCapacity => {
                formatter.write_str("Document context registry capacity is invalid")
            }
            Self::ContextCapacityExceeded => {
                formatter.write_str("Document context registry is full")
            }
            Self::UnknownDocumentContext => {
                formatter.write_str("Unknown or revoked document context")
            }
            Self::ContextNotProvisional => {
                formatter.write_str("Document context is not provisional")
            }
            Self::InvalidIpcMessage(detail) => {
                write!(formatter, "Invalid renderer IPC message: {detail}")
            }
            Self::UnexpectedMessageKind => {
                formatter.write_str("IPC message is not a resource request")
            }
            Self::InvalidResourceUrl(detail) => {
                write!(formatter, "Invalid resource URL: {detail}")
            }
        }
    }
}

impl std::error::Error for BrokerError {}

#[derive(Clone, Debug)]
struct DocumentContextRecord {
    document_url: Url,
    origin: String,
    state: DocumentContextState,
}

/// Validated browser-owned context information for one resource request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizedDocumentContext {
    id: DocumentContextId,
    document_url: Url,
    origin: String,
    state: DocumentContextState,
}

impl AuthorizedDocumentContext {
    pub fn id(&self) -> DocumentContextId {
        self.id
    }

    pub fn document_url(&self) -> &Url {
        &self.document_url
    }

    /// Serialized origin derived by the browser from the validated URL.
    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn state(&self) -> DocumentContextState {
        self.state
    }
}

/// A resource request after browser-side document and URL authorization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizedResourceRequest {
    pub request_id: u64,
    pub document: AuthorizedDocumentContext,
    pub request: ScriptResourceRequest,
    pub options: ScriptResourceFetchOptions,
}

/// Document authority for one renderer connection.
///
/// A context identifier from another registry is not recognized. Callers must
/// create contexts here rather than accepting renderer-selected identifiers.
#[derive(Debug)]
pub struct DocumentContextRegistry {
    contexts: HashMap<DocumentContextId, DocumentContextRecord>,
    capacity: usize,
}

impl Default for DocumentContextRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentContextRegistry {
    pub fn new() -> Self {
        Self {
            contexts: HashMap::new(),
            capacity: MAX_DOCUMENT_CONTEXTS,
        }
    }

    /// Construct a registry with a smaller test or deployment limit.
    pub fn with_capacity(capacity: usize) -> Result<Self, BrokerError> {
        if capacity == 0 || capacity > MAX_DOCUMENT_CONTEXTS {
            return Err(BrokerError::InvalidRegistryCapacity);
        }

        Ok(Self {
            contexts: HashMap::new(),
            capacity,
        })
    }

    /// Register a provisional context for a validated final document URL.
    ///
    /// Fragments are removed because they do not identify a separate
    /// network document. Credentials and non-HTTP(S) URLs are rejected.
    pub fn begin_navigation(
        &mut self,
        final_document_url: &Url,
    ) -> Result<DocumentContextId, BrokerError> {
        if !matches!(final_document_url.scheme(), "http" | "https") {
            return Err(BrokerError::InvalidDocumentUrl(
                "only HTTP and HTTPS documents are supported".to_owned(),
            ));
        }

        if final_document_url.host_str().is_none()
            || !final_document_url.username().is_empty()
            || final_document_url.password().is_some()
        {
            return Err(BrokerError::InvalidDocumentUrl(
                "document URL has an invalid host or embedded credentials".to_owned(),
            ));
        }

        if self.contexts.len() >= self.capacity {
            return Err(BrokerError::ContextCapacityExceeded);
        }

        let mut document_url = final_document_url.clone();
        document_url.set_fragment(None);

        let origin = document_url.origin().ascii_serialization();
        if origin == "null" {
            return Err(BrokerError::InvalidDocumentUrl(
                "document URL does not have a tuple origin".to_owned(),
            ));
        }

        // Generate a nonzero, collision-checked identifier using the
        // operating-system random source.
        for _ in 0..8 {
            let mut bytes = [0u8; 16];
            getrandom::fill(&mut bytes).map_err(|_| BrokerError::RandomSourceUnavailable)?;

            let Some(id) = DocumentContextId::from_bytes(bytes) else {
                continue;
            };

            if self.contexts.contains_key(&id) {
                continue;
            }

            self.contexts.insert(
                id,
                DocumentContextRecord {
                    document_url,
                    origin,
                    state: DocumentContextState::Provisional,
                },
            );

            return Ok(id);
        }

        Err(BrokerError::IdentifierGenerationFailed)
    }

    /// Commit a provisional navigation.
    ///
    /// Any previously committed context is removed and returned so the caller
    /// can cancel its outstanding resource requests.
    pub fn commit_navigation(
        &mut self,
        id: DocumentContextId,
    ) -> Result<Option<DocumentContextId>, BrokerError> {
        match self.contexts.get(&id) {
            Some(record) if record.state == DocumentContextState::Provisional => {}
            Some(_) => return Err(BrokerError::ContextNotProvisional),
            None => return Err(BrokerError::UnknownDocumentContext),
        }

        let previous = self.contexts.iter().find_map(|(other_id, record)| {
            (*other_id != id && record.state == DocumentContextState::Committed)
                .then_some(*other_id)
        });

        if let Some(previous_id) = previous {
            self.contexts.remove(&previous_id);
        }

        let record = self
            .contexts
            .get_mut(&id)
            .ok_or(BrokerError::UnknownDocumentContext)?;
        record.state = DocumentContextState::Committed;

        Ok(previous)
    }

    /// Revoke a provisional or committed context.
    ///
    /// The caller must also cancel all outstanding requests associated with
    /// the returned context identifier. Repeated revocation is harmless.
    pub fn revoke(&mut self, id: DocumentContextId) -> bool {
        self.contexts.remove(&id).is_some()
    }

    /// Revoke every context, for example when its renderer connection closes.
    pub fn revoke_all(&mut self) -> Vec<DocumentContextId> {
        self.contexts.drain().map(|(id, _)| id).collect()
    }

    /// Authorize a resource request and return browser-derived URL and origin.
    ///
    /// Both provisional and committed documents may request resources.
    pub fn authorize_request(
        &self,
        id: DocumentContextId,
    ) -> Result<AuthorizedDocumentContext, BrokerError> {
        let record = self
            .contexts
            .get(&id)
            .ok_or(BrokerError::UnknownDocumentContext)?;

        Ok(AuthorizedDocumentContext {
            id,
            document_url: record.document_url.clone(),
            origin: record.origin.clone(),
            state: record.state,
        })
    }

    /// Authorize an untrusted renderer resource request.
    ///
    /// The document origin is always derived from the browser-owned registry.
    /// Renderer-supplied URLs are used only as resolution inputs.
    pub fn authorize_ipc_resource_request(
        &self,
        message: &IpcMessage,
    ) -> Result<AuthorizedResourceRequest, BrokerError> {
        message
            .validate()
            .map_err(|error| BrokerError::InvalidIpcMessage(error.to_string()))?;

        let IpcMessageKind::ResourceRequest {
            document_context_id,
            src,
            base_url,
            mode,
            credentials_mode: _,
            max_bytes,
        } = &message.kind
        else {
            return Err(BrokerError::UnexpectedMessageKind);
        };

        let context_id = DocumentContextId::from_bytes(*document_context_id)
            .ok_or(BrokerError::UnknownDocumentContext)?;
        let document = self.authorize_request(context_id)?;

        let base = match base_url {
            Some(value) => Url::parse(value)
                .map_err(|error| BrokerError::InvalidResourceUrl(error.to_string()))?,
            None => document.document_url().clone(),
        };
        validate_resource_url(&base, "base URL")?;

        let mut destination = base
            .join(src)
            .map_err(|error| BrokerError::InvalidResourceUrl(error.to_string()))?;
        validate_resource_url(&destination, "resource destination")?;
        destination.set_fragment(None);

        let mode = match mode {
            ResourceFetchMode::NoCors => ScriptResourceRequestMode::NoCors,
            ResourceFetchMode::Cors => ScriptResourceRequestMode::Cors,
        };
        // Renderer-provided credential intent is untrusted. Until a
        // browser-owned per-document policy explicitly authorizes broader
        // access, resource requests use SameOrigin credentials only.
        let credentials_mode = ScriptResourceCredentialsMode::SameOrigin;

        Ok(AuthorizedResourceRequest {
            request_id: message.request_id,
            document: document.clone(),
            request: ScriptResourceRequest {
                src: destination.to_string(),
                origin: document.origin().to_owned(),
                base_url: None,
                max_bytes: *max_bytes as usize,
            },
            options: ScriptResourceFetchOptions {
                mode,
                credentials_mode,
            },
        })
    }

    pub fn len(&self) -> usize {
        self.contexts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }
}

fn validate_resource_url(url: &Url, label: &str) -> Result<(), BrokerError> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(BrokerError::InvalidResourceUrl(format!(
            "{label} must be an HTTP(S) URL without embedded credentials"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod document_context_tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    #[test]
    fn creates_random_nonzero_context_identifiers() {
        let mut registry = DocumentContextRegistry::new();

        let first = registry
            .begin_navigation(&url("https://example.test/one"))
            .unwrap();
        let second = registry
            .begin_navigation(&url("https://example.test/two"))
            .unwrap();

        assert_ne!(first, second);
        assert!(first.as_bytes().iter().any(|byte| *byte != 0));
        assert!(second.as_bytes().iter().any(|byte| *byte != 0));
        assert!(format!("{first:?}").contains("REDACTED"));
    }

    #[test]
    fn derives_origin_and_removes_fragment_from_document_url() {
        let mut registry = DocumentContextRegistry::new();

        let id = registry
            .begin_navigation(&url("https://example.test:8443/path?q=1#section"))
            .unwrap();

        let context = registry.authorize_request(id).unwrap();

        assert_eq!(context.origin(), "https://example.test:8443");
        assert_eq!(
            context.document_url().as_str(),
            "https://example.test:8443/path?q=1"
        );
        assert_eq!(context.state(), DocumentContextState::Provisional);
    }

    #[test]
    fn rejects_non_http_schemes_and_embedded_credentials() {
        let mut registry = DocumentContextRegistry::new();

        for value in [
            "file:///etc/passwd",
            "data:text/html,unsafe",
            "javascript:alert(1)",
            "https://user:password@example.test/",
        ] {
            let error = registry.begin_navigation(&url(value)).unwrap_err();
            assert!(
                matches!(error, BrokerError::InvalidDocumentUrl(_)),
                "unexpected error for {value}: {error:?}"
            );
        }

        assert!(registry.is_empty());
    }

    #[test]
    fn successful_commit_replaces_and_revokes_previous_context() {
        let mut registry = DocumentContextRegistry::new();

        let first = registry
            .begin_navigation(&url("https://first.example.test/index.html"))
            .unwrap();
        assert_eq!(registry.commit_navigation(first).unwrap(), None);

        let second = registry
            .begin_navigation(&url("https://second.example.test/index.html"))
            .unwrap();

        assert_eq!(registry.commit_navigation(second).unwrap(), Some(first));

        assert_eq!(
            registry.authorize_request(first),
            Err(BrokerError::UnknownDocumentContext)
        );

        let active = registry.authorize_request(second).unwrap();
        assert_eq!(active.state(), DocumentContextState::Committed);
        assert_eq!(active.origin(), "https://second.example.test");
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn failed_candidate_revocation_preserves_previous_committed_context() {
        let mut registry = DocumentContextRegistry::new();

        let previous = registry
            .begin_navigation(&url("https://example.test/previous"))
            .unwrap();
        registry.commit_navigation(previous).unwrap();

        let candidate = registry
            .begin_navigation(&url("https://example.test/candidate"))
            .unwrap();

        assert!(registry.revoke(candidate));

        let active = registry.authorize_request(previous).unwrap();
        assert_eq!(active.state(), DocumentContextState::Committed);
        assert_eq!(
            active.document_url().as_str(),
            "https://example.test/previous"
        );
        assert_eq!(
            registry.authorize_request(candidate),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn provisional_context_can_authorize_parser_resource_requests() {
        let mut registry = DocumentContextRegistry::new();

        let id = registry
            .begin_navigation(&url("https://example.test/index.html"))
            .unwrap();

        let context = registry.authorize_request(id).unwrap();

        assert_eq!(context.state(), DocumentContextState::Provisional);
        assert_eq!(context.origin(), "https://example.test");
    }

    #[test]
    fn cannot_commit_a_context_more_than_once() {
        let mut registry = DocumentContextRegistry::new();

        let id = registry
            .begin_navigation(&url("https://example.test/"))
            .unwrap();

        registry.commit_navigation(id).unwrap();

        assert_eq!(
            registry.commit_navigation(id),
            Err(BrokerError::ContextNotProvisional)
        );
    }

    #[test]
    fn revoked_context_cannot_authorize_late_requests() {
        let mut registry = DocumentContextRegistry::new();

        let id = registry
            .begin_navigation(&url("https://example.test/"))
            .unwrap();

        assert!(registry.revoke(id));
        assert!(!registry.revoke(id));

        assert_eq!(
            registry.authorize_request(id),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn registries_do_not_share_document_authority() {
        let mut first_registry = DocumentContextRegistry::new();
        let second_registry = DocumentContextRegistry::new();

        let id = first_registry
            .begin_navigation(&url("https://example.test/"))
            .unwrap();

        assert!(first_registry.authorize_request(id).is_ok());
        assert_eq!(
            second_registry.authorize_request(id),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn enforces_registry_capacity() {
        let mut registry = DocumentContextRegistry::with_capacity(1).unwrap();

        registry
            .begin_navigation(&url("https://example.test/first"))
            .unwrap();

        assert_eq!(
            registry.begin_navigation(&url("https://example.test/second")),
            Err(BrokerError::ContextCapacityExceeded)
        );

        assert_eq!(
            DocumentContextRegistry::with_capacity(0).err(),
            Some(BrokerError::InvalidRegistryCapacity)
        );
        assert_eq!(
            DocumentContextRegistry::with_capacity(MAX_DOCUMENT_CONTEXTS + 1).err(),
            Some(BrokerError::InvalidRegistryCapacity)
        );
    }

    #[test]
    fn revoke_all_invalidates_every_context() {
        let mut registry = DocumentContextRegistry::new();

        let first = registry
            .begin_navigation(&url("https://one.example.test/"))
            .unwrap();
        let second = registry
            .begin_navigation(&url("https://two.example.test/"))
            .unwrap();

        let revoked = registry.revoke_all();

        assert_eq!(revoked.len(), 2);
        assert!(revoked.contains(&first));
        assert!(revoked.contains(&second));
        assert!(registry.is_empty());
        assert_eq!(
            registry.authorize_request(first),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn rejects_the_reserved_zero_identifier() {
        assert!(DocumentContextId::from_bytes([0; 16]).is_none());

        let id = DocumentContextId::from_bytes([1; 16]).unwrap();
        assert_eq!(id.as_bytes(), &[1; 16]);
    }
}

#[cfg(test)]
mod resource_authorization_tests {
    use super::*;
    use katz_ipc::{
        IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind, ResourceCredentialsMode,
        ResourceFetchMode,
    };

    fn url(value: &str) -> Url {
        Url::parse(value).unwrap()
    }

    fn register_document(registry: &mut DocumentContextRegistry) -> DocumentContextId {
        let id = registry
            .begin_navigation(&url("https://example.test/app/index.html#section"))
            .unwrap();
        registry.commit_navigation(id).unwrap();
        id
    }

    fn request_message(
        id: DocumentContextId,
        src: &str,
        base_url: Option<&str>,
        mode: ResourceFetchMode,
        credentials_mode: ResourceCredentialsMode,
    ) -> IpcMessage {
        IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 42,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *id.as_bytes(),
                src: src.to_owned(),
                base_url: base_url.map(str::to_owned),
                mode,
                credentials_mode,
                max_bytes: 4096,
            },
        }
    }

    #[test]
    fn resolves_relative_resource_against_registered_document_url() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let message = request_message(
            id,
            "../scripts/app.js",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        let authorized = registry.authorize_ipc_resource_request(&message).unwrap();

        assert_eq!(authorized.request_id, 42);
        assert_eq!(
            authorized.request.src,
            "https://example.test/scripts/app.js"
        );
        assert_eq!(authorized.request.base_url, None);
        assert_eq!(authorized.request.origin, "https://example.test");
        assert_eq!(authorized.request.max_bytes, 4096);
    }

    #[test]
    fn renderer_base_url_cannot_override_document_origin() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let message = request_message(
            id,
            "bundle.js",
            Some("https://cdn.example.test/assets/"),
            ResourceFetchMode::Cors,
            ResourceCredentialsMode::Include,
        );

        let authorized = registry.authorize_ipc_resource_request(&message).unwrap();

        assert_eq!(
            authorized.request.src,
            "https://cdn.example.test/assets/bundle.js"
        );
        assert_eq!(
            authorized.request.origin, "https://example.test",
            "origin must come from the browser-owned document context"
        );
        assert_eq!(authorized.options.mode, ScriptResourceRequestMode::Cors);
        assert_eq!(
            authorized.options.credentials_mode,
            ScriptResourceCredentialsMode::SameOrigin,
            "renderer input must not grant cross-origin credentials"
        );
    }

    #[test]
    fn preserves_no_cors_and_same_origin_fetch_options() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let message = request_message(
            id,
            "/font.woff",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        let authorized = registry.authorize_ipc_resource_request(&message).unwrap();

        assert_eq!(authorized.options.mode, ScriptResourceRequestMode::NoCors);
        assert_eq!(
            authorized.options.credentials_mode,
            ScriptResourceCredentialsMode::SameOrigin
        );
    }

    #[test]
    fn rejects_revoked_document_context_before_authorization() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);
        assert!(registry.revoke(id));

        let message = request_message(
            id,
            "/app.js",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        assert_eq!(
            registry.authorize_ipc_resource_request(&message),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn rejects_context_from_another_renderer_registry() {
        let mut owner = DocumentContextRegistry::new();
        let other_renderer = DocumentContextRegistry::new();
        let id = register_document(&mut owner);

        let message = request_message(
            id,
            "/app.js",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        assert_eq!(
            other_renderer.authorize_ipc_resource_request(&message),
            Err(BrokerError::UnknownDocumentContext)
        );
    }

    #[test]
    fn rejects_non_resource_messages() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 1,
            kind: IpcMessageKind::BrowserReady,
        };

        // A valid document context does not make another message type
        // acceptable as a resource request.
        let _ = id;
        assert_eq!(
            registry.authorize_ipc_resource_request(&message),
            Err(BrokerError::UnexpectedMessageKind)
        );
    }

    #[test]
    fn rejects_unsupported_protocol_versions() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);
        let mut message = request_message(
            id,
            "/app.js",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        message.protocol_version = IPC_PROTOCOL_VERSION + 1;

        assert!(matches!(
            registry.authorize_ipc_resource_request(&message),
            Err(BrokerError::InvalidIpcMessage(_))
        ));
    }

    #[test]
    fn rejects_unsafe_resource_destination_schemes() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        for src in [
            "file:///etc/passwd",
            "data:text/javascript,alert(1)",
            "javascript:alert(1)",
        ] {
            let message = request_message(
                id,
                src,
                None,
                ResourceFetchMode::NoCors,
                ResourceCredentialsMode::SameOrigin,
            );

            assert!(
                matches!(
                    registry.authorize_ipc_resource_request(&message),
                    Err(BrokerError::InvalidResourceUrl(_))
                ),
                "unsafe destination was accepted: {src}"
            );
        }
    }

    #[test]
    fn rejects_base_urls_with_embedded_credentials() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let message = request_message(
            id,
            "app.js",
            Some("https://user:password@cdn.example.test/"),
            ResourceFetchMode::Cors,
            ResourceCredentialsMode::SameOrigin,
        );

        assert!(matches!(
            registry.authorize_ipc_resource_request(&message),
            Err(BrokerError::InvalidResourceUrl(_))
        ));
    }

    #[test]
    fn rejects_zero_context_and_invalid_request_fields() {
        let mut registry = DocumentContextRegistry::new();
        let id = register_document(&mut registry);

        let mut message = request_message(
            id,
            "/app.js",
            None,
            ResourceFetchMode::NoCors,
            ResourceCredentialsMode::SameOrigin,
        );

        if let IpcMessageKind::ResourceRequest {
            document_context_id,
            ..
        } = &mut message.kind
        {
            *document_context_id = [0; 16];
        }

        assert!(matches!(
            registry.authorize_ipc_resource_request(&message),
            Err(BrokerError::InvalidIpcMessage(_))
        ));
    }
}
