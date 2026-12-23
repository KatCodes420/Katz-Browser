//! Host-side HTTP resource loading for Katz Browser.
//!
//! This crate implements the script-resource transport boundary. It manually
//! follows redirects so CORS, credentials, URL schemes, redirect limits, and
//! response sizes can be enforced before a script body reaches the engine.
//!
//! The cookie jar belongs to one loader instance. Hosts should create separate
//! instances for separate browser profiles or storage contexts.
//!
//! This is an initial HTTP(S) script loader, not a complete implementation of
//! the Fetch standard. It does not yet implement HTTP authentication entries,
//! client certificates, explicit proxy configuration, HTTP caching, or full
//! SameSite and partitioned-cookie behavior.
//!
//! Hosts can connect it directly to Katz's runtime API:
//!
//! ```no_run
//! use katz_core::KatzEngine;
//! use katz_net::KatzNetworkLoader;
//!
//! let engine = KatzEngine::new();
//! let loader = KatzNetworkLoader::new_shared().unwrap();
//! let runtime = engine.parse_html_runtime_with_resource_loader(
//!     "<script async src='/app.js'></script>",
//!     Some("https://example.test/index.html".to_owned()),
//!     loader,
//! ).unwrap();
//! ```
//!
//! The default pool has four workers and a queue for 64 pending requests.
//! Create one loader per browser profile or storage context. Submission is
//! nonblocking; a saturated queue rejects new requests instead of blocking
//! the caller.

use std::{
    collections::HashSet,
    fmt,
    io::Read,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use katz_core::{
    ScriptResourceCredentialsMode, ScriptResourceError, ScriptResourceFetchOptions,
    ScriptResourceFetchResponse, ScriptResourceLoader, ScriptResourceRequest,
    ScriptResourceRequestMode, ScriptResourceResponse,
};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    cookie::{CookieStore, Jar},
    header::HeaderMap,
    redirect::Policy,
};
use url::Url;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
/// Maximum UTF-8 body size accepted for a top-level HTML document.
pub const MAX_DOCUMENT_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_WORKER_COUNT: usize = 4;
const DEFAULT_QUEUE_CAPACITY: usize = 64;
const MAX_REDIRECTS: usize = 20;

/// Blocking HTTP loader with a private in-memory cookie jar.
///
/// Construct one instance per browser storage context. Cookies received by
/// this instance are not shared with other loader instances.
type NetworkJob = Box<dyn FnOnce() + Send + 'static>;

/// Fixed worker set with a bounded queue of pending network requests.
struct WorkerPool {
    sender: Option<SyncSender<NetworkJob>>,
    workers: Vec<JoinHandle<()>>,
    worker_count: usize,
    queue_capacity: usize,
}

impl WorkerPool {
    fn new(worker_count: usize, queue_capacity: usize) -> Result<Self, ScriptResourceError> {
        if worker_count == 0 || queue_capacity == 0 {
            return Err(ScriptResourceError::Blocked(
                "Network worker count and queue capacity must both be greater than zero".to_owned(),
            ));
        }

        let (sender, receiver) = mpsc::sync_channel::<NetworkJob>(queue_capacity);
        let receiver = Arc::new(Mutex::new(receiver));
        let mut workers = Vec::with_capacity(worker_count);

        for index in 0..worker_count {
            let worker_receiver = Arc::clone(&receiver);
            let result = thread::Builder::new()
                .name(format!("katz-net-{index}"))
                .spawn(move || network_worker_loop(worker_receiver));

            match result {
                Ok(worker) => workers.push(worker),
                Err(error) => {
                    drop(sender);
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(ScriptResourceError::Failed(format!(
                        "Could not start network worker {index}: {error}"
                    )));
                }
            }
        }

        Ok(Self {
            sender: Some(sender),
            workers,
            worker_count,
            queue_capacity,
        })
    }

    fn submit(&self, job: NetworkJob) -> Result<(), ScriptResourceError> {
        let Some(sender) = self.sender.as_ref() else {
            return Err(ScriptResourceError::Failed(
                "The network worker pool is shutting down".to_owned(),
            ));
        };

        match sender.try_send(job) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(ScriptResourceError::Failed(format!(
                "The network request queue is full (capacity {})",
                self.queue_capacity
            ))),
            Err(TrySendError::Disconnected(_)) => Err(ScriptResourceError::Failed(
                "The network worker pool is unavailable".to_owned(),
            )),
        }
    }
}

fn run_worker_request<T>(
    operation: impl FnOnce() -> Result<T, ScriptResourceError>,
) -> Result<T, ScriptResourceError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(ScriptResourceError::Failed(
            "A network worker panicked while processing a request".to_owned(),
        ))
    })
}

fn network_worker_loop(receiver: Arc<Mutex<Receiver<NetworkJob>>>) {
    loop {
        let next_job = {
            let receiver = match receiver.lock() {
                Ok(receiver) => receiver,
                Err(poisoned) => poisoned.into_inner(),
            };
            receiver.recv()
        };

        match next_job {
            Ok(job) => {
                // A completion callback must not permanently kill a worker
                // if host callback code panics.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
            Err(_) => return,
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        // Closing the sender lets workers drain accepted jobs and then exit.
        drop(self.sender.take());

        let current_thread = thread::current().id();
        for worker in self.workers.drain(..) {
            if worker.thread().id() == current_thread {
                // A completion callback may release the last loader handle
                // from inside a worker. Never attempt to join ourselves.
                drop(worker);
            } else {
                let _ = worker.join();
            }
        }
    }
}

/// A successfully loaded binary resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryResourceResponse {
    /// Unmodified response bytes.
    pub body: Vec<u8>,
    pub content_type: String,
    pub final_url: Option<String>,
}

/// A binary resource and the host's CORS validation result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BinaryResourceFetchResponse {
    pub response: BinaryResourceResponse,
    pub cors_validated: bool,
}

/// Browser-owned document and subresource transport.
///
/// Renderer sessions depend on this interface rather than a concrete HTTP
/// client. Implementations must enforce their own request and response limits.
pub trait BrowserResourceLoader: ScriptResourceLoader {
    fn load_document(&self, url: &Url) -> Result<ScriptResourceResponse, ScriptResourceError>;

    fn load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError>;

    fn start_load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: Box<
            dyn FnOnce(Result<BinaryResourceFetchResponse, ScriptResourceError>) + Send + 'static,
        >,
    ) -> Result<(), ScriptResourceError>;
}

const RESOURCE_REQUEST_ACTIVE: u8 = 0;
const RESOURCE_REQUEST_CANCELLED: u8 = 1;
const RESOURCE_REQUEST_COMPLETED: u8 = 2;

/// Outcome of an asynchronously loaded binary resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BinaryResourceLoadOutcome {
    Completed(Result<BinaryResourceFetchResponse, ScriptResourceError>),
    Cancelled,
}

/// Handle used to request cancellation of one binary resource load.
#[derive(Clone, Debug)]
pub struct BinaryResourceRequestHandle {
    state: Arc<AtomicU8>,
}

impl BinaryResourceRequestHandle {
    /// Request cancellation.
    ///
    /// Returns true if this call changed the request from active to cancelled.
    /// Returns false if cancellation was already requested or completion won.
    /// Active blocking HTTP operations may take time to observe cancellation.
    pub fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                RESOURCE_REQUEST_ACTIVE,
                RESOURCE_REQUEST_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Check whether cancellation won the request lifecycle transition.
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == RESOURCE_REQUEST_CANCELLED
    }
}

#[derive(Clone)]
pub struct KatzNetworkLoader {
    client: Client,
    cookies: Arc<Jar>,
    timeout: Duration,
    workers: Arc<WorkerPool>,
}

impl fmt::Debug for KatzNetworkLoader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KatzNetworkLoader")
            .field("timeout", &self.timeout)
            .field("worker_count", &self.workers.worker_count)
            .field("queue_capacity", &self.workers.queue_capacity)
            .finish_non_exhaustive()
    }
}

/// Decode a complete HTML response using its HTTP charset and BOM.
///
/// The HTML decoding path permits replacement of malformed input, as required
/// for document decoding. Script resources continue to use strict UTF-8.
fn decode_html_document(bytes: &[u8], content_type: &str) -> String {
    let bom_encoding = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        Some(UTF_8)
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        Some(UTF_16LE)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        Some(UTF_16BE)
    } else {
        None
    };

    let http_encoding = content_type.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.trim().split_once('=')?;

        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }

        let label = value.trim().trim_matches('"').trim_matches('\'');
        Encoding::for_label(label.as_bytes())
    });

    // UTF-8 remains the fallback when the header has no supported charset.
    // The full HTML meta-charset prescan can be added separately.
    let encoding = bom_encoding.or(http_encoding).unwrap_or(UTF_8);

    let (decoded, _had_errors) = encoding.decode_with_bom_removal(bytes);
    decoded.into_owned()
}

fn check_resource_cancellation(cancellation: Option<&AtomicU8>) -> Result<(), ScriptResourceError> {
    if cancellation.is_some_and(|state| state.load(Ordering::Acquire) == RESOURCE_REQUEST_CANCELLED)
    {
        return Err(ScriptResourceError::Failed(
            "Resource request cancelled".to_owned(),
        ));
    }

    Ok(())
}

impl KatzNetworkLoader {
    /// Create a loader with default timeout, worker count, and queue capacity.
    pub fn new() -> Result<Self, ScriptResourceError> {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Construct a loader in the reference-counted form expected by KatzEngine.
    ///
    /// The returned trait object can be passed directly to
    /// `parse_html_runtime_with_resource_loader` or
    /// `new_dom_runtime_with_resource_loader`.
    pub fn new_shared() -> Result<Rc<dyn ScriptResourceLoader>, ScriptResourceError> {
        Ok(Rc::new(Self::new()?))
    }

    /// Fetch a top-level HTML document using this loader's cookie jar and redirect policy.
    ///
    /// Navigation requests use HTTP(S), No-CORS mode, and included credentials.
    /// The response body must be valid UTF-8 and is bounded by
    /// `MAX_DOCUMENT_BYTES`. The caller is responsible for validating the
    /// document media type before parsing it.
    pub fn load_document(&self, url: &Url) -> Result<ScriptResourceResponse, ScriptResourceError> {
        let request = ScriptResourceRequest {
            src: url.as_str().to_owned(),
            origin: url.origin().ascii_serialization(),
            base_url: None,
            max_bytes: MAX_DOCUMENT_BYTES,
        };

        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let fetched = self.fetch_binary(&request, &options)?;
        let response = fetched.response;

        let body = decode_html_document(&response.body, &response.content_type);

        Ok(ScriptResourceResponse {
            body,
            content_type: response.content_type,
            final_url: response.final_url,
        })
    }

    /// Fetch a binary resource without decoding its body as UTF-8.
    ///
    /// URL resolution, redirects, HTTPS downgrade protection, credentials,
    /// CORS validation, and response-size limits use the same policy as
    /// script resources.
    pub fn load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        self.fetch_binary(request, options)
    }

    /// Fetch a binary resource on this loader's bounded worker pool.
    ///
    /// The callback runs on a worker thread. It should transfer the result to
    /// the browser's owning thread before updating session or rendering state.
    /// Submission is nonblocking and can fail when the worker queue is full.
    pub fn start_load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: Box<
            dyn FnOnce(Result<BinaryResourceFetchResponse, ScriptResourceError>) + Send + 'static,
        >,
    ) -> Result<(), ScriptResourceError> {
        let loader = self.clone();
        let request = request.clone();
        let options = *options;

        self.workers.submit(Box::new(move || {
            let result = run_worker_request(|| loader.fetch_binary(&request, &options));
            completion(result);
        }))
    }

    /// Start a binary resource load that can be cancelled by its caller.
    ///
    /// Queued jobs check cancellation before starting. Active jobs report
    /// cancellation after their current blocking operation returns; additional
    /// cancellation checkpoints are applied during redirects and body reads.
    pub fn start_load_binary_resource_cancellable(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: Box<dyn FnOnce(BinaryResourceLoadOutcome) + Send + 'static>,
    ) -> Result<BinaryResourceRequestHandle, ScriptResourceError> {
        let state = Arc::new(AtomicU8::new(RESOURCE_REQUEST_ACTIVE));
        let job_state = Arc::clone(&state);
        let handle = BinaryResourceRequestHandle { state };

        let loader = self.clone();
        let request = request.clone();
        let options = *options;

        self.workers.submit(Box::new(move || {
            if job_state.load(Ordering::Acquire) == RESOURCE_REQUEST_CANCELLED {
                completion(BinaryResourceLoadOutcome::Cancelled);
                return;
            }

            let result = run_worker_request(|| {
                loader.fetch_binary_with_cancellation(&request, &options, Some(job_state.as_ref()))
            });

            // Cancellation and completion compete for one terminal transition.
            // If cancellation wins, never deliver a possibly partial result.
            let outcome = if job_state
                .compare_exchange(
                    RESOURCE_REQUEST_ACTIVE,
                    RESOURCE_REQUEST_COMPLETED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                BinaryResourceLoadOutcome::Completed(result)
            } else {
                BinaryResourceLoadOutcome::Cancelled
            };

            completion(outcome);
        }))?;

        Ok(handle)
    }

    /// Create a loader with a caller-selected timeout and default worker limits.
    pub fn with_timeout(timeout: Duration) -> Result<Self, ScriptResourceError> {
        Self::with_timeout_and_worker_limits(timeout, DEFAULT_WORKER_COUNT, DEFAULT_QUEUE_CAPACITY)
    }

    /// Create a loader with a caller-selected worker count and pending queue size.
    pub fn with_worker_limits(
        worker_count: usize,
        queue_capacity: usize,
    ) -> Result<Self, ScriptResourceError> {
        Self::with_timeout_and_worker_limits(DEFAULT_TIMEOUT, worker_count, queue_capacity)
    }

    /// Create a loader with explicit timeout and worker-pool limits.
    ///
    /// `worker_count` is the maximum number of concurrent requests.
    /// `queue_capacity` is the maximum number of additional pending requests.
    /// Submission is nonblocking; a full queue returns an error.
    pub fn with_timeout_and_worker_limits(
        timeout: Duration,
        worker_count: usize,
        queue_capacity: usize,
    ) -> Result<Self, ScriptResourceError> {
        if timeout.is_zero() {
            return Err(ScriptResourceError::Blocked(
                "The network request timeout must be greater than zero".to_owned(),
            ));
        }

        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|error| {
                ScriptResourceError::Failed(format!(
                    "Could not initialize the HTTP client: {error}"
                ))
            })?;

        let workers = Arc::new(WorkerPool::new(worker_count, queue_capacity)?);

        Ok(Self {
            client,
            cookies: Arc::new(Jar::default()),
            timeout,
            workers,
        })
    }

    fn fetch(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
        let fetched = self.fetch_binary(request, options)?;
        let response = fetched.response;

        let body = String::from_utf8(response.body).map_err(|error| {
            let utf8_error = error.utf8_error();
            let offset = utf8_error.valid_up_to();
            let bytes = error.as_bytes();

            let byte_sample = bytes
                .get(offset..)
                .unwrap_or_default()
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(" ");

            let display_url = |raw: &str| {
                Url::parse(raw)
                    .map(|mut url| {
                        url.set_query(None);
                        url.set_fragment(None);
                        url.to_string()
                    })
                    .unwrap_or_else(|_| "<invalid URL>".to_owned())
            };

            let requested_url = display_url(&request.src);
            let final_url = response.final_url.as_deref().map(display_url);
            let final_url = final_url.as_deref().unwrap_or("not redirected");

            ScriptResourceError::Blocked(format!(
                "The script response body is not valid UTF-8                  (requested URL: {requested_url}; final URL: {final_url};                  Content-Type: {:?}; length: {} bytes; invalid offset:                  {offset}; bytes: [{byte_sample}])",
                response.content_type,
                bytes.len(),
            ))
        })?;

        Ok(ScriptResourceFetchResponse {
            response: ScriptResourceResponse {
                body,
                content_type: response.content_type,
                final_url: response.final_url,
            },
            cors_validated: fetched.cors_validated,
        })
    }

    fn fetch_binary(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        self.fetch_binary_with_cancellation(request, options, None)
    }

    fn fetch_binary_with_cancellation(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        cancellation: Option<&AtomicU8>,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        check_resource_cancellation(cancellation)?;
        validate_serialized_origin(&request.origin)?;

        let mut current = resolve_request_url(request)?;
        let mut visited = HashSet::new();
        visited.insert(current.clone());

        let mut redirects = 0usize;
        let mut response_tainted = false;
        let mut redirect_tainted = false;

        loop {
            check_resource_cancellation(cancellation)?;
            validate_http_url(&current)?;

            let same_origin = is_same_origin(&current, &request.origin);
            if !same_origin {
                response_tainted = true;
            }

            // Same-origin credentials are available only while the response
            // remains basic. They do not become available again after a
            // cross-origin redirect, even if a later hop returns to the
            // document origin.
            let credentials_allowed = options.credentials_mode
                == ScriptResourceCredentialsMode::Include
                || (options.credentials_mode == ScriptResourceCredentialsMode::SameOrigin
                    && !response_tainted);

            let cors_tainted = options.mode == ScriptResourceRequestMode::Cors && response_tainted;

            let serialized_origin = if redirect_tainted {
                "null"
            } else {
                request.origin.as_str()
            };

            let mut builder = self.client.get(current.clone());

            // A CORS-mode request sends Origin once its response is
            // CORS-tainted.
            if cors_tainted {
                builder = builder.header("Origin", serialized_origin);
            }

            if credentials_allowed {
                if let Some(cookie_header) = self.cookies.cookies(&current) {
                    builder = builder.header("Cookie", cookie_header);
                }
            }

            let response = builder.send().map_err(|error| {
                ScriptResourceError::Failed(format!("HTTP request failed: {error}"))
            })?;

            check_resource_cancellation(cancellation)?;
            let status = response.status();

            // Process response cookies before surfacing a CORS failure.
            if credentials_allowed {
                let mut set_cookie_values = response.headers().get_all("set-cookie").iter();
                self.cookies.set_cookies(&mut set_cookie_values, &current);
            }

            // Each CORS-tainted response, including redirect responses, must
            // pass the CORS check before a redirect is followed. Fetch exempts
            // 304 and 407 from this particular check.
            if cors_tainted && status.as_u16() != 304 && status.as_u16() != 407 {
                validate_cors_response(
                    response.headers(),
                    serialized_origin,
                    options.credentials_mode,
                )?;
            }

            if is_redirect_status(status) {
                let location = single_header(response.headers(), "location")?;

                if let Some(location) = location {
                    if redirects >= MAX_REDIRECTS {
                        return Err(ScriptResourceError::Blocked(format!(
                            "The HTTP redirect chain exceeded {MAX_REDIRECTS} hops"
                        )));
                    }

                    let mut next = current.join(location.trim()).map_err(|error| {
                        ScriptResourceError::InvalidUrl(format!(
                            "Invalid redirect Location: {error}"
                        ))
                    })?;

                    next.set_fragment(None);
                    validate_http_url(&next)?;

                    if current.scheme() == "https" && next.scheme() == "http" {
                        return Err(ScriptResourceError::Blocked(
                            "HTTPS-to-HTTP script redirects are blocked".to_owned(),
                        ));
                    }

                    if !visited.insert(next.clone()) {
                        return Err(ScriptResourceError::Blocked(
                            "The HTTP redirect chain contains a loop".to_owned(),
                        ));
                    }

                    if !same_origin && current.origin() != next.origin() {
                        redirect_tainted = true;
                    }

                    redirects += 1;
                    current = next;
                    continue;
                }
            }

            return self.finish_response(
                response,
                &current,
                request.max_bytes,
                cors_tainted,
                cancellation,
            );
        }
    }

    fn finish_response(
        &self,
        response: Response,
        final_url: &Url,
        max_bytes: usize,
        cors_validated: bool,
        cancellation: Option<&AtomicU8>,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        check_resource_cancellation(cancellation)?;
        let status = response.status();
        if !status.is_success() {
            return Err(ScriptResourceError::Failed(format!(
                "HTTP response returned non-success status {status}"
            )));
        }

        let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);

        if response
            .content_length()
            .is_some_and(|length| length > max_bytes_u64)
        {
            return Err(ScriptResourceError::TooLarge { limit: max_bytes });
        }

        let content_type = response
            .headers()
            .get("content-type")
            .map(|value| {
                value.to_str().map(str::to_owned).map_err(|_| {
                    ScriptResourceError::Blocked(
                        "The response Content-Type header is not valid ASCII".to_owned(),
                    )
                })
            })
            .transpose()?
            .unwrap_or_default();

        // Read at most max_bytes + 1 to detect oversized bodies without
        // buffering an unbounded response. Check cancellation between reads.
        let read_limit = max_bytes_u64.saturating_add(1);
        let mut body_bytes = Vec::new();
        let mut limited_response = response.take(read_limit);
        let mut buffer = [0u8; 8 * 1024];

        loop {
            check_resource_cancellation(cancellation)?;

            let count = limited_response.read(&mut buffer).map_err(|error| {
                ScriptResourceError::Failed(format!(
                    "Could not read the HTTP response body: {error}"
                ))
            })?;

            if count == 0 {
                break;
            }

            body_bytes.extend_from_slice(&buffer[..count]);
        }

        check_resource_cancellation(cancellation)?;

        if body_bytes.len() > max_bytes {
            return Err(ScriptResourceError::TooLarge { limit: max_bytes });
        }

        Ok(BinaryResourceFetchResponse {
            response: BinaryResourceResponse {
                body: body_bytes,
                content_type,
                final_url: Some(final_url.as_str().to_owned()),
            },
            cors_validated,
        })
    }
}

impl ScriptResourceLoader for KatzNetworkLoader {
    fn load(
        &self,
        request: &ScriptResourceRequest,
    ) -> Result<ScriptResourceResponse, ScriptResourceError> {
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        self.fetch(request, &options).map(|result| result.response)
    }

    fn load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<ScriptResourceFetchResponse, ScriptResourceError> {
        self.fetch(request, options)
    }

    fn start_load(
        &self,
        request: &ScriptResourceRequest,
        completion: katz_core::ScriptResourceCompletion,
    ) -> Result<(), ScriptResourceError> {
        let loader = self.clone();
        let request = request.clone();

        self.workers.submit(Box::new(move || {
            let result = run_worker_request(|| loader.load(&request));
            completion(result);
        }))
    }

    fn start_load_with_options(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: katz_core::ScriptResourceFetchCompletion,
    ) -> Result<(), ScriptResourceError> {
        let loader = self.clone();
        let request = request.clone();
        let options = *options;

        self.workers.submit(Box::new(move || {
            let result = run_worker_request(|| loader.fetch(&request, &options));
            completion(result);
        }))
    }
}

impl BrowserResourceLoader for KatzNetworkLoader {
    fn load_document(&self, url: &Url) -> Result<ScriptResourceResponse, ScriptResourceError> {
        KatzNetworkLoader::load_document(self, url)
    }

    fn load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
    ) -> Result<BinaryResourceFetchResponse, ScriptResourceError> {
        KatzNetworkLoader::load_binary_resource(self, request, options)
    }

    fn start_load_binary_resource(
        &self,
        request: &ScriptResourceRequest,
        options: &ScriptResourceFetchOptions,
        completion: Box<
            dyn FnOnce(Result<BinaryResourceFetchResponse, ScriptResourceError>) + Send + 'static,
        >,
    ) -> Result<(), ScriptResourceError> {
        KatzNetworkLoader::start_load_binary_resource(self, request, options, completion)
    }
}

fn resolve_request_url(request: &ScriptResourceRequest) -> Result<Url, ScriptResourceError> {
    let mut url = match Url::parse(&request.src) {
        Ok(url) => url,
        Err(_) => {
            let base = request.base_url.as_deref().ok_or_else(|| {
                ScriptResourceError::InvalidUrl("A relative script URL has no base URL".to_owned())
            })?;

            let base_url = Url::parse(base).map_err(|error| {
                ScriptResourceError::InvalidUrl(format!("Invalid script base URL: {error}"))
            })?;

            base_url.join(&request.src).map_err(|error| {
                ScriptResourceError::InvalidUrl(format!("Could not resolve script URL: {error}"))
            })?
        }
    };

    url.set_fragment(None);
    validate_http_url(&url)?;
    Ok(url)
}

fn validate_serialized_origin(origin: &str) -> Result<(), ScriptResourceError> {
    if origin == "null" {
        return Ok(());
    }

    let parsed = Url::parse(origin).map_err(|error| {
        ScriptResourceError::InvalidUrl(format!("Invalid serialized document origin: {error}"))
    })?;

    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.origin().ascii_serialization() != origin
    {
        return Err(ScriptResourceError::InvalidUrl(
            "The document origin must be an HTTP(S) origin or 'null'".to_owned(),
        ));
    }

    Ok(())
}

fn validate_http_url(url: &Url) -> Result<(), ScriptResourceError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ScriptResourceError::Blocked(format!(
            "Unsupported script URL scheme: {}",
            url.scheme()
        )));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(ScriptResourceError::Blocked(
            "Script URLs containing username or password credentials are blocked".to_owned(),
        ));
    }

    if url.host_str().is_none() {
        return Err(ScriptResourceError::InvalidUrl(
            "The script URL has no host".to_owned(),
        ));
    }

    Ok(())
}

fn is_same_origin(url: &Url, document_origin: &str) -> bool {
    document_origin != "null" && url.origin().ascii_serialization() == document_origin
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308)
}

fn single_header(headers: &HeaderMap, name: &str) -> Result<Option<String>, ScriptResourceError> {
    let mut values = headers.get_all(name).iter();

    let Some(value) = values.next() else {
        return Ok(None);
    };

    if values.next().is_some() {
        return Err(ScriptResourceError::Blocked(format!(
            "The response contains multiple {name} headers"
        )));
    }

    value
        .to_str()
        .map(|value| Some(value.to_owned()))
        .map_err(|_| {
            ScriptResourceError::Blocked(format!("The response {name} header is not valid ASCII"))
        })
}

fn validate_cors_response(
    headers: &HeaderMap,
    request_origin: &str,
    credentials_mode: ScriptResourceCredentialsMode,
) -> Result<(), ScriptResourceError> {
    let allowed_origin =
        single_header(headers, "access-control-allow-origin")?.ok_or_else(|| {
            ScriptResourceError::Blocked(
                "CORS response is missing Access-Control-Allow-Origin".to_owned(),
            )
        })?;

    let allowed_origin = allowed_origin.trim();

    if allowed_origin == "*" {
        if credentials_mode == ScriptResourceCredentialsMode::Include {
            return Err(ScriptResourceError::Blocked(
                "CORS wildcard origin is invalid with credentials mode Include".to_owned(),
            ));
        }

        return Ok(());
    }

    if allowed_origin != request_origin {
        return Err(ScriptResourceError::Blocked(
            "CORS response origin does not match the document origin".to_owned(),
        ));
    }

    if credentials_mode == ScriptResourceCredentialsMode::Include {
        let allow_credentials = single_header(headers, "access-control-allow-credentials")?;

        if allow_credentials.as_deref().map(str::trim) != Some("true") {
            return Err(ScriptResourceError::Blocked(
                "Credentialed CORS response must contain Access-Control-Allow-Credentials: true"
                    .to_owned(),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        net::{TcpListener, TcpStream},
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread::{self, JoinHandle},
    };

    type TestServer = (
        Url,
        Arc<Mutex<Vec<String>>>,
        Arc<AtomicUsize>,
        JoinHandle<()>,
    );

    fn response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn spawn_server(responses: Vec<String>) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);
        let count = Arc::new(AtomicUsize::new(0));
        let count_thread = Arc::clone(&count);

        let thread = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();

                let request = read_request_headers(&mut stream);
                captured_thread.lock().unwrap().push(request);
                count_thread.fetch_add(1, Ordering::SeqCst);

                stream.write_all(response.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });

        let url = Url::parse(&format!("http://{address}/script.js")).unwrap();
        (url, captured, count, thread)
    }

    fn spawn_server_raw(responses: Vec<Vec<u8>>) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);
        let count = Arc::new(AtomicUsize::new(0));
        let count_thread = Arc::clone(&count);

        let thread = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();

                let request = read_request_headers(&mut stream);
                captured_thread.lock().unwrap().push(request);
                count_thread.fetch_add(1, Ordering::SeqCst);

                stream.write_all(&response).unwrap();
                stream.flush().unwrap();
            }
        });

        let url = Url::parse(&format!("http://{address}/script.js")).unwrap();
        (url, captured, count, thread)
    }

    fn read_request_headers(stream: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0u8; 512];

        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    request.extend_from_slice(&buffer[..count]);

                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => break,
            }
        }

        String::from_utf8_lossy(&request).into_owned()
    }

    fn test_request(url: &Url, origin: &str, max_bytes: usize) -> ScriptResourceRequest {
        ScriptResourceRequest {
            src: url.as_str().to_owned(),
            origin: origin.to_owned(),
            base_url: None,
            max_bytes,
        }
    }

    fn cors_options(credentials_mode: ScriptResourceCredentialsMode) -> ScriptResourceFetchOptions {
        ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::Cors,
            credentials_mode,
        }
    }

    #[test]
    fn real_network_loader_executes_external_script_types_end_to_end() {
        use katz_core::{JsValue, KatzEngine};
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let base_url = format!("http://{address}/index.html");
        let (async_started_tx, async_started_rx) = std::sync::mpsc::channel();
        let (release_async_tx, release_async_rx) = std::sync::mpsc::channel();
        let release_async_rx = Arc::new(Mutex::new(release_async_rx));

        let captured_paths = Arc::new(Mutex::new(Vec::new()));
        let server_paths = Arc::clone(&captured_paths);
        let server_release = Arc::clone(&release_async_rx);

        let server = thread::spawn(move || {
            let mut handlers = Vec::new();
            let accept_deadline = Instant::now() + Duration::from_secs(10);

            while handlers.len() < 4 && Instant::now() < accept_deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("HTTP test server accept failed: {error}"),
                };

                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();

                let request = read_request_headers(&mut stream);
                let Some(request_line) = request.lines().find(|line| !line.trim().is_empty())
                else {
                    // Ignore connections that close or time out before sending
                    // a complete HTTP request. They are not script requests.
                    continue;
                };

                let mut parts = request_line.split_whitespace();
                let (Some(method), Some(path), Some(version)) =
                    (parts.next(), parts.next(), parts.next())
                else {
                    continue;
                };

                if method != "GET" || !version.starts_with("HTTP/") {
                    continue;
                }

                let path = path.to_owned();
                server_paths.lock().unwrap().push(path.clone());

                let async_started_tx = async_started_tx.clone();
                let release_async_rx = Arc::clone(&server_release);

                handlers.push(thread::spawn(move || {
                    if path == "/async.js" {
                        let _ = async_started_tx.send(());
                        let _ = release_async_rx.lock().unwrap().recv();
                    }

                    let script_body = match path.as_str() {
                        "/blocking.js" => {
                            r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-blocking";"#
                        }
                        "/defer.js" => {
                            r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-defer";"#
                        }
                        "/module.js" => {
                            r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-module";"#
                        }
                        "/async.js" => {
                            r#"document.getElementById("output").textContent = document.getElementById("output").textContent + "-async";"#
                        }
                        _ => panic!("Unexpected script request path: {path}"),
                    };

                    let http_response =
                        response("200 OK", "Content-Type: text/javascript\r\n", script_body);

                    stream.write_all(http_response.as_bytes()).unwrap();
                    stream.flush().unwrap();
                }));
            }

            assert_eq!(
                handlers.len(),
                4,
                "The browser did not request all four scripts"
            );

            for handler in handlers {
                handler.join().expect("HTTP request handler panicked");
            }
        });

        let loader = KatzNetworkLoader::new_shared().unwrap();
        let html = r#"
            <html>
            <body>
                <p id="output">start</p>
                <script src="/blocking.js"></script>
                <script defer src="/defer.js"></script>
                <script type="module" src="/module.js"></script>
                <script async src="/async.js"></script>
            </body>
            </html>
        "#;

        let mut browser = KatzEngine::new()
            .parse_html_runtime_with_resource_loader(html, Some(base_url), loader)
            .unwrap();

        // Parsing must finish even though the async response is still held
        // open by the test server.
        async_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("async script request did not reach the HTTP server");

        let parser_report = browser.execute_inline_scripts().unwrap();

        assert_eq!(parser_report.discovered, 4);
        assert_eq!(
            parser_report.executed,
            3,
            "Parser report: {parser_report:#?}; HTTP paths: {:?}",
            captured_paths.lock().unwrap()
        );
        assert_eq!(parser_report.skipped, 0);
        assert!(
            parser_report.errors.is_empty(),
            "Parser script errors: {:?}",
            parser_report.errors
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("output").textContent"#)
                .unwrap(),
            JsValue::String("start-blocking-defer-module".into()),
            "Blocking, defer, and module scripts should execute before the held async script"
        );

        // Let the real worker-thread HTTP request complete.
        release_async_tx.send(()).unwrap();

        // The network callback only queues the completion. JavaScript must
        // execute when the runtime owner thread processes that queue.
        let completion_deadline = Instant::now() + Duration::from_secs(5);
        let async_report = loop {
            let report = browser.process_async_script_completions();

            if report.discovered != 0 || !report.errors.is_empty() {
                break report;
            }

            assert!(
                Instant::now() < completion_deadline,
                "Timed out waiting for async script completion"
            );

            thread::sleep(Duration::from_millis(5));
        };

        assert_eq!(async_report.discovered, 1);
        assert_eq!(async_report.executed, 1);
        assert_eq!(async_report.skipped, 0);
        assert!(
            async_report.errors.is_empty(),
            "Async script errors: {:?}",
            async_report.errors
        );

        assert_eq!(
            browser
                .evaluate(r#"document.getElementById("output").textContent"#)
                .unwrap(),
            JsValue::String("start-blocking-defer-module-async".into())
        );

        server.join().expect("HTTP test server panicked");

        let mut paths = captured_paths.lock().unwrap().clone();
        paths.sort_unstable();

        assert_eq!(
            paths,
            vec!["/async.js", "/blocking.js", "/defer.js", "/module.js",]
        );
    }

    #[test]
    fn cors_response_accepts_matching_origin() {
        let origin = "https://page.example.test";
        let (url, _, _, server) = spawn_server(vec![response(
            "200 OK",
            &format!("Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: {origin}\r\n"),
            "globalThis.corsWorked = true;",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let fetched = loader
            .load_with_options(
                &test_request(&url, origin, 1024),
                &cors_options(ScriptResourceCredentialsMode::SameOrigin),
            )
            .unwrap();

        server.join().unwrap();

        assert!(fetched.cors_validated);
        assert_eq!(fetched.response.body, "globalThis.corsWorked = true;");
        assert_eq!(fetched.response.final_url.as_deref(), Some(url.as_str()));
    }

    #[test]
    fn cors_response_rejects_a_different_origin() {
        let origin = "https://page.example.test";
        let (url, _, _, server) = spawn_server(vec![response(
            "200 OK",
            "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: https://other.example.test\r\n",
            "blocked",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &test_request(&url, origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::SameOrigin),
        );

        server.join().unwrap();

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));
    }

    #[test]
    fn response_cookies_are_stored_before_cors_rejection() {
        let origin = "https://page.example.test";
        let (url, _, _, server) = spawn_server(vec![response(
            "200 OK",
            "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: https://other.example.test\r\nSet-Cookie: session=stored; Path=/\r\n",
            "blocked",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &test_request(&url, origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::Include),
        );

        server.join().unwrap();

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));

        let cookie = loader
            .cookies
            .cookies(&url)
            .expect("the response cookie should be stored before CORS rejection");
        assert!(cookie.to_str().unwrap().contains("session=stored"));
    }

    #[test]
    fn redirect_taint_suppresses_credentials_and_serializes_null_origin() {
        // Different loopback ports provide distinct origins on every platform.
        let listener_a = TcpListener::bind("127.0.0.1:0").unwrap();
        let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_a = listener_a.local_addr().unwrap().port();
        let port_b = listener_b.local_addr().unwrap().port();

        let url_a = Url::parse(&format!("http://127.0.0.1:{port_a}/script.js")).unwrap();
        let url_b = Url::parse(&format!("http://127.0.0.1:{port_b}/script.js")).unwrap();
        let url_a_final = Url::parse(&format!("http://127.0.0.1:{port_a}/final.js")).unwrap();
        let origin = url_a.origin().ascii_serialization();

        let responses = vec![
            response(
                "302 Found",
                &format!("Location: {url_b}\r\nSet-Cookie: session=seeded; Path=/\r\n"),
                "",
            ),
            response(
                "302 Found",
                &format!("Location: {url_a_final}\r\nAccess-Control-Allow-Origin: {origin}\r\n"),
                "",
            ),
            response(
                "200 OK",
                "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: null\r\n",
                "globalThis.redirectTaintWorked = true;",
            ),
        ];

        listener_a.set_nonblocking(true).unwrap();
        listener_b.set_nonblocking(true).unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_thread = Arc::clone(&captured);

        let server = thread::spawn(move || {
            for (listener, response_text) in [&listener_a, &listener_b, &listener_a]
                .into_iter()
                .zip(responses)
            {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);

                let (mut stream, _) = loop {
                    match listener.accept() {
                        Ok(connection) => break connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() >= deadline {
                                return;
                            }
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };

                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();

                let request = read_request_headers(&mut stream);
                captured_thread.lock().unwrap().push(request);

                if stream.write_all(response_text.as_bytes()).is_err() {
                    return;
                }
                if stream.flush().is_err() {
                    return;
                }
            }
        });

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &test_request(&url_a, &origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::SameOrigin),
        );

        server.join().unwrap();

        let fetched = result.expect("the CORS-approved redirect chain should load");
        assert_eq!(
            fetched.response.body,
            "globalThis.redirectTaintWorked = true;"
        );
        assert!(fetched.cors_validated);

        let requests = captured.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "expected all three redirect-chain requests"
        );

        let first = requests[0].to_ascii_lowercase();
        assert!(!first.contains("\r\norigin:"));
        assert!(!first.contains("\r\ncookie:"));

        let second = requests[1].to_ascii_lowercase();
        assert!(second.contains(&format!("\r\norigin: {origin}\r\n")));
        assert!(!second.contains("\r\ncookie:"));

        let third = requests[2].to_ascii_lowercase();
        assert!(third.contains("\r\norigin: null\r\n"));
        assert!(!third.contains("\r\ncookie:"));
    }

    #[test]
    fn start_load_with_options_completes_off_the_calling_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{address}/async.js")).unwrap();

        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);
            accepted_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let payload = response(
                "200 OK",
                "Content-Type: text/javascript\r\n",
                "globalThis.asyncWorkerWorked = true;",
            );
            stream.write_all(payload.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let loader = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let (completion_tx, completion_rx) = mpsc::channel();

        loader
            .start_load_with_options(
                &test_request(&url, &url.origin().ascii_serialization(), 1024),
                &ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::NoCors,
                    credentials_mode: ScriptResourceCredentialsMode::Include,
                },
                Box::new(move |result| {
                    let _ = completion_tx.send(result);
                }),
            )
            .unwrap();

        accepted_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        assert!(
            matches!(completion_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "completion must not run while the worker is waiting for the response"
        );

        release_tx.send(()).unwrap();

        let fetched = completion_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();

        server.join().unwrap();

        assert_eq!(
            fetched.response.body,
            "globalThis.asyncWorkerWorked = true;"
        );
    }

    #[test]
    fn bounded_worker_queue_rejects_excess_requests_without_callback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{address}/queued.js")).unwrap();

        let (first_accepted_tx, first_accepted_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut first_stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut first_stream);
            first_accepted_tx.send(()).unwrap();
            release_first_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();

            let first_response = response("200 OK", "Content-Type: text/javascript\r\n", "first");
            first_stream.write_all(first_response.as_bytes()).unwrap();
            first_stream.flush().unwrap();
            drop(first_stream);

            let (mut second_stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut second_stream);
            let second_response = response("200 OK", "Content-Type: text/javascript\r\n", "second");
            second_stream.write_all(second_response.as_bytes()).unwrap();
            second_stream.flush().unwrap();
        });

        let loader = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let request = test_request(&url, &url.origin().ascii_serialization(), 1024);
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let (first_tx, first_rx) = mpsc::channel();
        loader
            .start_load_with_options(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = first_tx.send(result);
                }),
            )
            .unwrap();

        first_accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap();

        let (second_tx, second_rx) = mpsc::channel();
        loader
            .start_load_with_options(
                &request,
                &options,
                Box::new(move |result| {
                    let _ = second_tx.send(result);
                }),
            )
            .unwrap();

        let third_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let third_called_callback = Arc::clone(&third_called);

        let rejected = loader.start_load_with_options(
            &request,
            &options,
            Box::new(move |_| {
                third_called_callback.store(true, Ordering::SeqCst);
            }),
        );

        assert!(
            matches!(
                rejected,
                Err(ScriptResourceError::Failed(message))
                    if message.contains("queue is full")
            ),
            "the third request should be rejected when one worker and one queue slot are occupied"
        );

        release_first_tx.send(()).unwrap();

        let first = first_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let second = second_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();

        server.join().unwrap();

        assert_eq!(first.response.body, "first");
        assert_eq!(second.response.body, "second");
        assert!(!third_called.load(Ordering::SeqCst));
    }

    #[test]
    fn worker_pool_runs_requests_concurrently() {
        let first_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let first_address = first_listener.local_addr().unwrap();
        let first_url = Url::parse(&format!("http://{first_address}/first.js")).unwrap();

        let second_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let second_address = second_listener.local_addr().unwrap();
        let second_url = Url::parse(&format!("http://{second_address}/second.js")).unwrap();

        let (first_accepted_tx, first_accepted_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();

        let first_server = thread::spawn(move || {
            let (mut stream, _) = first_listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);
            first_accepted_tx.send(()).unwrap();

            release_first_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap();

            let payload = response(
                "200 OK",
                "Content-Type: text/javascript\r\n",
                "first-worker",
            );
            stream.write_all(payload.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let (second_accepted_tx, second_accepted_rx) = mpsc::channel();

        let second_server = thread::spawn(move || {
            let (mut stream, _) = second_listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);
            second_accepted_tx.send(()).unwrap();

            let payload = response(
                "200 OK",
                "Content-Type: text/javascript\r\n",
                "second-worker",
            );
            stream.write_all(payload.as_bytes()).unwrap();
            stream.flush().unwrap();
        });

        let loader = KatzNetworkLoader::with_worker_limits(2, 1).unwrap();
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let (first_tx, first_rx) = mpsc::channel();
        loader
            .start_load_with_options(
                &test_request(&first_url, &first_url.origin().ascii_serialization(), 1024),
                &options,
                Box::new(move |result| {
                    let _ = first_tx.send(result);
                }),
            )
            .unwrap();

        first_accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap();

        let (second_tx, second_rx) = mpsc::channel();
        loader
            .start_load_with_options(
                &test_request(
                    &second_url,
                    &second_url.origin().ascii_serialization(),
                    1024,
                ),
                &options,
                Box::new(move |result| {
                    let _ = second_tx.send(result);
                }),
            )
            .unwrap();

        // The second server must receive its request while the first worker
        // is deliberately blocked waiting for its response.
        let second_started_concurrently = second_accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .is_ok();

        release_first_tx.send(()).unwrap();

        let first = first_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let second = second_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();

        first_server.join().unwrap();
        second_server.join().unwrap();

        assert!(
            second_started_concurrently,
            "the second request should start before the first response is released"
        );
        assert_eq!(first.response.body, "first-worker");
        assert_eq!(second.response.body, "second-worker");
    }

    #[test]
    fn worker_request_panics_become_completion_errors() {
        let result: Result<(), ScriptResourceError> =
            run_worker_request(|| panic!("simulated network worker panic"));

        assert!(matches!(
            result,
            Err(ScriptResourceError::Failed(message))
                if message.contains("worker panicked")
        ));
    }

    #[test]
    fn worker_pool_rejects_zero_limits() {
        assert!(matches!(
            KatzNetworkLoader::with_worker_limits(0, 1),
            Err(ScriptResourceError::Blocked(_))
        ));
        assert!(matches!(
            KatzNetworkLoader::with_worker_limits(1, 0),
            Err(ScriptResourceError::Blocked(_))
        ));
    }

    #[test]
    fn non_success_http_status_is_rejected() {
        let (url, _, _, server) = spawn_server(vec![response(
            "404 Not Found",
            "Content-Type: text/plain\r\n",
            "not found",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load(&test_request(&url, "https://page.example.test", 1024));

        server.join().unwrap();

        assert!(matches!(
            result,
            Err(ScriptResourceError::Failed(message))
                if message.contains("404")
        ));
    }

    #[test]
    fn wildcard_cors_is_rejected_with_include_credentials() {
        let origin = "https://page.example.test";
        let (url, _, _, server) = spawn_server(vec![response(
            "200 OK",
            "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: *\r\n",
            "blocked",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &test_request(&url, origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::Include),
        );

        server.join().unwrap();

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));
    }

    #[test]
    fn credentialed_cors_requires_allow_credentials_and_sends_cookie() {
        let origin = "https://page.example.test";
        let (url, captured, _, server) = spawn_server(vec![response(
            "200 OK",
            &format!(
                "Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Credentials: true\r\n"
            ),
            "credentialed",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        loader
            .cookies
            .add_cookie_str("session=private; Path=/", &url);

        let fetched = loader
            .load_with_options(
                &test_request(&url, origin, 1024),
                &cors_options(ScriptResourceCredentialsMode::Include),
            )
            .unwrap();

        server.join().unwrap();

        let requests = captured.lock().unwrap();
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("origin: https://page.example.test")
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("cookie: session=private")
        );
        assert!(fetched.cors_validated);
        assert_eq!(fetched.response.body, "credentialed");
    }

    #[test]
    fn same_origin_credentials_are_not_sent_cross_origin() {
        let origin = "https://page.example.test";
        let (url, captured, _, server) = spawn_server(vec![response(
            "200 OK",
            &format!("Content-Type: text/javascript\r\nAccess-Control-Allow-Origin: {origin}\r\n"),
            "anonymous",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        loader
            .cookies
            .add_cookie_str("session=private; Path=/", &url);

        loader
            .load_with_options(
                &test_request(&url, origin, 1024),
                &cors_options(ScriptResourceCredentialsMode::SameOrigin),
            )
            .unwrap();

        server.join().unwrap();

        let requests = captured.lock().unwrap();
        assert!(!requests[0].to_ascii_lowercase().contains("\r\ncookie:"));
    }

    #[test]
    fn redirect_responses_are_cors_checked_before_following() {
        let origin = "https://page.example.test";
        let (url, _, count, server) =
            spawn_server(vec![response("302 Found", "Location: /final.js\r\n", "")]);

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &test_request(&url, origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::SameOrigin),
        );

        server.join().unwrap();

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn valid_cors_redirect_chain_returns_final_url() {
        let origin = "https://page.example.test";
        let allow_origin = format!("Access-Control-Allow-Origin: {origin}\r\n");

        let (url, captured, count, server) = spawn_server(vec![
            response(
                "302 Found",
                &format!("Location: /final.js\r\n{allow_origin}"),
                "",
            ),
            response(
                "200 OK",
                &format!("Content-Type: text/javascript\r\n{allow_origin}"),
                "redirected",
            ),
        ]);

        let loader = KatzNetworkLoader::new().unwrap();
        let fetched = loader
            .load_with_options(
                &test_request(&url, origin, 1024),
                &cors_options(ScriptResourceCredentialsMode::SameOrigin),
            )
            .unwrap();

        server.join().unwrap();

        let final_url = url.join("/final.js").unwrap();
        let requests = captured.lock().unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| {
            request
                .to_ascii_lowercase()
                .contains("origin: https://page.example.test")
        }));
        assert!(fetched.cors_validated);
        assert_eq!(
            fetched.response.final_url.as_deref(),
            Some(final_url.as_str())
        );
        assert_eq!(fetched.response.body, "redirected");
    }

    #[test]
    fn response_body_limit_is_enforced() {
        let (url, _, _, server) = spawn_server(vec![response(
            "200 OK",
            "Content-Type: text/javascript\r\n",
            "12345",
        )]);

        let loader = KatzNetworkLoader::new().unwrap();
        let origin = url.origin().ascii_serialization();

        let result = loader.load_with_options(
            &test_request(&url, &origin, 4),
            &ScriptResourceFetchOptions {
                mode: ScriptResourceRequestMode::NoCors,
                credentials_mode: ScriptResourceCredentialsMode::Include,
            },
        );

        server.join().unwrap();

        assert!(matches!(
            result,
            Err(ScriptResourceError::TooLarge { limit: 4 })
        ));
    }

    #[test]
    fn start_load_binary_resource_completes_off_calling_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{address}/font.woff")).unwrap();

        let body = vec![0x00, 0xff, 0x80, 0x41, 0xfe, 0x7f];
        let response_body = body.clone();

        let (request_seen_tx, request_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);
            request_seen_tx.send(()).unwrap();

            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let mut payload = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: font/woff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            )
            .into_bytes();
            payload.extend_from_slice(&response_body);
            stream.write_all(&payload).unwrap();
            stream.flush().unwrap();
        });

        let loader = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let (completion_tx, completion_rx) = mpsc::channel();
        let calling_thread = thread::current().id();
        let origin = url.origin().ascii_serialization();

        loader
            .start_load_binary_resource(
                &test_request(&url, &origin, 1024),
                &ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::NoCors,
                    credentials_mode: ScriptResourceCredentialsMode::Include,
                },
                Box::new(move |result| {
                    let _ = completion_tx.send((thread::current().id(), result));
                }),
            )
            .unwrap();

        request_seen_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the binary request did not reach the test server");

        assert!(
            matches!(completion_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "completion must wait until the HTTP response is released"
        );

        release_tx.send(()).unwrap();

        let (completion_thread, fetched) = completion_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("the binary completion callback did not run");

        server.join().unwrap();

        assert_ne!(
            completion_thread, calling_thread,
            "the completion callback must run off the calling thread"
        );

        let fetched = fetched.expect("the binary font response should load");
        assert_eq!(fetched.response.body, body);
        assert_eq!(fetched.response.content_type, "font/woff");
        assert_eq!(fetched.response.final_url.as_deref(), Some(url.as_str()));
    }

    #[test]
    fn binary_resource_preserves_non_utf8_font_bytes() {
        let body = vec![0x00, 0xff, 0x80, 0x41, 0xfe, 0x7f];
        let mut raw_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: font/ttf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw_response.extend_from_slice(&body);

        let (url, _, _, server) = spawn_server_raw(vec![raw_response]);
        let loader = KatzNetworkLoader::new().unwrap();
        let origin = url.origin().ascii_serialization();

        let fetched = loader
            .load_binary_resource(
                &test_request(&url, &origin, 1024),
                &ScriptResourceFetchOptions {
                    mode: ScriptResourceRequestMode::NoCors,
                    credentials_mode: ScriptResourceCredentialsMode::Include,
                },
            )
            .expect("binary font response should load");

        server.join().unwrap();

        assert_eq!(fetched.response.body, body);
        assert_eq!(fetched.response.content_type, "font/ttf");
        assert_eq!(fetched.response.final_url.as_deref(), Some(url.as_str()));
        assert!(!fetched.cors_validated);
    }

    #[test]
    fn html_document_decodes_iso_8859_1_label_as_windows_1252() {
        let bytes = b"<title>caf\xe9 \x80</title>";

        assert_eq!(
            decode_html_document(bytes, "text/html; charset=ISO-8859-1"),
            "<title>café €</title>"
        );
    }

    #[test]
    fn html_utf8_bom_overrides_http_charset() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("<title>café</title>".as_bytes());

        assert_eq!(
            decode_html_document(&bytes, "text/html; charset=windows-1252"),
            "<title>café</title>"
        );
    }

    #[test]
    fn html_utf16le_bom_overrides_http_charset() {
        let mut bytes = vec![0xFF, 0xFE];

        for unit in "<title>Hello</title>".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }

        assert_eq!(
            decode_html_document(&bytes, "text/html; charset=windows-1252"),
            "<title>Hello</title>"
        );
    }

    #[test]
    fn load_document_decodes_legacy_http_charset() {
        let body = b"<title>caf\xe9 \x80</title>";

        let mut raw_response = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: text/html; charset=ISO-8859-1\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();

        raw_response.extend_from_slice(body);

        let (url, _, _, server) = spawn_server_raw(vec![raw_response]);
        let loader = KatzNetworkLoader::new().unwrap();

        let document = loader
            .load_document(&url)
            .expect("HTML document should decode using its HTTP charset");

        server.join().unwrap();

        assert_eq!(document.body, "<title>café €</title>");
        assert_eq!(document.content_type, "text/html; charset=ISO-8859-1");
    }

    #[test]
    fn invalid_utf8_response_is_rejected() {
        let mut raw_response = b"HTTP/1.1 200 OK\r\nContent-Type: text/javascript\r\nContent-Length: 3\r\nConnection: close\r\n\r\n".to_vec();
        raw_response.extend_from_slice(&[0xff, 0xfe, 0xfd]);

        let (url, _, _, server) = spawn_server_raw(vec![raw_response]);
        let loader = KatzNetworkLoader::new().unwrap();
        let origin = url.origin().ascii_serialization();

        let result = loader.load_with_options(
            &test_request(&url, &origin, 1024),
            &ScriptResourceFetchOptions {
                mode: ScriptResourceRequestMode::NoCors,
                credentials_mode: ScriptResourceCredentialsMode::Include,
            },
        );

        server.join().unwrap();

        assert!(
            matches!(
                result,
                Err(ScriptResourceError::Blocked(message))
                    if message.contains("UTF-8")
            ),
            "invalid UTF-8 must be rejected by the network loader",
        );
    }

    #[test]
    fn unsupported_schemes_are_blocked() {
        let request = ScriptResourceRequest {
            src: "file:///etc/passwd".to_owned(),
            origin: "https://page.example.test".to_owned(),
            base_url: None,
            max_bytes: 1024,
        };

        let loader = KatzNetworkLoader::new().unwrap();
        let result = loader.load_with_options(
            &request,
            &cors_options(ScriptResourceCredentialsMode::SameOrigin),
        );

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));
    }

    #[test]
    fn redirect_count_is_limited() {
        let origin = "https://page.example.test";
        let mut responses = Vec::new();

        for index in 0..=MAX_REDIRECTS {
            responses.push(response(
                "302 Found",
                &format!(
                    "Location: /redirect-{index}.js\r\nAccess-Control-Allow-Origin: {origin}\r\n"
                ),
                "",
            ));
        }

        let (url, _, count, server) = spawn_server(responses);
        let loader = KatzNetworkLoader::new().unwrap();

        let result = loader.load_with_options(
            &test_request(&url, origin, 1024),
            &cors_options(ScriptResourceCredentialsMode::SameOrigin),
        );

        server.join().unwrap();

        assert!(matches!(result, Err(ScriptResourceError::Blocked(_))));
        assert_eq!(count.load(Ordering::SeqCst), MAX_REDIRECTS + 1);
    }

    #[test]
    fn queued_binary_resource_can_be_cancelled_before_fetch_starts() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{address}/resource.bin")).unwrap();

        let (request_seen_tx, request_seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);
            request_seen_tx.send(()).unwrap();

            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            stream.write_all(response).unwrap();
            stream.flush().unwrap();
        });

        let loader = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let request = test_request(&url, &url.origin().ascii_serialization(), 1024);
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let (first_tx, first_rx) = mpsc::channel();
        let first_handle = loader
            .start_load_binary_resource_cancellable(
                &request,
                &options,
                Box::new(move |outcome| {
                    let _ = first_tx.send(outcome);
                }),
            )
            .unwrap();

        request_seen_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("first request did not occupy the worker");

        let (queued_tx, queued_rx) = mpsc::channel();
        let queued_handle = loader
            .start_load_binary_resource_cancellable(
                &request,
                &options,
                Box::new(move |outcome| {
                    let _ = queued_tx.send(outcome);
                }),
            )
            .expect("second request should fit in the bounded queue");

        assert!(queued_handle.cancel());
        assert!(!queued_handle.cancel(), "cancellation must be one-shot");
        assert!(queued_handle.is_cancelled());

        release_tx.send(()).unwrap();

        let first = first_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("first request did not complete");

        match first {
            BinaryResourceLoadOutcome::Completed(Ok(response)) => {
                assert_eq!(response.response.body, b"ok");
            }
            other => panic!("first request should complete successfully: {other:?}"),
        }

        assert!(
            !first_handle.cancel(),
            "a completed request must not be retroactively cancelled"
        );
        assert!(
            !first_handle.is_cancelled(),
            "completed request must remain in the completed state"
        );

        let queued = queued_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("cancelled queued request did not report cancellation");

        assert_eq!(queued, BinaryResourceLoadOutcome::Cancelled);
        server.join().unwrap();
    }

    #[test]
    fn active_binary_resource_can_be_cancelled_during_body_download() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{address}/stream.bin")).unwrap();

        let (prefix_sent_tx, prefix_sent_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_request_headers(&mut stream);

            let total_bytes = 16 * 1024;
            let prefix = vec![b'a'; 8 * 1024];
            let remainder = vec![b'b'; 8 * 1024];

            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_bytes}\r\nConnection: close\r\n\r\n"
            );

            stream.write_all(headers.as_bytes()).unwrap();
            stream.write_all(&prefix).unwrap();
            stream.flush().unwrap();
            prefix_sent_tx.send(()).unwrap();

            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            // The client may already have closed the connection after
            // observing cancellation.
            let _ = stream.write_all(&remainder);
            let _ = stream.flush();
        });

        let loader = KatzNetworkLoader::with_worker_limits(1, 1).unwrap();
        let request = test_request(&url, &url.origin().ascii_serialization(), 32 * 1024);
        let options = ScriptResourceFetchOptions {
            mode: ScriptResourceRequestMode::NoCors,
            credentials_mode: ScriptResourceCredentialsMode::Include,
        };

        let (completion_tx, completion_rx) = mpsc::channel();
        let handle = loader
            .start_load_binary_resource_cancellable(
                &request,
                &options,
                Box::new(move |outcome| {
                    let _ = completion_tx.send(outcome);
                }),
            )
            .unwrap();

        prefix_sent_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("server did not send the first response-body portion");

        assert!(handle.cancel());
        assert!(!handle.cancel(), "cancellation must be one-shot");
        assert!(handle.is_cancelled());
        release_tx.send(()).unwrap();

        let outcome = completion_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("cancelled active request did not complete");

        assert_eq!(outcome, BinaryResourceLoadOutcome::Cancelled);
        server.join().unwrap();
    }
}
