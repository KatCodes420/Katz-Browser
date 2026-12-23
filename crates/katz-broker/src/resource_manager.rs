//! Bounded resource request lifecycle and IPC response delivery.

use std::{
    collections::{HashMap, VecDeque},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError},
};

use katz_core::ScriptResourceError;
use katz_ipc::{
    IPC_PROTOCOL_VERSION, IpcMessage, IpcMessageKind, MAX_IPC_DOCUMENT_BODY_BYTES,
    MAX_IPC_RESOURCE_BODY_BYTES, MAX_IPC_RESOURCE_CHUNK_BYTES, MAX_IPC_RESOURCE_ERROR_BYTES,
    ResourceErrorKind,
};
use katz_net::{BinaryResourceLoadOutcome, BinaryResourceRequestHandle, KatzNetworkLoader};
use url::Url;

use crate::{BrokerError, DocumentContextId, DocumentContextRegistry};

/// Maximum outstanding requests owned by one renderer connection.
pub const MAX_PENDING_RESOURCE_REQUESTS: usize = 16;

/// Maximum outstanding requests belonging to one document.
pub const MAX_PENDING_RESOURCES_PER_DOCUMENT: usize = 8;

/// Bounded queue for network completions awaiting browser-thread processing.
pub const RESOURCE_COMPLETION_QUEUE_CAPACITY: usize = 4;

/// Recently completed IDs retained to make a racing cancellation idempotent.
const MAX_RECENTLY_COMPLETED_RESOURCE_REQUESTS: usize = 64;

struct PendingResourceRequest {
    document_context_id: DocumentContextId,
    handle: BinaryResourceRequestHandle,
    cancelled: bool,
    cancel_ack_sent: bool,
    completion_collected: bool,
}

struct NetworkCompletion {
    request_id: u64,
    document_context_id: DocumentContextId,
    outcome: BinaryResourceLoadOutcome,
}

/// A complete, contiguous sequence of IPC messages for one resource request.
///
/// The transport writer must write every message in order, without interleaving
/// another resource response. It must call `complete_response_delivery` only
/// after every message has been written successfully.
#[derive(Debug)]
pub struct ResourceResponseBatch {
    pub request_id: u64,
    pub messages: Vec<IpcMessage>,
}

/// A fetched top-level document awaiting renderer parsing and commit.
///
/// The context remains provisional until the renderer explicitly confirms
/// that its document is ready to commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NavigationDocument {
    pub context_id: DocumentContextId,
    pub final_url: Url,
    pub content_type: String,
    /// HTML decoded by the browser-side network loader as strict UTF-8 text.
    pub body: String,
}

/// Errors returned by the browser-side resource manager.
#[derive(Debug)]
pub enum ResourceManagerError {
    Authorization(BrokerError),
    Network(ScriptResourceError),
    InvalidMessage(String),
    UnexpectedMessageKind,
    DuplicateRequestId,
    RequestLimitExceeded,
    DocumentRequestLimitExceeded,
    UnknownResourceRequest,
    RequestContextMismatch,
    RequestAlreadyCompleted,
    ResponseNotReady,
}

impl std::fmt::Display for ResourceManagerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authorization(error) => write!(formatter, "Authorization failed: {error}"),
            Self::Network(error) => write!(formatter, "Network submission failed: {error:?}"),
            Self::InvalidMessage(detail) => write!(formatter, "Invalid IPC message: {detail}"),
            Self::UnexpectedMessageKind => {
                formatter.write_str("Unexpected IPC message for resource manager")
            }
            Self::DuplicateRequestId => {
                formatter.write_str("Resource request ID is already in use")
            }
            Self::RequestLimitExceeded => {
                formatter.write_str("Renderer resource request limit exceeded")
            }
            Self::DocumentRequestLimitExceeded => {
                formatter.write_str("Document resource request limit exceeded")
            }
            Self::UnknownResourceRequest => formatter.write_str("Unknown resource request"),
            Self::RequestContextMismatch => {
                formatter.write_str("Resource request document context mismatch")
            }
            Self::RequestAlreadyCompleted => {
                formatter.write_str("Resource request completed before cancellation")
            }
            Self::ResponseNotReady => {
                formatter.write_str("Resource response has not been collected")
            }
        }
    }
}

impl std::error::Error for ResourceManagerError {}

impl From<BrokerError> for ResourceManagerError {
    fn from(error: BrokerError) -> Self {
        Self::Authorization(error)
    }
}

/// Resource manager scoped to one renderer connection.
///
/// This object is intended to be owned and called from the browser's IPC
/// owner thread. Network completion callbacks only enqueue bounded events.
pub struct ResourceManager {
    network: KatzNetworkLoader,
    contexts: DocumentContextRegistry,
    pending: HashMap<u64, PendingResourceRequest>,
    /// Highest resource request ID accepted on this renderer connection.
    last_request_id: u64,
    recently_completed: HashMap<u64, DocumentContextId>,
    recently_completed_order: VecDeque<u64>,
    completion_sender: SyncSender<NetworkCompletion>,
    completion_receiver: Receiver<NetworkCompletion>,
}

impl ResourceManager {
    pub fn new(network: KatzNetworkLoader) -> Self {
        let (completion_sender, completion_receiver) =
            mpsc::sync_channel(RESOURCE_COMPLETION_QUEUE_CAPACITY);

        Self {
            network,
            contexts: DocumentContextRegistry::new(),
            pending: HashMap::new(),
            last_request_id: 0,
            recently_completed: HashMap::new(),
            recently_completed_order: VecDeque::new(),
            completion_sender,
            completion_receiver,
        }
    }

    /// Fetch a top-level document through the browser-owned network loader.
    ///
    /// Redirects and navigation credentials are handled by KatzNetworkLoader.
    /// The final URL is registered as a provisional document context only
    /// after the fetch and decoded-body size checks succeed.
    ///
    /// This does not commit the navigation. The caller must transfer the
    /// document to the renderer and wait for its ready-to-commit message.
    pub fn fetch_navigation_document(
        &mut self,
        requested_url: &Url,
    ) -> Result<NavigationDocument, ResourceManagerError> {
        let response = self
            .network
            .load_document(requested_url)
            .map_err(ResourceManagerError::Network)?;

        let media_type = response
            .content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();

        if !media_type.eq_ignore_ascii_case("text/html") {
            return Err(ResourceManagerError::Network(ScriptResourceError::Blocked(
                "navigation response is not an HTML document".to_owned(),
            )));
        }

        if response.body.len() > MAX_IPC_DOCUMENT_BODY_BYTES {
            return Err(ResourceManagerError::Network(
                ScriptResourceError::TooLarge {
                    limit: MAX_IPC_DOCUMENT_BODY_BYTES,
                },
            ));
        }

        let final_url = response.final_url.as_deref().ok_or_else(|| {
            ResourceManagerError::Network(ScriptResourceError::Failed(
                "navigation response did not include its final URL".to_owned(),
            ))
        })?;

        let final_url = Url::parse(final_url).map_err(|error| {
            ResourceManagerError::Network(ScriptResourceError::InvalidUrl(format!(
                "invalid final navigation URL: {error}"
            )))
        })?;

        let context_id = self.begin_navigation(&final_url)?;

        Ok(NavigationDocument {
            context_id,
            final_url,
            content_type: response.content_type,
            body: response.body,
        })
    }

    /// Register a provisional context for a candidate navigation.
    pub fn begin_navigation(
        &mut self,
        final_document_url: &url::Url,
    ) -> Result<DocumentContextId, BrokerError> {
        self.contexts.begin_navigation(final_document_url)
    }

    /// Commit a navigation and cancel work owned by the previous document.
    pub fn commit_navigation(
        &mut self,
        id: DocumentContextId,
    ) -> Result<Option<DocumentContextId>, BrokerError> {
        let previous = self.contexts.commit_navigation(id)?;

        if let Some(previous_id) = previous {
            self.cancel_context_requests(previous_id);
        }

        Ok(previous)
    }

    /// Abort a provisional navigation and cancel its outstanding requests.
    pub fn abort_navigation(&mut self, id: DocumentContextId) -> bool {
        self.cancel_context_requests(id);
        self.contexts.revoke(id)
    }

    /// Handle one renderer-originated resource request.
    ///
    /// The request is authorized before it is submitted to the network pool.
    /// The browser derives the document origin from its registry.
    pub fn handle_resource_request(
        &mut self,
        message: &IpcMessage,
    ) -> Result<(), ResourceManagerError> {
        let authorized = self.contexts.authorize_ipc_resource_request(message)?;

        // Renderer request IDs are allocated monotonically and written through
        // one serialized IPC writer. Enforce that property here so replay
        // protection does not depend on the bounded completion-history window.
        if authorized.request_id <= self.last_request_id
            || self.pending.contains_key(&authorized.request_id)
            || self.recently_completed.contains_key(&authorized.request_id)
        {
            return Err(ResourceManagerError::DuplicateRequestId);
        }
        self.last_request_id = authorized.request_id;

        if self.pending.len() >= MAX_PENDING_RESOURCE_REQUESTS {
            return Err(ResourceManagerError::RequestLimitExceeded);
        }

        let document_context_id = authorized.document.id();

        let document_pending = self
            .pending
            .values()
            .filter(|request| request.document_context_id == document_context_id)
            .count();

        if document_pending >= MAX_PENDING_RESOURCES_PER_DOCUMENT {
            return Err(ResourceManagerError::DocumentRequestLimitExceeded);
        }

        let request_id = authorized.request_id;
        let completion_sender = self.completion_sender.clone();

        let handle = self
            .network
            .start_load_binary_resource_cancellable(
                &authorized.request,
                &authorized.options,
                Box::new(move |outcome| {
                    // A full queue applies backpressure to the network worker.
                    // Dropping the manager disconnects the receiver and releases
                    // blocked completion callbacks.
                    let _ = completion_sender.send(NetworkCompletion {
                        request_id,
                        document_context_id,
                        outcome,
                    });
                }),
            )
            .map_err(ResourceManagerError::Network)?;

        // The completion receiver is only drained by the owner thread, so
        // even a very fast worker cannot be processed before insertion.
        self.pending.insert(
            request_id,
            PendingResourceRequest {
                document_context_id,
                handle,
                cancelled: false,
                cancel_ack_sent: false,
                completion_collected: false,
            },
        );

        Ok(())
    }

    /// Cancel one renderer request and return its context-bound acknowledgement.
    pub fn handle_resource_cancel(
        &mut self,
        message: &IpcMessage,
    ) -> Result<IpcMessage, ResourceManagerError> {
        message
            .validate()
            .map_err(|error| ResourceManagerError::InvalidMessage(error.to_string()))?;

        let IpcMessageKind::ResourceCancel {
            document_context_id,
        } = &message.kind
        else {
            return Err(ResourceManagerError::UnexpectedMessageKind);
        };

        let context_id = DocumentContextId::from_bytes(*document_context_id)
            .ok_or(ResourceManagerError::RequestContextMismatch)?;

        let Some(pending) = self.pending.get_mut(&message.request_id) else {
            // The browser may have completely delivered the response immediately
            // before this cancellation arrived. Accept that race only when the
            // completed request ID is known and belongs to the supplied context.
            return match self.recently_completed.get(&message.request_id) {
                Some(completed_context) if *completed_context == context_id => Ok(IpcMessage {
                    protocol_version: IPC_PROTOCOL_VERSION,
                    request_id: message.request_id,
                    kind: IpcMessageKind::ResourceCancelled {
                        document_context_id: *document_context_id,
                    },
                }),
                Some(_) => Err(ResourceManagerError::RequestContextMismatch),
                None => Err(ResourceManagerError::UnknownResourceRequest),
            };
        };

        if pending.document_context_id != context_id {
            return Err(ResourceManagerError::RequestContextMismatch);
        }

        if !pending.cancelled {
            // The network worker may have completed and queued its callback
            // without the owner thread collecting it yet. Mark the request
            // cancelled either way; completion processing will then suppress
            // the response body and emit no duplicate acknowledgement.
            let _ = pending.handle.cancel();
            pending.cancelled = true;
        }

        pending.cancel_ack_sent = true;

        Ok(IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: message.request_id,
            kind: IpcMessageKind::ResourceCancelled {
                document_context_id: *document_context_id,
            },
        })
    }

    fn cancel_context_requests(&mut self, context_id: DocumentContextId) {
        for pending in self.pending.values_mut() {
            if pending.document_context_id == context_id {
                pending.cancelled = true;
                let _ = pending.handle.cancel();
            }
        }
    }

    /// Take one completed network request and convert it into a bounded IPC
    /// response batch. Returns None when no completion is currently available.
    ///
    /// The batch contains at most one response body, capped at 8 MiB and split
    /// into IPC chunks of at most 8 KiB. The request ID remains reserved until
    /// `complete_response_delivery` is called.
    pub fn try_next_response_batch(&mut self) -> Option<ResourceResponseBatch> {
        let completion = match self.completion_receiver.try_recv() {
            Ok(completion) => completion,
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return None,
        };

        let request_id = completion.request_id;

        let Some(pending) = self.pending.get_mut(&request_id) else {
            // A completion without a matching pending request is stale or
            // internally inconsistent. Never forward its response body.
            return Some(ResourceResponseBatch {
                request_id,
                messages: vec![failure_message(
                    request_id,
                    ResourceErrorKind::Blocked,
                    "Resource completion did not match a pending request".to_owned(),
                    None,
                )],
            });
        };

        if pending.completion_collected {
            return Some(ResourceResponseBatch {
                request_id,
                messages: vec![failure_message(
                    request_id,
                    ResourceErrorKind::Failed,
                    "Duplicate resource completion was discarded".to_owned(),
                    None,
                )],
            });
        }

        pending.completion_collected = true;

        let expected_context_id = pending.document_context_id;
        let cancelled = pending.cancelled;
        let cancel_ack_sent = pending.cancel_ack_sent;

        if completion.document_context_id != expected_context_id {
            return Some(ResourceResponseBatch {
                request_id,
                messages: vec![failure_message(
                    request_id,
                    ResourceErrorKind::Blocked,
                    "Resource completion document context mismatch".to_owned(),
                    None,
                )],
            });
        }

        let context_still_authorized = self.contexts.authorize_request(expected_context_id).is_ok();

        if cancelled
            || !context_still_authorized
            || matches!(completion.outcome, BinaryResourceLoadOutcome::Cancelled)
        {
            let messages = if cancel_ack_sent {
                // handle_resource_cancel already returned the acknowledgement.
                Vec::new()
            } else {
                vec![IpcMessage {
                    protocol_version: IPC_PROTOCOL_VERSION,
                    request_id,
                    kind: IpcMessageKind::ResourceCancelled {
                        document_context_id: *expected_context_id.as_bytes(),
                    },
                }]
            };

            return Some(ResourceResponseBatch {
                request_id,
                messages,
            });
        }

        let messages = match completion.outcome {
            BinaryResourceLoadOutcome::Cancelled => Vec::new(),
            BinaryResourceLoadOutcome::Completed(Err(error)) => {
                vec![script_error_message(request_id, error)]
            }
            BinaryResourceLoadOutcome::Completed(Ok(fetched)) => {
                resource_response_messages(request_id, fetched)
            }
        };

        Some(ResourceResponseBatch {
            request_id,
            messages,
        })
    }

    /// Release a request ID after its entire response batch has been written.
    ///
    /// For an empty batch, the cancellation acknowledgement was already sent
    /// by `handle_resource_cancel`; this call still releases the completed ID.
    pub fn complete_response_delivery(
        &mut self,
        request_id: u64,
    ) -> Result<(), ResourceManagerError> {
        let document_context_id = {
            let pending = self
                .pending
                .get(&request_id)
                .ok_or(ResourceManagerError::UnknownResourceRequest)?;

            if !pending.completion_collected {
                return Err(ResourceManagerError::ResponseNotReady);
            }

            pending.document_context_id
        };

        self.pending.remove(&request_id);
        self.remember_completed_request(request_id, document_context_id);
        Ok(())
    }

    fn remember_completed_request(
        &mut self,
        request_id: u64,
        document_context_id: DocumentContextId,
    ) {
        if self
            .recently_completed
            .insert(request_id, document_context_id)
            .is_none()
        {
            self.recently_completed_order.push_back(request_id);
        }

        while self.recently_completed_order.len() > MAX_RECENTLY_COMPLETED_RESOURCE_REQUESTS {
            if let Some(expired_id) = self.recently_completed_order.pop_front() {
                self.recently_completed.remove(&expired_id);
            }
        }
    }

    /// Number of requests whose network completion or response delivery has
    /// not yet been fully collected and acknowledged by the transport writer.
    pub fn pending_request_count(&self) -> usize {
        self.pending.len()
    }
}

fn truncate_error_detail(mut detail: String) -> String {
    if detail.len() <= MAX_IPC_RESOURCE_ERROR_BYTES {
        return detail;
    }

    let mut end = MAX_IPC_RESOURCE_ERROR_BYTES;
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail.truncate(end);
    detail
}

fn failure_message(
    request_id: u64,
    error: ResourceErrorKind,
    detail: String,
    limit: Option<u32>,
) -> IpcMessage {
    IpcMessage {
        protocol_version: IPC_PROTOCOL_VERSION,
        request_id,
        kind: IpcMessageKind::ResourceFailure {
            error,
            message: truncate_error_detail(detail),
            limit,
        },
    }
}

fn script_error_message(request_id: u64, error: ScriptResourceError) -> IpcMessage {
    let (kind, detail, limit) = match error {
        ScriptResourceError::InvalidUrl(detail) => (ResourceErrorKind::InvalidUrl, detail, None),
        ScriptResourceError::Blocked(detail) => (ResourceErrorKind::Blocked, detail, None),
        ScriptResourceError::NotFound(detail) => (ResourceErrorKind::NotFound, detail, None),
        ScriptResourceError::Failed(detail) => (ResourceErrorKind::Failed, detail, None),
        ScriptResourceError::TooLarge { limit } => (
            ResourceErrorKind::TooLarge,
            "Resource exceeded its permitted byte limit".to_owned(),
            Some(limit.min(MAX_IPC_RESOURCE_BODY_BYTES) as u32),
        ),
    };

    failure_message(request_id, kind, detail, limit)
}

fn resource_response_messages(
    request_id: u64,
    fetched: katz_net::BinaryResourceFetchResponse,
) -> Vec<IpcMessage> {
    let response = fetched.response;
    let body = response.body;

    if body.len() > MAX_IPC_RESOURCE_BODY_BYTES {
        return vec![failure_message(
            request_id,
            ResourceErrorKind::TooLarge,
            "Network response exceeded the IPC resource body limit".to_owned(),
            Some(MAX_IPC_RESOURCE_BODY_BYTES as u32),
        )];
    }

    let Ok(total_bytes) = u32::try_from(body.len()) else {
        return vec![failure_message(
            request_id,
            ResourceErrorKind::TooLarge,
            "Network response length cannot be represented by IPC".to_owned(),
            Some(MAX_IPC_RESOURCE_BODY_BYTES as u32),
        )];
    };

    let start = IpcMessage {
        protocol_version: IPC_PROTOCOL_VERSION,
        request_id,
        kind: IpcMessageKind::ResourceResponseStart {
            content_type: response.content_type,
            final_url: response.final_url,
            cors_validated: fetched.cors_validated,
            total_bytes,
        },
    };

    if let Err(error) = start.validate() {
        return vec![failure_message(
            request_id,
            ResourceErrorKind::Failed,
            format!("Invalid network response metadata: {error}"),
            None,
        )];
    }

    let chunk_count = body.len().div_ceil(MAX_IPC_RESOURCE_CHUNK_BYTES);
    let mut messages = Vec::with_capacity(chunk_count + 2);
    messages.push(start);

    for (index, chunk) in body.chunks(MAX_IPC_RESOURCE_CHUNK_BYTES).enumerate() {
        let offset = index * MAX_IPC_RESOURCE_CHUNK_BYTES;
        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceResponseChunk {
                offset: offset as u32,
                bytes: chunk.to_vec(),
            },
        };

        // This is guaranteed by the chunk size and total body limit, but keep
        // validation at the broker boundary as a defense against regressions.
        if message.validate().is_err() {
            return vec![failure_message(
                request_id,
                ResourceErrorKind::Failed,
                "Broker generated an invalid resource response chunk".to_owned(),
                None,
            )];
        }

        messages.push(message);
    }

    messages.push(IpcMessage {
        protocol_version: IPC_PROTOCOL_VERSION,
        request_id,
        kind: IpcMessageKind::ResourceResponseComplete { total_bytes },
    });

    messages
}

impl Drop for ResourceManager {
    fn drop(&mut self) {
        for pending in self.pending.values_mut() {
            pending.cancelled = true;
            let _ = pending.handle.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };
    use url::Url;

    use katz_ipc::{
        AssembledResourceResponse, ResourceCredentialsMode, ResourceFetchMode,
        ResourceResponseAssembler, ResourceTransferUpdate,
    };

    fn read_request_headers(stream: &mut TcpStream) {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 512];

        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).unwrap();
            assert_ne!(count, 0, "client closed before sending HTTP headers");
            bytes.extend_from_slice(&buffer[..count]);
            assert!(bytes.len() <= 16 * 1024, "HTTP request headers too large");
        }
    }

    fn wait_for_batch(manager: &mut ResourceManager) -> ResourceResponseBatch {
        let deadline = Instant::now() + Duration::from_secs(5);

        loop {
            if let Some(batch) = manager.try_next_response_batch() {
                return batch;
            }

            assert!(
                Instant::now() < deadline,
                "timed out waiting for resource completion"
            );

            thread::sleep(Duration::from_millis(5));
        }
    }

    fn start_held_response_server(
        body: Vec<u8>,
    ) -> (
        std::net::SocketAddr,
        mpsc::Receiver<()>,
        mpsc::Sender<()>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (headers_sender, headers_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);

            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            stream.write_all(headers.as_bytes()).unwrap();
            stream.flush().unwrap();
            let _ = headers_sender.send(());

            let _ = release_receiver.recv();
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });

        (address, headers_receiver, release_sender, server)
    }

    #[test]
    fn fetch_navigation_document_follows_redirect_and_preserves_previous_context() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut redirect_stream, _) = listener.accept().unwrap();
            read_request_headers(&mut redirect_stream);

            redirect_stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            redirect_stream.flush().unwrap();
            drop(redirect_stream);

            let (mut final_stream, _) = listener.accept().unwrap();
            read_request_headers(&mut final_stream);

            let body = b"<!doctype html><title>Broker navigation test</title>";
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );

            final_stream.write_all(headers.as_bytes()).unwrap();
            final_stream.write_all(body).unwrap();
            final_stream.flush().unwrap();
        });

        let network = KatzNetworkLoader::with_worker_limits(1, 4).unwrap();
        let mut manager = ResourceManager::new(network);

        let previous_url = Url::parse("https://previous.example.test/index.html").unwrap();
        let previous_context = manager.begin_navigation(&previous_url).unwrap();
        manager.commit_navigation(previous_context).unwrap();

        let requested_url = Url::parse(&format!("http://{address}/redirect.html")).unwrap();

        let document = manager.fetch_navigation_document(&requested_url).unwrap();

        assert_eq!(
            document.final_url,
            Url::parse(&format!("http://{address}/final.html")).unwrap()
        );
        assert_eq!(document.content_type, "text/html; charset=utf-8");
        assert_eq!(
            document.body,
            "<!doctype html><title>Broker navigation test</title>"
        );

        let candidate = manager
            .contexts
            .authorize_request(document.context_id)
            .unwrap();

        assert_eq!(candidate.state(), crate::DocumentContextState::Provisional);
        assert_eq!(candidate.document_url(), &document.final_url);

        let previous = manager
            .contexts
            .authorize_request(previous_context)
            .unwrap();

        assert_eq!(previous.state(), crate::DocumentContextState::Committed);

        assert!(manager.abort_navigation(document.context_id));
        assert!(
            manager
                .contexts
                .authorize_request(document.context_id)
                .is_err()
        );

        let previous = manager
            .contexts
            .authorize_request(previous_context)
            .unwrap();

        assert_eq!(previous.state(), crate::DocumentContextState::Committed);

        server.join().unwrap();
    }

    #[test]
    fn enforces_per_document_and_per_renderer_request_limits() {
        let body = vec![0x5a; 1];
        let (address, headers_receiver, release_sender, server) = start_held_response_server(body);

        let network = KatzNetworkLoader::with_worker_limits(1, 32).unwrap();
        let mut manager = ResourceManager::new(network);

        let first_url = Url::parse(&format!("http://{address}/first.html")).unwrap();
        let second_url = Url::parse(&format!("http://{address}/second.html")).unwrap();

        let first_context = manager.begin_navigation(&first_url).unwrap();
        let second_context = manager.begin_navigation(&second_url).unwrap();

        let make_request = |request_id: u64, context_id: &DocumentContextId| IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *context_id.as_bytes(),
                src: format!("http://{address}/held/{request_id}.bin"),
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: 2,
            },
        };

        // Fill the first document's allowance.
        for request_id in 100..108 {
            manager
                .handle_resource_request(&make_request(request_id, &first_context))
                .unwrap();

            if request_id == 100 {
                headers_receiver
                    .recv_timeout(Duration::from_secs(5))
                    .expect("server did not receive the first request");
            }
        }

        assert!(matches!(
            manager.handle_resource_request(&make_request(108, &first_context)),
            Err(ResourceManagerError::DocumentRequestLimitExceeded)
        ));

        // A second document can independently use its allowance.
        for request_id in 200..208 {
            manager
                .handle_resource_request(&make_request(request_id, &second_context))
                .unwrap();
        }

        assert_eq!(manager.pending_request_count(), 16);

        // The renderer-wide limit applies across both documents.
        assert!(matches!(
            manager.handle_resource_request(&make_request(208, &second_context)),
            Err(ResourceManagerError::RequestLimitExceeded)
        ));

        assert_eq!(manager.pending_request_count(), 16);

        // Release the held network request so worker shutdown remains clean.
        release_sender.send(()).unwrap();
        server.join().unwrap();
        drop(manager);
    }

    #[test]
    fn navigation_commit_cancels_previous_document_requests() {
        let body = vec![0x6b; 64 * 1024];
        let (address, headers_receiver, release_sender, server) = start_held_response_server(body);

        let network = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let mut manager = ResourceManager::new(network);

        let old_url = Url::parse(&format!("http://{address}/old.html")).unwrap();
        let old_context = manager.begin_navigation(&old_url).unwrap();
        manager.commit_navigation(old_context).unwrap();

        let request_id = 82;
        let request = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *old_context.as_bytes(),
                src: format!("http://{address}/held.bin"),
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: (64 * 1024 + 1) as u32,
            },
        };

        manager.handle_resource_request(&request).unwrap();
        headers_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not receive the old document's request");

        // Committing the replacement document revokes and cancels the old one.
        let new_url = Url::parse(&format!("http://{address}/new.html")).unwrap();
        let new_context = manager.begin_navigation(&new_url).unwrap();

        assert_eq!(
            manager.commit_navigation(new_context).unwrap(),
            Some(old_context)
        );

        release_sender.send(()).unwrap();

        let batch = wait_for_batch(&mut manager);
        assert_eq!(batch.request_id, request_id);
        assert_eq!(batch.messages.len(), 1);
        assert!(matches!(
            &batch.messages[0].kind,
            IpcMessageKind::ResourceCancelled { document_context_id }
                if document_context_id == old_context.as_bytes()
        ));

        manager.complete_response_delivery(request_id).unwrap();
        assert_eq!(manager.pending_request_count(), 0);

        server.join().unwrap();
    }

    #[test]
    fn explicit_cancel_does_not_deliver_a_duplicate_acknowledgement() {
        let body = vec![0x5a; 64 * 1024];
        let (address, headers_receiver, release_sender, server) = start_held_response_server(body);

        let network = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let mut manager = ResourceManager::new(network);

        let document_url = Url::parse(&format!("http://{address}/index.html")).unwrap();
        let context_id = manager.begin_navigation(&document_url).unwrap();
        manager.commit_navigation(context_id).unwrap();

        let request_id = 81;
        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *context_id.as_bytes(),
                src: format!("http://{address}/held.bin"),
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: (64 * 1024 + 1) as u32,
            },
        };

        manager.handle_resource_request(&message).unwrap();
        headers_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not receive the resource request");

        let cancel = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id: *context_id.as_bytes(),
            },
        };

        let acknowledgement = manager.handle_resource_cancel(&cancel).unwrap();
        assert!(matches!(
            acknowledgement.kind,
            IpcMessageKind::ResourceCancelled { document_context_id }
                if document_context_id == *context_id.as_bytes()
        ));

        // Let any active blocking body read return so cancellation can finish.
        release_sender.send(()).unwrap();

        let batch = wait_for_batch(&mut manager);
        assert_eq!(batch.request_id, request_id);
        assert!(
            batch.messages.is_empty(),
            "explicit cancellation must not generate a second acknowledgement"
        );

        manager.complete_response_delivery(request_id).unwrap();
        assert_eq!(manager.pending_request_count(), 0);

        server.join().unwrap();
    }

    #[test]
    fn cancellation_suppresses_a_network_completion_already_queued() {
        let body = vec![0x3d; 256];
        let (address, headers_receiver, release_sender, server) = start_held_response_server(body);

        let network = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let mut manager = ResourceManager::new(network);

        let document_url = Url::parse(&format!("http://{address}/index.html")).unwrap();
        let context_id = manager.begin_navigation(&document_url).unwrap();
        manager.commit_navigation(context_id).unwrap();

        let request_id = 412;
        let request = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *context_id.as_bytes(),
                src: format!("http://{address}/queued.bin"),
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: 4096,
            },
        };

        manager.handle_resource_request(&request).unwrap();
        headers_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not receive the resource request");

        release_sender.send(()).unwrap();
        server.join().unwrap();

        // Wait until the network callback has enqueued its completion, then
        // put the same event back. This creates the exact owner-thread race:
        // network work is complete, but the broker has not collected it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let completion = loop {
            match manager.completion_receiver.try_recv() {
                Ok(completion) => break completion,
                Err(TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "network completion was not queued"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(TryRecvError::Disconnected) => {
                    panic!("network completion channel disconnected unexpectedly")
                }
            }
        };
        manager.completion_sender.send(completion).unwrap();

        let cancel = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id: *context_id.as_bytes(),
            },
        };

        let acknowledgement = manager.handle_resource_cancel(&cancel).unwrap();
        assert_eq!(
            acknowledgement.kind,
            IpcMessageKind::ResourceCancelled {
                document_context_id: *context_id.as_bytes(),
            }
        );

        let batch = wait_for_batch(&mut manager);
        assert_eq!(batch.request_id, request_id);
        assert!(
            batch.messages.is_empty(),
            "a completion queued before cancellation must not deliver its body"
        );

        manager.complete_response_delivery(request_id).unwrap();
        assert_eq!(manager.pending_request_count(), 0);
    }

    #[test]
    fn cancellation_after_response_delivery_is_idempotent_and_context_bound() {
        let body = vec![0x4c; 128];
        let (address, headers_receiver, release_sender, server) = start_held_response_server(body);

        let network = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let mut manager = ResourceManager::new(network);

        let document_url = Url::parse(&format!("http://{address}/index.html")).unwrap();
        let context_id = manager.begin_navigation(&document_url).unwrap();
        manager.commit_navigation(context_id).unwrap();

        let request_id = 411;
        let request = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *context_id.as_bytes(),
                src: format!("http://{address}/resource.bin"),
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: 4096,
            },
        };

        manager.handle_resource_request(&request).unwrap();
        headers_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("server did not receive the resource request");

        release_sender.send(()).unwrap();

        let batch = wait_for_batch(&mut manager);
        assert_eq!(batch.request_id, request_id);
        assert!(matches!(
            batch.messages.first().map(|message| &message.kind),
            Some(IpcMessageKind::ResourceResponseStart { .. })
        ));
        assert!(matches!(
            batch.messages.last().map(|message| &message.kind),
            Some(IpcMessageKind::ResourceResponseComplete { .. })
        ));

        // The host calls this only after the entire response was written.
        manager.complete_response_delivery(request_id).unwrap();
        assert_eq!(manager.pending_request_count(), 0);

        let wrong_context_cancel = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id: [0x99; 16],
            },
        };

        assert!(matches!(
            manager.handle_resource_cancel(&wrong_context_cancel),
            Err(ResourceManagerError::RequestContextMismatch)
        ));

        let valid_cancel = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id,
            kind: IpcMessageKind::ResourceCancel {
                document_context_id: *context_id.as_bytes(),
            },
        };

        let acknowledgement = manager.handle_resource_cancel(&valid_cancel).unwrap();
        assert_eq!(
            acknowledgement.kind,
            IpcMessageKind::ResourceCancelled {
                document_context_id: *context_id.as_bytes(),
            }
        );

        // Even after the bounded context history ages out, the high-water
        // mark prevents a previously used request ID from being replayed.
        manager.recently_completed.clear();
        manager.recently_completed_order.clear();
        assert!(matches!(
            manager.handle_resource_request(&request),
            Err(ResourceManagerError::DuplicateRequestId)
        ));

        server.join().unwrap();
    }

    #[test]
    fn maps_network_errors_to_bounded_ipc_failures() {
        let cases = vec![
            (
                ScriptResourceError::InvalidUrl("invalid URL".to_owned()),
                ResourceErrorKind::InvalidUrl,
                None,
            ),
            (
                ScriptResourceError::Blocked("blocked".to_owned()),
                ResourceErrorKind::Blocked,
                None,
            ),
            (
                ScriptResourceError::NotFound("not found".to_owned()),
                ResourceErrorKind::NotFound,
                None,
            ),
            (
                ScriptResourceError::Failed("network failure".to_owned()),
                ResourceErrorKind::Failed,
                None,
            ),
            (
                ScriptResourceError::TooLarge {
                    limit: MAX_IPC_RESOURCE_BODY_BYTES + 100,
                },
                ResourceErrorKind::TooLarge,
                Some(MAX_IPC_RESOURCE_BODY_BYTES as u32),
            ),
        ];

        for (index, (network_error, expected_kind, expected_limit)) in cases.into_iter().enumerate()
        {
            let request_id = 900 + index as u64;
            let message = script_error_message(request_id, network_error);

            assert_eq!(message.request_id, request_id);

            match message.kind {
                IpcMessageKind::ResourceFailure {
                    error,
                    message: detail,
                    limit,
                } => {
                    assert_eq!(error, expected_kind);
                    assert_eq!(limit, expected_limit);
                    assert!(!detail.is_empty());
                    assert!(detail.len() <= MAX_IPC_RESOURCE_ERROR_BYTES);
                }
                other => panic!("expected ResourceFailure, received {other:?}"),
            }
        }
    }

    #[test]
    fn truncates_error_details_at_utf8_character_boundaries() {
        let detail = format!("{}é", "a".repeat(MAX_IPC_RESOURCE_ERROR_BYTES - 1));

        let truncated = truncate_error_detail(detail);

        assert!(truncated.len() <= MAX_IPC_RESOURCE_ERROR_BYTES);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert_eq!(truncated.len(), MAX_IPC_RESOURCE_ERROR_BYTES - 1);
    }

    #[test]
    fn authorized_request_returns_chunked_response_and_releases_id_after_delivery() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let resource_url = format!("http://{address}/resource.bin");

        let expected_body: Vec<u8> = (0..20 * 1024).map(|index| (index % 251) as u8).collect();
        let server_body = expected_body.clone();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request_headers(&mut stream);

            let headers = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n",
                server_body.len()
            );

            stream.write_all(headers.as_bytes()).unwrap();
            stream.write_all(&server_body).unwrap();
            stream.flush().unwrap();
        });

        let network = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let mut manager = ResourceManager::new(network);

        let document_url = Url::parse(&format!("http://{address}/index.html")).unwrap();
        let context_id = manager.begin_navigation(&document_url).unwrap();
        manager.commit_navigation(context_id).unwrap();

        let message = IpcMessage {
            protocol_version: IPC_PROTOCOL_VERSION,
            request_id: 77,
            kind: IpcMessageKind::ResourceRequest {
                document_context_id: *context_id.as_bytes(),
                src: resource_url,
                base_url: None,
                mode: ResourceFetchMode::NoCors,
                credentials_mode: ResourceCredentialsMode::SameOrigin,
                max_bytes: (expected_body.len() + 1) as u32,
            },
        };

        manager.handle_resource_request(&message).unwrap();
        assert_eq!(manager.pending_request_count(), 1);

        // A request ID remains reserved while its response is in delivery.
        assert!(matches!(
            manager.complete_response_delivery(77),
            Err(ResourceManagerError::ResponseNotReady)
        ));

        let batch = wait_for_batch(&mut manager);

        assert_eq!(batch.request_id, 77);
        assert_eq!(batch.messages.len(), 5);
        assert!(
            batch
                .messages
                .iter()
                .all(|message| message.validate().is_ok())
        );

        let mut assembler = ResourceResponseAssembler::new(77, expected_body.len()).unwrap();
        let mut assembled = None;

        for message in batch.messages {
            match assembler.push(message).unwrap() {
                ResourceTransferUpdate::Pending => {}
                ResourceTransferUpdate::Complete(response) => {
                    assembled = Some(response);
                }
                ResourceTransferUpdate::Failed(failure) => {
                    panic!("unexpected resource failure: {failure:?}");
                }
            }
        }

        assert_eq!(
            assembled,
            Some(AssembledResourceResponse {
                content_type: "application/octet-stream".to_owned(),
                final_url: Some(resource_url_for_test(&document_url, &address)),
                cors_validated: false,
                body: expected_body,
            })
        );

        manager.complete_response_delivery(77).unwrap();
        assert_eq!(manager.pending_request_count(), 0);

        server.join().unwrap();
    }

    fn resource_url_for_test(document_url: &Url, address: &std::net::SocketAddr) -> String {
        let _ = document_url;
        format!("http://{address}/resource.bin")
    }
}
